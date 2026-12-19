//! Workspace `SessionBackend` adapter for the upgrade-surviving session holder,
//! per-bot canary controls (`session_backend = core | holder`), fallback-to-Core
//! routing, and startup/restart recovery.

use super::{Launch, SessionBackend};
use crate::{
    core::{Core, Failure, LaunchEnv, LaunchSource, Output, StagedFile, Terminal},
    history::History,
    holder::{
        client::{AttachedStream, ClientError, HolderClient},
        protocol::{
            AttachRequest, EventKind, MAX_PTY_READ_BYTES, MAX_REPLAY_LIMIT, SessionInfo,
            SessionMode, SessionState, SpawnRequest,
        },
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::RwLock;

pub(crate) const WORKSPACE_SESSION_BACKEND_ENV: &str = "SWARMHUB_SESSION_BACKEND";
pub(crate) const WORKSPACE_HOLDER_STRICT_ENV: &str = "SWARMHUB_HOLDER_STRICT";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionBackendKind {
    #[default]
    Core,
    Holder,
}

impl SessionBackendKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Holder => "holder",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "core" => Some(Self::Core),
            "holder" => Some(Self::Holder),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BotSessionBackend {
    pub session_backend: SessionBackendKind,
    pub strict: bool,
}

pub(crate) fn valid_session_backend_name(name: &str) -> bool {
    SessionBackendKind::parse(name).is_some()
}

pub(crate) fn workspace_default_session_backend() -> BotSessionBackend {
    let backend = std::env::var(WORKSPACE_SESSION_BACKEND_ENV)
        .ok()
        .and_then(|v| SessionBackendKind::parse(&v))
        .unwrap_or(SessionBackendKind::Core);
    let strict = backend == SessionBackendKind::Holder
        && std::env::var(WORKSPACE_HOLDER_STRICT_ENV)
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    BotSessionBackend {
        session_backend: backend,
        strict,
    }
}

pub(crate) fn get_bot_session_backend(
    db: &Connection,
    bot: &str,
) -> rusqlite::Result<BotSessionBackend> {
    let row = db
        .query_row(
            "SELECT session_backend, strict FROM bot_session_backends WHERE bot=?1",
            [bot],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?;
    match row {
        Some((raw, strict)) => {
            let backend = SessionBackendKind::parse(&raw).ok_or(rusqlite::Error::InvalidQuery)?;
            Ok(BotSessionBackend {
                session_backend: backend,
                strict: backend == SessionBackendKind::Holder && strict != 0,
            })
        }
        None => Ok(BotSessionBackend::default()),
    }
}

pub(crate) fn set_bot_session_backend(
    db: &Connection,
    bot: &str,
    backend: SessionBackendKind,
    strict: bool,
) -> rusqlite::Result<()> {
    if backend == SessionBackendKind::Core && strict {
        return Err(rusqlite::Error::InvalidQuery);
    }
    db.execute(
        "INSERT INTO bot_session_backends(bot,session_backend,strict) VALUES(?1,?2,?3)
         ON CONFLICT(bot) DO UPDATE SET session_backend=excluded.session_backend, strict=excluded.strict",
        params![bot, backend.as_str(), i64::from(strict)],
    )?;
    Ok(())
}

pub(crate) fn list_bot_session_backends(
    db: &Connection,
) -> rusqlite::Result<BTreeMap<String, BotSessionBackend>> {
    let mut stmt = db.prepare(
        "SELECT bot, session_backend, strict FROM bot_session_backends ORDER BY bot ASC",
    )?;
    let mut out = BTreeMap::new();
    for row in stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
    })? {
        let (bot, raw, strict) = row?;
        if let Some(backend) = SessionBackendKind::parse(&raw) {
            out.insert(
                bot,
                BotSessionBackend {
                    session_backend: backend,
                    strict: backend == SessionBackendKind::Holder && strict != 0,
                },
            );
        }
    }
    Ok(out)
}

/// Effective session backend for a bot launch: per-bot override takes precedence
/// over workspace canary env, and defaults to `Core` for all non-canary sessions.
pub(crate) fn effective_session_backend(
    db: &Connection,
    bot: Option<&str>,
) -> rusqlite::Result<BotSessionBackend> {
    if let Some(bot_id) = bot {
        let row = db
            .query_row(
                "SELECT session_backend, strict FROM bot_session_backends WHERE bot=?1",
                [bot_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        if let Some((raw, strict)) = row {
            let backend = SessionBackendKind::parse(&raw).ok_or(rusqlite::Error::InvalidQuery)?;
            return Ok(BotSessionBackend {
                session_backend: backend,
                strict: backend == SessionBackendKind::Holder && strict != 0,
            });
        }
    }
    Ok(workspace_default_session_backend())
}

#[derive(Clone, Debug)]
struct CachedHandle {
    info: SessionInfo,
    capability: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct HolderRecoveryReport {
    pub socket_present: bool,
    pub connected: bool,
    pub holder_id: Option<String>,
    pub holder_pid: Option<u32>,
    pub protocol_version: Option<u32>,
    pub writer_epoch: u64,
    pub total_sessions: usize,
    pub running_sessions: usize,
    pub exited_sessions: usize,
    pub rehydrated_capabilities: usize,
    pub last_error: Option<String>,
}

#[derive(Default)]
struct HolderRegistry {
    by_session_id: HashMap<String, CachedHandle>,
    by_launch_key: HashMap<String, String>,
    recovery: HolderRecoveryReport,
}

impl HolderRegistry {
    fn upsert(&mut self, info: SessionInfo) {
        let cap = info.capability.clone().or_else(|| {
            self.by_session_id
                .get(&info.session_id)
                .and_then(|h| h.capability.clone())
        });
        self.by_launch_key
            .insert(info.launch_key.clone(), info.session_id.clone());
        self.by_session_id
            .insert(info.session_id.clone(), CachedHandle { info, capability: cap });
    }

    fn remove(&mut self, session_id: &str) {
        if let Some(handle) = self.by_session_id.remove(session_id)
            && self
                .by_launch_key
                .get(&handle.info.launch_key)
                .is_some_and(|id| id == session_id)
        {
            self.by_launch_key.remove(&handle.info.launch_key);
        }
    }

    fn resolve_session_id(&self, id: &str) -> Option<String> {
        if self.by_session_id.contains_key(id) {
            return Some(id.to_owned());
        }
        if let Some(key) = id.strip_prefix("holder:") {
            return self.by_launch_key.get(key).cloned();
        }
        self.by_launch_key.get(id).cloned()
    }

    fn matches_created(&self, id: &str, created: u64) -> bool {
        self.resolve_session_id(id)
            .and_then(|sid| self.by_session_id.get(&sid))
            .is_some_and(|h| h.info.created_ms == created)
    }

    fn capability(&self, session_id: &str) -> Option<String> {
        self.by_session_id
            .get(session_id)
            .and_then(|h| h.capability.clone())
    }
}

pub(crate) struct HolderAttachment {
    pub session: SessionInfo,
    pub stream: AttachedStream,
}

#[derive(Clone)]
pub(crate) struct HolderBackend {
    socket_path: PathBuf,
    writer_epoch: Arc<AtomicU64>,
    workspace_id: String,
    history: Option<History>,
    template_commands: Arc<RwLock<HashMap<String, Vec<String>>>>,
    registry: Arc<RwLock<HolderRegistry>>,
    fallback_to_core_count: Arc<AtomicU64>,
}

impl HolderBackend {
    pub(crate) fn new(
        socket_path: PathBuf,
        writer_epoch: u64,
        workspace_id: impl Into<String>,
        history: Option<History>,
    ) -> Self {
        Self {
            socket_path,
            writer_epoch: Arc::new(AtomicU64::new(writer_epoch.max(1))),
            workspace_id: workspace_id.into(),
            history,
            template_commands: Arc::new(RwLock::new(HashMap::new())),
            registry: Arc::new(RwLock::new(HolderRegistry::default())),
            fallback_to_core_count: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn writer_epoch(&self) -> u64 {
        self.writer_epoch.load(Ordering::Acquire).max(1)
    }

    pub(crate) fn set_writer_epoch(&self, epoch: u64) {
        self.writer_epoch.store(epoch.max(1), Ordering::Release);
    }

    pub(crate) fn fallback_count(&self) -> u64 {
        self.fallback_to_core_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) async fn register_template_command(&self, template: impl Into<String>, argv: Vec<String>) {
        self.template_commands
            .write()
            .await
            .insert(template.into(), argv);
    }

    async fn connect_writer(&self) -> Result<HolderClient, Failure> {
        HolderClient::connect(&self.socket_path, "swarmhub-herdr", Some(self.writer_epoch()))
            .await
            .map_err(map_client_error)
    }

    async fn connect_observer(&self) -> Result<HolderClient, Failure> {
        HolderClient::connect(&self.socket_path, "swarmhub-herdr-observer", None)
            .await
            .map_err(map_client_error)
    }

    async fn resolve_target_session_id(&self, id: &str, created: u64) -> String {
        if let Some(sid) = self.registry.read().await.resolve_session_id(id) {
            return sid;
        }
        if let Some(history) = &self.history
            && let Ok(db) = history.reader()
            && let Ok(Some(launch)) = Launch::resolve_holder_or_address(&db, id, created)
        {
            return launch.address;
        }
        id.to_owned()
    }

    /// Startup/restart recovery: if the holder socket exists, connect with the
    /// incremented workspace `writer_epoch` (fencing any stale parent), list all
    /// surviving sessions, rehydrate handles + capabilities, and detach cleanly
    /// without interrupting any live child session.
    pub(crate) async fn recover_startup(&self) -> Result<HolderRecoveryReport, Failure> {
        let epoch = self.writer_epoch();
        if !self.socket_path.exists() {
            let report = HolderRecoveryReport {
                socket_present: false,
                connected: false,
                writer_epoch: epoch,
                ..Default::default()
            };
            self.registry.write().await.recovery = report.clone();
            return Ok(report);
        }
        let mut client = match self.connect_writer().await {
            Ok(c) => c,
            Err(err) => {
                let report = HolderRecoveryReport {
                    socket_present: true,
                    connected: false,
                    writer_epoch: epoch,
                    last_error: Some(format!("{err:?}")),
                    ..Default::default()
                };
                self.registry.write().await.recovery = report.clone();
                return Err(err);
            }
        };
        let hello = client.hello_info().clone();
        let listed = client.list().await.map_err(map_client_error)?;
        let _ = client.detach().await;

        let mut running = 0usize;
        let mut exited = 0usize;
        let mut rehydrated_caps = 0usize;
        {
            let mut reg = self.registry.write().await;
            for session in &listed.sessions {
                match session.state {
                    SessionState::Running => running += 1,
                    SessionState::Exited => exited += 1,
                }
                if session.capability.is_some() {
                    rehydrated_caps += 1;
                }
                reg.upsert(session.clone());
            }
            if let Some(history) = &self.history
                && let Ok(db) = history.db()
            {
                for session in &listed.sessions {
                    let launch = Launch {
                        backend: "holder".into(),
                        launch_key: Some(session.launch_key.clone()),
                        address: session.session_id.clone(),
                        created_ms: session.created_ms,
                        provider_session: None,
                    };
                    let _ = launch.record(&db, &self.workspace_id);
                }
            }
            let report = HolderRecoveryReport {
                socket_present: true,
                connected: true,
                holder_id: Some(hello.holder_id),
                holder_pid: Some(hello.holder_pid),
                protocol_version: Some(hello.protocol_version),
                writer_epoch: listed.writer_epoch,
                total_sessions: listed.sessions.len(),
                running_sessions: running,
                exited_sessions: exited,
                rehydrated_capabilities: rehydrated_caps,
                last_error: None,
            };
            reg.recovery = report.clone();
            Ok(report)
        }
    }

    pub(crate) async fn status_snapshot(&self) -> Value {
        let reg = self.registry.read().await;
        let defaults = workspace_default_session_backend();
        json!({
            "socket_path": self.socket_path.to_string_lossy(),
            "socket_present": self.socket_path.exists(),
            "writer_epoch": self.writer_epoch(),
            "active_handles": reg.by_session_id.len(),
            "fallback_to_core_count": self.fallback_count(),
            "workspace_default": defaults,
            "recovery": reg.recovery,
        })
    }

    pub(crate) async fn has_cached_session(&self, id: &str, created: u64) -> bool {
        self.registry.read().await.matches_created(id, created)
    }

    pub(crate) async fn cached_capability(&self, session_id: &str) -> Option<String> {
        self.registry.read().await.capability(session_id)
    }

    /// Direct spawn helper for interactive PTY, sign-in, or ACP/app-server Pipe sessions.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_direct(
        &self,
        name: String,
        launch_key: String,
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        env: BTreeMap<String, String>,
        mode: SessionMode,
        mut labels: BTreeMap<String, String>,
    ) -> Result<Terminal, Failure> {
        labels.entry("swarmhub.name".into()).or_insert(name);
        labels
            .entry("swarmhub.workspace".into())
            .or_insert_with(|| "agent".into());
        labels
            .entry("swarmhub.launch".into())
            .or_insert_with(|| launch_key.clone());
        labels.insert("swarmhub.backend".into(), "holder".into());

        let req = SpawnRequest {
            launch_key: launch_key.clone(),
            program,
            args,
            cwd,
            env,
            clear_env: false,
            mode,
            labels,
            pty_ring_bytes: None,
            spool_max_events: None,
            spool_max_bytes: None,
        };
        let mut client = self.connect_writer().await?;
        let resp = client.spawn(&req).await.map_err(map_client_error)?;
        let _ = client.detach().await;

        self.registry.write().await.upsert(resp.session.clone());
        self.persist_launch(&resp.session)?;
        Ok(session_info_to_terminal(&resp.session))
    }

    fn persist_launch(&self, session: &SessionInfo) -> Result<(), Failure> {
        let Some(history) = &self.history else {
            return Ok(());
        };
        let db = history.db().map_err(|_| Failure::Uncertain)?;
        let launch = Launch {
            backend: "holder".into(),
            launch_key: Some(session.launch_key.clone()),
            address: session.session_id.clone(),
            created_ms: session.created_ms,
            provider_session: None,
        };
        launch
            .record(&db, &self.workspace_id)
            .map_err(|_| Failure::Uncertain)?;
        Ok(())
    }

    fn resolve_mode(&self, source: &LaunchSource, key: &str) -> SessionMode {
        if let Some(history) = &self.history
            && let Ok(db) = history.reader()
            && crate::dispatch::structured::pinned(&db, key)
                .ok()
                .flatten()
                .is_some()
        {
            return SessionMode::Pipe;
        }
        match source {
            LaunchSource::DirectOpenCode(_, _) => SessionMode::Pipe,
            _ => SessionMode::Pty {
                cols: 100,
                rows: 30,
            },
        }
    }

    async fn resolve_command(
        &self,
        source: &LaunchSource,
    ) -> Result<(String, String, Vec<String>, Option<String>), Failure> {
        let current_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.into_os_string().into_string().ok())
            .unwrap_or_else(|| "swarmhub-herdr".into());
        match source {
            LaunchSource::DirectOpenCode(template, command) => Ok((
                template.clone(),
                "/bin/sh".into(),
                vec!["-c".into(), command.clone()],
                None,
            )),
            LaunchSource::Review(template, program, task) => {
                let (argv, _) = program.checked_argv()?;
                let Some((prog, rest)) = argv.split_first() else {
                    return Err(Failure::Input("Review program argv was empty."));
                };
                Ok((template.clone(), prog.clone(), rest.to_vec(), Some(task.clone())))
            }
            LaunchSource::Template(template, task)
            | LaunchSource::CodexHelper(template, task) => {
                let (prog, args) = self
                    .resolve_template_argv(template, &current_exe)
                    .await?;
                Ok((template.clone(), prog, args, Some(task.clone())))
            }
            LaunchSource::Warm(template) | LaunchSource::FixtureWarm { template, .. } => {
                let (prog, args) = self
                    .resolve_template_argv(template, &current_exe)
                    .await?;
                Ok((template.clone(), prog, args, None))
            }
            LaunchSource::Reviewed { role, task } => {
                let (prog, args) = self
                    .resolve_template_argv(&role.template, &current_exe)
                    .await?;
                Ok((role.template.clone(), prog, args, task.clone()))
            }
        }
    }

    async fn resolve_template_argv(
        &self,
        template: &str,
        current_exe: &str,
    ) -> Result<(String, Vec<String>), Failure> {
        if let Some(custom) = self.template_commands.read().await.get(template).cloned()
            && let Some((prog, rest)) = custom.split_first()
        {
            return Ok((prog.clone(), rest.to_vec()));
        }
        let lower = template.to_ascii_lowercase();
        let sub = if lower.contains("claude") {
            Some("run-claude")
        } else if lower.contains("codex") {
            Some("run-codex")
        } else if lower.contains("antigravity") || lower == "agy" {
            Some("run-antigravity")
        } else if lower.contains("opencode") {
            Some("run-opencode")
        } else if lower.contains("gemini") {
            Some("run-gemini")
        } else {
            None
        };
        if let Some(sub) = sub {
            return Ok((current_exe.to_owned(), vec![sub.to_owned()]));
        }
        Err(Failure::Rejected(
            "holder_template_unresolved".into(),
            format!("Holder backend cannot resolve template '{template}' command without an explicit mapping."),
        ))
    }

    /// Launch via `HolderBackend` when canary-selected, falling back cleanly to `Core`
    /// with an explicit diagnostic warning when the holder socket is unavailable and
    /// `policy.strict == false`, or returning a structured error when `policy.strict == true`.
    pub(crate) async fn launch_with_canary(
        &self,
        core: &Core,
        policy: BotSessionBackend,
        bot: Option<&str>,
        name: String,
        source: LaunchSource,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure> {
        if policy.session_backend == SessionBackendKind::Core {
            return core.launch_session(name, source, env).await;
        }
        let launch_key = env.key.to_owned();
        let mode = self.resolve_mode(&source, &launch_key);
        let (template, program, args, _task) = match self.resolve_command(&source).await {
            Ok(resolved) => resolved,
            Err(err) if !policy.strict => {
                self.fallback_to_core_count.fetch_add(1, Ordering::Relaxed);
                eprintln!(
                    "session_backend=holder command resolution failed ({err:?}); falling back to core for bot={bot:?} launch_key={launch_key}"
                );
                return core.launch_session(name, source, env).await;
            }
            Err(err) => return Err(err),
        };
        let env_map = build_holder_env(&env);
        let mut labels = BTreeMap::new();
        labels.insert("swarmhub.name".into(), name.clone());
        labels.insert("swarmhub.template".into(), template);
        let cwd = env
            .helper
            .as_ref()
            .and_then(|h| h.cwd)
            .or(env.workspace)
            .map(str::to_owned);
        match self
            .spawn_direct(
                name.clone(),
                launch_key.clone(),
                program,
                args,
                cwd,
                env_map,
                mode,
                labels,
            )
            .await
        {
            Ok(terminal) => Ok(terminal),
            Err(Failure::Unreachable) if !policy.strict => {
                self.fallback_to_core_count.fetch_add(1, Ordering::Relaxed);
                eprintln!(
                    "session_backend=holder socket unavailable at {}; falling back to core for bot={bot:?} launch_key={launch_key}",
                    self.socket_path.display()
                );
                core.launch_session(name, source, env).await
            }
            Err(Failure::Unreachable) => Err(Failure::Rejected(
                "holder_unavailable".into(),
                format!(
                    "Strict holder session backend required for bot {:?}, but holder socket {} is unavailable.",
                    bot,
                    self.socket_path.display()
                ),
            )),
            Err(other) => Err(other),
        }
    }
}

impl SessionBackend for HolderBackend {
    type Attachment = HolderAttachment;

    async fn list(&self) -> Result<Vec<Terminal>, Failure> {
        let mut client = self.connect_writer().await?;
        let resp = client.list().await.map_err(map_client_error)?;
        let _ = client.detach().await;
        let mut reg = self.registry.write().await;
        let mut out = Vec::with_capacity(resp.sessions.len());
        for info in resp.sessions {
            out.push(session_info_to_terminal(&info));
            reg.upsert(info);
        }
        Ok(out)
    }

    async fn get(&self, id: &str, created: u64) -> Result<Terminal, Failure> {
        let session_id = self.resolve_target_session_id(id, created).await;
        let mut client = self.connect_writer().await?;
        let info = client.get(&session_id).await.map_err(map_client_error)?;
        let _ = client.detach().await;
        if info.created_ms != created {
            return Err(Failure::Missing);
        }
        self.registry.write().await.upsert(info.clone());
        Ok(session_info_to_terminal(&info))
    }

    async fn launch_session(
        &self,
        name: String,
        source: LaunchSource,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure> {
        let mode = self.resolve_mode(&source, env.key);
        let (template, program, args, _task) = self.resolve_command(&source).await?;
        let env_map = build_holder_env(&env);
        let mut labels = BTreeMap::new();
        labels.insert("swarmhub.name".into(), name.clone());
        labels.insert("swarmhub.template".into(), template);
        let cwd = env
            .helper
            .as_ref()
            .and_then(|h| h.cwd)
            .or(env.workspace)
            .map(str::to_owned);
        self.spawn_direct(
            name,
            env.key.to_owned(),
            program,
            args,
            cwd,
            env_map,
            mode,
            labels,
        )
        .await
    }

    async fn attach(
        &self,
        id: &str,
        created: u64,
        cols: u16,
        rows: u16,
        observe: bool,
    ) -> io::Result<Self::Attachment> {
        let session_id = self.resolve_target_session_id(id, created).await;
        let writer_epoch = (!observe).then(|| self.writer_epoch());
        let mut client = HolderClient::connect(
            &self.socket_path,
            if observe {
                "swarmhub-herdr-attach-observe"
            } else {
                "swarmhub-herdr-attach"
            },
            writer_epoch,
        )
        .await
        .map_err(client_err_to_io)?;

        let info = client.get(&session_id).await.map_err(client_err_to_io)?;
        if info.created_ms != created {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "holder session created_ms mismatch",
            ));
        }
        let capability = if observe {
            None
        } else {
            let cap = info
                .capability
                .clone()
                .or(self.cached_capability(&session_id).await)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "missing holder session capability",
                    )
                })?;
            if matches!(info.mode, SessionMode::Pty { .. }) {
                let _ = client.resize(&session_id, &cap, cols, rows).await;
            }
            Some(cap)
        };
        let req = AttachRequest {
            session_id: session_id.clone(),
            capability,
            observe,
            from_pty_cursor: if observe { None } else { Some(0) },
            after_event_seq: if matches!(info.mode, SessionMode::Pipe) {
                Some(0)
            } else {
                None
            },
        };
        let (session, stream) = client.into_attach(&req).await.map_err(client_err_to_io)?;
        Ok(HolderAttachment { session, stream })
    }

    async fn stage(
        &self,
        agent: &Terminal,
        name: &str,
        bytes: &[u8],
    ) -> Result<StagedFile, Failure> {
        agent.require_live()?;
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
            || name.contains('\0')
        {
            return Err(Failure::Input("Invalid staged filename."));
        }
        let base_dir = self
            .history
            .as_ref()
            .and_then(|h| h.file().parent().map(Path::to_path_buf))
            .or_else(|| self.socket_path.parent().map(Path::to_path_buf))
            .ok_or(Failure::Input("Missing holder staging directory."))?
            .join("holder-staged")
            .join(&agent.address);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base_dir)
            .map_err(|_| Failure::Uncertain)?;
        let path = base_dir.join(name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| Failure::Uncertain)?;
        io::Write::write_all(&mut file, bytes).map_err(|_| Failure::Uncertain)?;
        Ok(StagedFile {
            path: path.to_string_lossy().into_owned(),
            bytes: bytes.len(),
        })
    }

    async fn observe(&self, agent: &Terminal) -> Result<Output, Failure> {
        let session_id = self
            .resolve_target_session_id(&agent.address, agent.created_ms)
            .await;
        let mut client = self.connect_observer().await?;
        let info = client.get(&session_id).await.map_err(map_client_error)?;
        if info.created_ms != agent.created_ms {
            let _ = client.detach().await;
            return Err(Failure::Missing);
        }
        let output = match info.mode {
            SessionMode::Pty { .. } => {
                let read = client
                    .read_pty(&session_id, 0, Some(MAX_PTY_READ_BYTES))
                    .await
                    .map_err(map_client_error)?;
                let raw = STANDARD.decode(&read.data_b64).unwrap_or_default();
                let text = String::from_utf8_lossy(&raw).into_owned();
                Output::new(text, Some(!read.truncated && read.gap_bytes == 0))
            }
            SessionMode::Pipe => {
                let replay = client
                    .replay_events(&session_id, 0, Some(MAX_REPLAY_LIMIT))
                    .await
                    .map_err(map_client_error)?;
                let mut text = String::new();
                for event in &replay.events {
                    match &event.kind {
                        EventKind::PipeOutput { data_b64, .. } => {
                            if let Ok(raw) = STANDARD.decode(data_b64) {
                                text.push_str(&String::from_utf8_lossy(&raw));
                            }
                        }
                        EventKind::StructuredFrame { stream, payload } => {
                            text.push_str(&format!("[{stream}] {payload}\n"));
                        }
                        _ => {}
                    }
                }
                Output::new(text, Some(!replay.truncated && replay.gap_events == 0))
            }
        };
        let _ = client.detach().await;
        Ok(output)
    }

    async fn end_session(&self, agent: &Terminal) -> Result<Terminal, Failure> {
        let session_id = self
            .resolve_target_session_id(&agent.address, agent.created_ms)
            .await;
        let mut client = self.connect_writer().await?;
        let info = client.get(&session_id).await.map_err(map_client_error)?;
        if info.created_ms != agent.created_ms {
            let _ = client.detach().await;
            return Err(Failure::Missing);
        }
        let cap = info
            .capability
            .clone()
            .or(self.cached_capability(&session_id).await)
            .ok_or_else(|| {
                Failure::Rejected(
                    "invalid_capability".into(),
                    "Missing holder capability for session.".into(),
                )
            })?;
        if info.state == SessionState::Running {
            let _ = client.signal(&session_id, &cap, "SIGTERM", Some(true)).await;
        }
        let reaped = client
            .reap(&session_id, &cap, true)
            .await
            .map_err(map_client_error)?;
        let _ = client.detach().await;
        self.registry.write().await.remove(&session_id);

        let mut ended_info = info;
        ended_info.state = SessionState::Exited;
        ended_info.exit_code = reaped.exit_code;
        ended_info.exit_signal = reaped.exit_signal;
        Ok(session_info_to_terminal(&ended_info))
    }
}

fn build_holder_env(env: &LaunchEnv<'_>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert("SWARMHUB_JOURNAL".into(), env.journal.to_owned());
    map.insert("SWARMHUB_LAUNCH_KEY".into(), env.key.to_owned());
    map.insert(
        "SWARMHUB_APPROVAL_SOCKET".into(),
        env.approval_socket.to_owned(),
    );
    map.insert(
        crate::agent::TOOL_REVIEW_ENV.into(),
        if env.review_every_tool { "1" } else { "" }.into(),
    );
    map.insert(
        crate::bot_agent_settings::AUTO_ENV.into(),
        if env.auto_mode { "1" } else { "" }.into(),
    );
    if let Some(results) = env.results {
        map.insert("SWARMHUB_RESULTS".into(), results.to_owned());
    }
    if let Some(first_task) = env.opencode_first_task {
        map.insert(
            crate::opencode_agent::first_task::ENV.into(),
            first_task.to_owned(),
        );
    }
    if let Some((session, _)) = &env.vault_session {
        map.insert(crate::vault::SESSION_ENV.into(), session.clone());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(path) = exe.to_str()
    {
        map.insert("SWARMHUB_PUBLISHER".into(), path.to_owned());
    }
    map.insert(crate::vault::KEY_FILE.into(), String::new());
    map
}

pub(crate) fn session_info_to_terminal(info: &SessionInfo) -> Terminal {
    let live = info.state == SessionState::Running;
    let reason = if live {
        None
    } else if let Some(sig) = info.exit_signal {
        Some(format!("signal {sig}"))
    } else {
        Some("exited".into())
    };
    let name = info.labels.get("swarmhub.name").cloned();
    let template = info.labels.get("swarmhub.template").cloned();
    Terminal::from_holder(
        info.session_id.clone(),
        info.created_ms,
        info.pid,
        live,
        info.exit_code,
        reason,
        info.cols,
        info.rows,
        name,
        template,
        info.launch_key.clone(),
        info.labels.clone(),
    )
}

fn map_client_error(err: ClientError) -> Failure {
    match err {
        ClientError::Io(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            Failure::Unreachable
        }
        ClientError::Io(_) => Failure::Unreachable,
        ClientError::Rpc(e) if e.code == "session_not_found" => Failure::Missing,
        ClientError::Rpc(e) => Failure::Rejected(e.code, e.message),
        ClientError::Protocol(_) => Failure::Protocol,
    }
}

fn client_err_to_io(err: ClientError) -> io::Error {
    match err {
        ClientError::Io(e) => e,
        ClientError::Rpc(e) if e.code == "session_not_found" => {
            io::Error::new(io::ErrorKind::NotFound, e.message)
        }
        ClientError::Rpc(e) => io::Error::other(format!("{}: {}", e.code, e.message)),
        ClientError::Protocol(msg) => io::Error::new(io::ErrorKind::InvalidData, msg),
    }
}

static HOLDERS: OnceLock<Mutex<HashMap<PathBuf, HolderBackend>>> = OnceLock::new();

/// Per-workspace `HolderBackend` registry keyed by history journal file path.
pub(crate) fn holder_for(history: &History) -> HolderBackend {
    let key = history.file().to_path_buf();
    let registry = HOLDERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| {
            let socket = crate::holder::default_socket_path().unwrap_or_else(|_| {
                history
                    .file()
                    .parent()
                    .unwrap_or_else(|| Path::new("/tmp"))
                    .join("holder.sock")
            });
            let epoch = history
                .reader()
                .ok()
                .and_then(|db| crate::dispatch::attempts::current_epoch(&db).ok())
                .unwrap_or(1)
                .max(1) as u64;
            HolderBackend::new(socket, epoch, "holder", Some(history.clone()))
        })
        .clone()
}

/// Register an explicit `HolderBackend` for a workspace `History` (used by tests and custom socket wiring).
#[cfg(test)]
pub(crate) fn set_holder_for_test(history: &History, backend: HolderBackend) {
    let key = history.file().to_path_buf();
    let registry = HOLDERS.get_or_init(|| Mutex::new(HashMap::new()));
    registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, backend);
}

/// Check whether `(id, created)` resolves to a holder-backed session in `session_launches`
/// or the live `HolderBackend` registry. Never claims legacy Core sessions.
pub(crate) async fn is_holder_session(history: &History, id: &str, created: u64) -> bool {
    if holder_for(history).has_cached_session(id, created).await {
        return true;
    }
    if let Ok(db) = history.reader()
        && let Ok(Some(launch)) = Launch::resolve_holder_or_address(&db, id, created)
        && launch.backend == "holder"
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dispatch::attempts::init_epoch,
        holder::{
            auth::bind_private_socket,
            server::{HolderConfig, HolderServer},
        },
    };
    use std::time::Duration;
    use tokio::sync::watch;

    async fn start_test_holder() -> (tempfile::TempDir, PathBuf, watch::Sender<bool>) {
        let dir = tempfile::Builder::new()
            .prefix("shld-be-")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = dir.path().join("st").join("h.sock");
        let listener = bind_private_socket(&sock).unwrap();
        let server = HolderServer::new(HolderConfig::default()).unwrap();
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = server.serve(listener, rx).await;
        });
        (dir, sock, tx)
    }

    #[tokio::test]
    async fn holder_backend_lifecycle_pty_pipe_persist_and_startup_recovery() {
        let (_hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["Canary"]);

        // Epoch 1 startup.
        let epoch1 = {
            let mut db = crate::history::connection(history.file()).unwrap();
            init_epoch(&mut db, 1000).unwrap().0 as u64
        };
        let backend1 = HolderBackend::new(sock.clone(), epoch1, "ws-1", Some(history.clone()));
        backend1
            .register_template_command(
                "echo-pty",
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'pty-hello-1\\n'; sleep 30".into(),
                ],
            )
            .await;

        // 1. Launch PTY session through SessionBackend::launch_session.
        let pty_term = backend1
            .launch_session(
                "canary-pty".into(),
                LaunchSource::Warm("echo-pty".into()),
                LaunchEnv {
                    auto_mode: false,
                    review_every_tool: false,
                    key: "lk-pty-01",
                    journal: history.file().to_str().unwrap(),
                    approval_socket: "",
                    vault_session: None,
                    model: None,
                    effort: None,
                    results: None,
                    opencode_first_task: None,
                    helper: None,
                    workspace: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(pty_term.state, "live");
        assert_eq!(pty_term.launch_key(), Some("lk-pty-01"));

        // Verify persisted in session_launches.
        {
            let db = history.reader().unwrap();
            let resolved = Launch::resolve(&db, "ws-1", "holder:lk-pty-01", pty_term.created_ms)
                .unwrap()
                .expect("persisted launch row");
            assert_eq!(resolved.backend, "holder");
            assert_eq!(resolved.address, pty_term.address);
            assert!(resolved.matches(&pty_term));
            let by_addr = Launch::resolve_holder_or_address(&db, &pty_term.address, pty_term.created_ms)
                .unwrap()
                .expect("resolve by address");
            assert_eq!(by_addr.backend, "holder");
        }

        // 2. Launch Pipe session directly (ACP/app-server style).
        let pipe_term = backend1
            .spawn_direct(
                "canary-pipe".into(),
                "lk-pipe-01".into(),
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf 'pipe-line-1\\n'; sleep 30".into(),
                ],
                None,
                BTreeMap::new(),
                SessionMode::Pipe,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(pipe_term.state, "live");

        // Wait briefly for child output to enter buffers.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let pty_out = backend1.observe(&pty_term).await.unwrap();
            let pipe_out = backend1.observe(&pipe_term).await.unwrap();
            if pty_out.text.contains("pty-hello-1") && pipe_out.text.contains("pipe-line-1") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for output");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        // 3. Simulate parent restart with incremented writer_epoch -> startup recovery.
        let epoch2 = {
            let mut db = crate::history::connection(history.file()).unwrap();
            init_epoch(&mut db, 2000).unwrap().0 as u64
        };
        assert!(epoch2 > epoch1);
        let backend2 = HolderBackend::new(sock.clone(), epoch2, "ws-1", Some(history.clone()));
        let report = backend2.recover_startup().await.unwrap();
        assert!(report.connected);
        assert_eq!(report.writer_epoch, epoch2);
        assert_eq!(report.total_sessions, 2);
        assert_eq!(report.running_sessions, 2);
        assert_eq!(report.rehydrated_capabilities, 2);

        // Stale parent (epoch1) is now fenced on writes!
        let stale_end = backend1.end_session(&pty_term).await;
        assert!(matches!(stale_end, Err(Failure::Rejected(code, _)) if code == "stale_writer_epoch"));

        // New parent (epoch2) can list, get, stage, observe, and cleanly end both sessions.
        let listed = backend2.list().await.unwrap();
        assert_eq!(listed.len(), 2);
        let fetched = backend2.get("holder:lk-pty-01", pty_term.created_ms).await.unwrap();
        assert_eq!(fetched.address, pty_term.address);
        let staged = backend2.stage(&pty_term, "note.txt", b"staged-ok").await.unwrap();
        assert_eq!(staged.bytes, 9);
        assert_eq!(fs::read(&staged.path).unwrap(), b"staged-ok");

        let ended_pty = backend2.end_session(&pty_term).await.unwrap();
        assert_eq!(ended_pty.state, "exited");
        let ended_pipe = backend2.end_session(&pipe_term).await.unwrap();
        assert_eq!(ended_pipe.state, "exited");
        assert!(backend2.list().await.unwrap().is_empty());

        let _ = shutdown.send(true);
    }

    #[tokio::test]
    async fn canary_fallback_and_strict_holder_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let missing_sock = dir.path().join("missing-holder.sock");
        let (_jdir, history) = crate::bots::testing::journal(&["BotA"]);
        let backend = HolderBackend::new(missing_sock, 1, "ws-1", Some(history.clone()));
        backend
            .register_template_command("test-tpl", vec!["/bin/true".into()])
            .await;

        // Missing core socket too -> fallback tries Core and fails with Core's Unreachable,
        // incrementing fallback_to_core_count.
        let core = Core(dir.path().join("missing-core.sock"));
        let env = || LaunchEnv {
            auto_mode: false,
            review_every_tool: false,
            key: "lk-fb-1",
            journal: history.file().to_str().unwrap(),
            approval_socket: "",
            vault_session: None,
            model: None,
            effort: None,
            results: None,
            opencode_first_task: None,
            helper: None,
            workspace: None,
        };

        // 1. Strict holder refuses with structured `holder_unavailable` without touching Core.
        let strict_res = backend
            .launch_with_canary(
                &core,
                BotSessionBackend {
                    session_backend: SessionBackendKind::Holder,
                    strict: true,
                },
                Some("bot-a"),
                "bot-a".into(),
                LaunchSource::Warm("test-tpl".into()),
                env(),
            )
            .await;
        assert!(
            matches!(strict_res, Err(Failure::Rejected(ref code, _)) if code == "holder_unavailable"),
            "expected holder_unavailable, got {:?}",
            strict_res.err()
        );
        assert_eq!(backend.fallback_count(), 0);

        // 2. Non-strict holder falls back cleanly to Core (recording fallback counter).
        let fallback_res = backend
            .launch_with_canary(
                &core,
                BotSessionBackend {
                    session_backend: SessionBackendKind::Holder,
                    strict: false,
                },
                Some("bot-a"),
                "bot-a".into(),
                LaunchSource::Warm("test-tpl".into()),
                env(),
            )
            .await;
        assert!(matches!(fallback_res, Err(Failure::Unreachable)));
        assert_eq!(backend.fallback_count(), 1);
    }

    #[test]
    fn bot_session_backend_persistence_defaults_to_core() {
        let (_dir, history) = crate::bots::testing::journal(&["Main"]);
        let db = history.db().unwrap();
        assert_eq!(
            get_bot_session_backend(&db, "bot-1").unwrap(),
            BotSessionBackend {
                session_backend: SessionBackendKind::Core,
                strict: false
            }
        );
        // Core + strict is invalid.
        assert!(set_bot_session_backend(&db, "bot-1", SessionBackendKind::Core, true).is_err());
        // Holder non-strict and strict persist cleanly.
        set_bot_session_backend(&db, "bot-1", SessionBackendKind::Holder, false).unwrap();
        assert_eq!(
            get_bot_session_backend(&db, "bot-1").unwrap(),
            BotSessionBackend {
                session_backend: SessionBackendKind::Holder,
                strict: false
            }
        );
        set_bot_session_backend(&db, "bot-1", SessionBackendKind::Holder, true).unwrap();
        assert_eq!(
            get_bot_session_backend(&db, "bot-1").unwrap(),
            BotSessionBackend {
                session_backend: SessionBackendKind::Holder,
                strict: true
            }
        );
        let listed = list_bot_session_backends(&db).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed["bot-1"].session_backend, SessionBackendKind::Holder);
        assert!(listed["bot-1"].strict);
    }
}
