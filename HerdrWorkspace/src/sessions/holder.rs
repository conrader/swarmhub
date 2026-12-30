//! Workspace `SessionBackend` adapter for the upgrade-surviving session holder,
//! per-bot canary controls (`session_backend = core | holder`), fallback-to-Core
//! routing, and startup/restart recovery.

use super::{Launch, SessionBackend};
use crate::{
    core::{Core, Failure, FirstMessage, LaunchEnv, LaunchSource, Output, StagedFile, Terminal},
    history::History,
    holder::{
        client::{AttachedStream, ClientError, HolderClient},
        protocol::{
            AttachRequest, EventKind, MAX_INPUT_BYTES, MAX_PTY_READ_BYTES, MAX_REPLAY_LIMIT,
            SessionInfo, SessionMode, SessionState, SpawnRequest,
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
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::RwLock;

pub(crate) const WORKSPACE_SESSION_BACKEND_ENV: &str = "SWARMHUB_SESSION_BACKEND";
pub(crate) const WORKSPACE_HOLDER_STRICT_ENV: &str = "SWARMHUB_HOLDER_STRICT";
const END_SESSION_SIGTERM_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
/// Holds the files of messages, in one folder for each holder session.
const STAGED_FOLDER: &str = "holder-staged";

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

    /// Counts a launch that Core took over although the holder had started its session (`launch_agent`).
    pub(crate) fn count_fallback(&self) {
        self.fallback_to_core_count.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) async fn register_template_command(&self, template: impl Into<String>, argv: Vec<String>) {
        self.template_commands
            .write()
            .await
            .insert(template.into(), argv);
    }

    fn staged_root(&self) -> Option<PathBuf> {
        let beside = self
            .history
            .as_ref()
            .and_then(|h| h.file().parent())
            .or_else(|| self.socket_path.parent())?;
        Some(beside.join(STAGED_FOLDER))
    }

    /// Removes the files of a session that the holder no longer has. What cannot be removed stays and is logged:
    /// the session has ended all the same.
    async fn clear_staged(&self, session_id: &str) {
        let Some(root) = self.staged_root() else {
            return;
        };
        let id = session_id.to_owned();
        let removed = tokio::task::spawn_blocking(move || remove_staged(&root, &id)).await;
        if let Ok(Err(error)) = removed {
            eprintln!("The files staged for holder session {session_id:?} were not removed: {error}");
        }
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

    /// Look up the exact launch without acquiring a writer epoch. The registry
    /// and journal are only routing hints. Neither is evidence of liveness.
    pub(crate) async fn live_launch(&self, key: &str) -> Option<Terminal> {
        let cached = {
            let registry = self.registry.read().await;
            registry.by_launch_key.get(key)
                .and_then(|id| registry.by_session_id.get(id))
                .map(|handle| (handle.info.session_id.clone(), handle.info.created_ms))
        };
        let (id, created) = match cached {
            Some(launch) => launch,
            None => {
                // The Vault socket can be ready before startup recovery completes.
                let history = self.history.clone()?;
                let workspace_id = self.workspace_id.clone();
                let key = key.to_owned();
                tokio::task::spawn_blocking(move || {
                    let db = history.reader()?;
                    db.query_row(
                        "SELECT address, created_ms FROM session_launches
                         WHERE backend='holder' AND workspace_id=?1 AND launch_key=?2",
                        params![workspace_id, key],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                }).await.ok()?.ok()?
            }
        };
        let mut client = self.connect_observer().await.ok()?;
        let info = client.get(&id).await.ok()?;
        (info.session_id == id && info.created_ms == created && info.launch_key == key
            && info.state == SessionState::Running).then(|| session_info_to_terminal(&info))
    }

    pub(crate) async fn has_cached_session(&self, id: &str, created: u64) -> bool {
        self.registry.read().await.matches_created(id, created)
    }

    pub(crate) async fn cached_capability(&self, session_id: &str) -> Option<String> {
        self.registry.read().await.capability(session_id)
    }

    /// Direct spawn helper for interactive PTY, sign-in, or ACP/app-server Pipe sessions.
    #[cfg(test)]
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

    /// `command` is the command of the source's template as Core lists it.
    async fn resolve_command(
        &self,
        source: &LaunchSource,
        command: &str,
        env: &LaunchEnv<'_>,
    ) -> Result<PreparedLaunch, Failure> {
        let current_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.into_os_string().into_string().ok())
            .unwrap_or_else(|| "swarmhub-herdr".into());
        match source {
            LaunchSource::DirectOpenCode(template, command) => {
                let mut labels = BTreeMap::new();
                labels.insert("swarmhub.direct-template".into(), template.clone());
                Ok(PreparedLaunch {
                    template: template.clone(),
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), command.clone()],
                    task: None,
                    extra_labels: labels,
                    extra_env: BTreeMap::new(),
                    publisher_override: None,
                })
            }
            LaunchSource::Review(template, program, task) => {
                if let Some(task) = task {
                    crate::person_profile::validate_prompt(task)?;
                }
                let (argv, publisher) = program.checked_argv()?;
                let Some((prog, rest)) = argv.split_first() else {
                    return Err(Failure::Input("Review program argv was empty."));
                };
                let mut labels = BTreeMap::new();
                labels.insert("swarmhub.review-template".into(), template.clone());
                Ok(PreparedLaunch {
                    template: template.clone(),
                    program: prog.clone(),
                    args: rest.to_vec(),
                    task: task.clone(),
                    extra_labels: labels,
                    extra_env: BTreeMap::new(),
                    publisher_override: Some(publisher.to_owned()),
                })
            }
            LaunchSource::Template(template, task)
            | LaunchSource::CodexHelper(template, task) => {
                crate::person_profile::validate_prompt(task)?;
                let resolved = self.resolve_template_argv(template, command).await?;
                Ok(PreparedLaunch {
                    template: template.clone(),
                    program: resolved.program,
                    args: resolved.args,
                    task: Some(task.clone()),
                    extra_labels: BTreeMap::new(),
                    extra_env: resolved.env,
                    publisher_override: None,
                })
            }
            LaunchSource::Warm(template) => {
                let resolved = self.resolve_template_argv(template, command).await?;
                Ok(PreparedLaunch {
                    template: template.clone(),
                    program: resolved.program,
                    args: resolved.args,
                    task: None,
                    extra_labels: BTreeMap::new(),
                    extra_env: resolved.env,
                    publisher_override: None,
                })
            }
            LaunchSource::FixtureWarm { .. } => Err(Failure::Rejected(
                "holder_fixture_unsupported".into(),
                "Holder backend does not run Core fixture launches.".into(),
            )),
            LaunchSource::Reviewed { role, task } => {
                if !env.review_every_tool
                    || env.auto_mode
                    || role.command_sha256.is_empty()
                    || role.program.is_empty()
                {
                    return Err(Failure::Input(crate::bot_agent_settings::ROLE_UNAVAILABLE));
                }
                if let Some(t) = task.as_deref() {
                    crate::person_profile::validate_prompt(t)?;
                }
                let resolved = self.resolve_template_argv(&role.template, command).await?;
                // Verify resolved executable/program and command digest match `role` BEFORE
                // stamping REVIEWED_LABEL (fail closed on any mismatch).
                if same_executable(&resolved.program, &current_exe) {
                    let resolved_program = resolved
                        .args
                        .first()
                        .map(String::as_str)
                        .and_then(wrapper_program_for_subcommand);
                    if resolved_program != Some(role.program.as_str()) {
                        return Err(Failure::Rejected(
                            "reviewed_command_mismatch".into(),
                            format!(
                                "Resolved reviewed program {resolved_program:?} does not match expected role program '{}'.",
                                role.program
                            ),
                        ));
                    }
                    // Adding the flag here would run a command that nobody approved for this role.
                    if !resolved.args.iter().any(|a| a == "--workspace-approvals") {
                        return Err(Failure::Rejected(
                            "reviewed_command_mismatch".into(),
                            "Reviewed role must run its wrapper with workspace approvals.".into(),
                        ));
                    }
                } else if cfg!(not(test)) {
                    return Err(Failure::Rejected(
                        "reviewed_command_mismatch".into(),
                        "Reviewed role must execute the verified workspace wrapper executable."
                            .into(),
                    ));
                }
                let actual_sha256 =
                    crate::bot_agent_settings::ReviewedRole::command_digest(&resolved.command);
                if actual_sha256 != role.command_sha256 {
                    return Err(Failure::Rejected(
                        "reviewed_command_mismatch".into(),
                        format!(
                            "Resolved command digest {actual_sha256} does not match expected reviewed role digest {}.",
                            role.command_sha256
                        ),
                    ));
                }
                let mut labels = BTreeMap::new();
                labels.insert(crate::core::REVIEWED_LABEL.into(), actual_sha256.clone());
                labels.insert("swarmhub.reviewed-core".into(), role.core.clone());
                labels.insert("swarmhub.reviewed-bot".into(), role.bot.clone());
                labels.insert("swarmhub.reviewed-program".into(), role.program.clone());

                let mut extra_env = resolved.env;
                extra_env.insert("SWARMHUB_REVIEWED_CORE".into(), role.core.clone());
                extra_env.insert("SWARMHUB_REVIEWED_BOT".into(), role.bot.clone());
                extra_env.insert("SWARMHUB_REVIEWED_PROGRAM".into(), role.program.clone());
                extra_env.insert("SWARMHUB_REVIEWED_COMMAND_SHA256".into(), actual_sha256);

                Ok(PreparedLaunch {
                    template: role.template.clone(),
                    program: resolved.program,
                    args: resolved.args,
                    task: task.clone(),
                    extra_labels: labels,
                    extra_env,
                    publisher_override: None,
                })
            }
        }
    }

    /// The holder starts what the template says, with its own flags. A template's name says nothing about them:
    /// a session started without `--workspace-approvals` would never ask the workspace for permission.
    async fn resolve_template_argv(
        &self,
        template: &str,
        command: &str,
    ) -> Result<TemplateCommand, Failure> {
        if let Some(custom) = self.template_commands.read().await.get(template).cloned()
            && let Some((prog, rest)) = custom.split_first()
        {
            return Ok(TemplateCommand {
                command: format_argv_command(prog, rest),
                program: prog.clone(),
                args: rest.to_vec(),
                env: BTreeMap::new(),
            });
        }
        TemplateCommand::parse(command).ok_or_else(|| Failure::Rejected(
            "holder_template_unresolved".into(),
            format!("Holder backend cannot start template '{template}': Core lists no command for it."),
        ))
    }

    async fn spawn_prepared(
        &self,
        name: String,
        prepared: PreparedLaunch,
        env: &LaunchEnv<'_>,
        mode: SessionMode,
    ) -> Result<Terminal, Failure> {
        if !crate::core::valid_name(&name) || !crate::core::valid_name(&prepared.template) {
            return Err(Failure::Input(
                "Use 1–32 lowercase letters, digits, dots, dashes or underscores for the agent and template names.",
            ));
        }

        let mut env_map = build_holder_env(env, &prepared.template);
        // Apply managed AI account credentials just like Core::launch.
        let managed_dir =
            crate::ai_accounts::credential_dir(Path::new(env.journal), &prepared.template);
        let _account_guard = if let Some(dir) = managed_dir {
            let guard = crate::ai_accounts::MUTATION.lock().await;
            if !dir.is_dir() {
                return Err(Failure::Input("This AI account no longer exists."));
            }
            for (k, v) in crate::ai_accounts::environment(&prepared.template, &dir) {
                env_map.insert(k.to_owned(), v);
            }
            env_map.insert(
                "SWARMHUB_AI_ACCOUNT_TEMPLATE".into(),
                prepared.template.clone(),
            );
            Some(guard)
        } else {
            None
        };
        for (k, v) in prepared.extra_env {
            env_map.insert(k, v);
        }
        if let Some(publisher) = prepared.publisher_override {
            env_map.insert("SWARMHUB_PUBLISHER".into(), publisher);
        }

        let mut labels = prepared.extra_labels;
        labels.insert("swarmhub.name".into(), name.clone());
        labels.insert("swarmhub.template".into(), prepared.template);
        labels
            .entry("swarmhub.workspace".into())
            .or_insert_with(|| "agent".into());
        labels
            .entry("swarmhub.launch".into())
            .or_insert_with(|| env.key.to_owned());
        labels.insert("swarmhub.backend".into(), "holder".into());
        if let Some((_, kid)) = &env.vault_session {
            labels.insert("swarmhub.vault_kid".into(), (*kid).to_owned());
        }
        if let Some(helper) = &env.helper {
            labels.insert("swarmhub.helper_parent".into(), helper.parent.to_owned());
        }

        // The same default as in `Core::launch`. Without it the session would start in the holder's own folder.
        let cwd = match env.helper.as_ref().and_then(|h| h.cwd).or(env.workspace) {
            Some(path) => Some(path.to_owned()),
            None => crate::core::agent_cwd()
                .map_err(|_| Failure::Input(crate::core::AGENT_CWD_ERROR))?,
        };

        let req = SpawnRequest {
            launch_key: env.key.to_owned(),
            program: prepared.program,
            args: prepared.args,
            cwd,
            env: env_map,
            clear_env: false,
            mode,
            labels,
            pty_ring_bytes: None,
            spool_max_events: None,
            spool_max_bytes: None,
        };
        let mut client = self.connect_writer().await?;
        let resp = client.spawn(&req).await.map_err(|error| match error {
            // The holder was there and may have taken the request, so the session can run although its answer was
            // lost. `Unreachable` would start a second one in Core, or report that nothing was started.
            ClientError::Io(_) => Failure::Uncertain,
            error => map_client_error(error),
        })?;

        self.registry.write().await.upsert(resp.session.clone());
        self.persist_launch(&resp.session)?;
        let mut terminal = session_info_to_terminal(&resp.session);

        // Deliver initial task prompt faithfully via holder `session.input` instead of dropping it,
        // but never re-inject it on an idempotent retry (`resp.already_existed == true`).
        if !resp.already_existed
            && let Some(task) = prepared.task
        {
            let cap = resp
                .session
                .capability
                .clone()
                .or(self.cached_capability(&resp.session.session_id).await);
            if let Some(cap) = cap {
                let mut payload = task.into_bytes();
                match mode {
                    SessionMode::Pty { .. } => {
                        if !payload.ends_with(b"\r") && !payload.ends_with(b"\n") {
                            payload.push(b'\r');
                        }
                    }
                    SessionMode::Pipe => {
                        if !payload.ends_with(b"\n") {
                            payload.push(b'\n');
                        }
                    }
                }
                let mut delivery_err: Option<String> = None;
                for chunk in payload.chunks(MAX_INPUT_BYTES) {
                    if let Err(err) = client
                        .send_input(&resp.session.session_id, &cap, chunk)
                        .await
                    {
                        delivery_err = Some(format!("Holder initial task delivery failed: {err}"));
                        break;
                    }
                }
                terminal.first_message = Some(match delivery_err {
                    None => FirstMessage {
                        sent: true,
                        reason: None,
                    },
                    Some(reason) => FirstMessage {
                        sent: false,
                        reason: Some(reason),
                    },
                });
            } else {
                terminal.first_message = Some(FirstMessage {
                    sent: false,
                    reason: Some("Missing holder session capability for initial task delivery.".into()),
                });
            }
        }

        let _ = client.detach().await;
        Ok(terminal)
    }

    /// Launch via `HolderBackend` when canary-selected, falling back cleanly to `Core`
    /// with an explicit diagnostic warning when the holder socket is unavailable (or a
    /// launch option is unsupported by holder) and `policy.strict == false`, or returning
    /// a structured error when `policy.strict == true`. `command` is what Core lists for the template.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn launch_with_canary(
        &self,
        core: &Core,
        policy: BotSessionBackend,
        bot: Option<&str>,
        name: String,
        source: LaunchSource,
        command: &str,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure> {
        if policy.session_backend == SessionBackendKind::Core {
            return core.launch_session(name, source, env).await;
        }
        let launch_key = env.key.to_owned();
        let mode = self.resolve_mode(&source, &launch_key);
        let prepared = match self.resolve_command(&source, command, &env).await {
            Ok(resolved) => resolved,
            Err(Failure::Rejected(code, msg))
                if !policy.strict
                    && matches!(
                        code.as_str(),
                        "holder_template_unresolved" | "holder_fixture_unsupported"
                    ) =>
            {
                self.fallback_to_core_count.fetch_add(1, Ordering::Relaxed);
                eprintln!(
                    "session_backend=holder command resolution failed ({code}: {msg}); falling back to core for bot={bot:?} launch_key={launch_key}"
                );
                return core.launch_session(name, source, env).await;
            }
            Err(err) => return Err(err),
        };
        let started = match crate::launch_capacity::reserve_in_holder(self).await {
            // The place is held until the session has started. A fallback to Core reserves its own.
            Ok(_place) => self.spawn_prepared(name.clone(), prepared, &env, mode).await,
            Err(refused) => Err(refused),
        };
        match started {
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

/// A template's command, ready to start without Core.
#[derive(Debug, PartialEq)]
struct TemplateCommand {
    program: String,
    args: Vec<String>,
    /// Assignments in front of the program, such as the credential folder of a managed AI account.
    env: BTreeMap<String, String>,
    /// The command as the template has it. A reviewed role is approved for exactly this text.
    command: String,
}

impl TemplateCommand {
    /// Plain words start directly, so that the session is the program itself. A command that needs a shell
    /// (quotes, expansions, pipes) goes to one unchanged. `None` when the template names no program.
    fn parse(command: &str) -> Option<Self> {
        let shell = || Self {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), command.to_owned()],
            env: BTreeMap::new(),
            command: command.to_owned(),
        };
        if command.trim().is_empty() {
            return None;
        }
        // `literal_words` refuses everything else that a shell would change.
        if command.contains(['~', '*', '?', '[', '{', '!']) {
            return Some(shell());
        }
        // Peel unquoted leading NAME=VALUE assignments before `literal_words`, so an assignment prefix
        // followed by a single-quoted executable path with spaces still executes directly (and a quoted
        // first word containing '=' is never mistaken for an assignment).
        let mut rest = command.trim_start();
        let mut env = BTreeMap::new();
        while !rest.is_empty() {
            let split = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let word = &rest[..split];
            if word.contains(['\'', '"', '\\', '$', '`', ';', '|', '&', '<', '>', '(', ')']) {
                break;
            }
            let Some((name, value)) = crate::runtimes::assignment(word) else {
                break;
            };
            env.insert(name.to_owned(), value.to_owned());
            rest = rest[split..].trim_start();
        }
        if rest.is_empty() {
            return None;
        }
        let Some(words) = crate::runtimes::literal_words(rest) else {
            return Some(shell());
        };
        let mut words = words;
        let program = words.next()?;
        if matches!(
            program,
            "exec" | "command" | "unset" | "export" | "cd" | "eval" | "." | "source" | "set" | "trap"
                | "builtin" | "ulimit" | "umask" | "alias" | "unalias" | "if" | "for" | "while"
                | "until" | "case" | "time"
        ) {
            return Some(shell());
        }
        Some(Self {
            program: program.to_owned(),
            args: words.map(str::to_owned).collect(),
            env,
            command: command.to_owned(),
        })
    }
}

struct PreparedLaunch {
    template: String,
    program: String,
    args: Vec<String>,
    task: Option<String>,
    extra_labels: BTreeMap<String, String>,
    extra_env: BTreeMap<String, String>,
    publisher_override: Option<String>,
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
        // This path has no template list, so only sources with a command of their own resolve.
        let prepared = self.resolve_command(&source, "", &env).await?;
        self.spawn_prepared(name, prepared, &env, mode).await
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
            // Replay buffered PTY history even when observe=true, and replay spooled events
            // (including Exited) for all sessions so attaching to an already-exited PTY emits `end`.
            from_pty_cursor: matches!(info.mode, SessionMode::Pty { .. }).then_some(0),
            after_event_seq: Some(0),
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
        if !names_staged_folder(&agent.address) {
            return Err(Failure::Input("Invalid holder session address."));
        }
        let base_dir = self
            .staged_root()
            .ok_or(Failure::Input("Missing holder staging directory."))?
            .join(&agent.address);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base_dir)
            .map_err(|_| Failure::Uncertain)?;
        // A folder for each file. Pasted screenshots often share one name, and the agent may still have to read
        // the earlier one from the path it was given.
        let folder = tempfile::Builder::new()
            .prefix("file-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&base_dir)
            .map_err(|_| Failure::Uncertain)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(folder.path().join(name))
            .map_err(|_| Failure::Uncertain)?;
        io::Write::write_all(&mut file, bytes).map_err(|_| Failure::Uncertain)?;
        let path = folder.keep().join(name);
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
                let complete =
                    !read.truncated && read.gap_bytes == 0 && read.next_cursor >= read.end_offset;
                Output::new(text, Some(complete))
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
                let complete = !replay.truncated
                    && replay.gap_events == 0
                    && replay.next_seq >= replay.latest_seq;
                Output::new(text, Some(complete))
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
        let info = match client.get(&session_id).await.map_err(map_client_error) {
            Ok(info) => info,
            Err(failure) => {
                let _ = client.detach().await;
                // It was reaped before, for example by an end whose answer was lost.
                if matches!(failure, Failure::Missing) {
                    self.registry.write().await.remove(&session_id);
                    self.clear_staged(&session_id).await;
                }
                return Err(failure);
            }
        };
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
        let mut reaped_cleanly = None;
        let deadline = tokio::time::Instant::now() + END_SESSION_SIGTERM_GRACE;
        if info.state == SessionState::Running {
            let _ = client.signal(&session_id, &cap, "SIGTERM", Some(true)).await;
        }
        loop {
            let leader_exited = match client.get(&session_id).await {
                Ok(current) => current.state == SessionState::Exited,
                Err(ClientError::Rpc(ref err)) if err.code == "session_not_found" => {
                    let _ = client.detach().await;
                    self.registry.write().await.remove(&session_id);
                    self.clear_staged(&session_id).await;
                    return Err(Failure::Missing);
                }
                Err(err) => {
                    let _ = client.detach().await;
                    return Err(map_client_error(err));
                }
            };
            if leader_exited {
                match client.reap(&session_id, &cap, false).await {
                    Ok(reaped) => {
                        reaped_cleanly = Some(reaped);
                        break;
                    }
                    Err(ClientError::Rpc(ref err)) if err.code == "session_running" => {
                        // Leader exited, but descendants in `-pgid` are still alive; wait out grace.
                    }
                    Err(err) => {
                        let _ = client.detach().await;
                        return Err(map_client_error(err));
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let reaped = match reaped_cleanly {
            Some(reaped) => reaped,
            None => match client.reap(&session_id, &cap, true).await {
                Ok(reaped) => reaped,
                Err(err) => {
                    let _ = client.detach().await;
                    return Err(map_client_error(err));
                }
            },
        };
        let _ = client.detach().await;
        self.registry.write().await.remove(&session_id);
        self.clear_staged(&session_id).await;

        let mut ended_info = info;
        ended_info.state = SessionState::Exited;
        ended_info.exit_code = reaped.exit_code;
        ended_info.exit_signal = reaped.exit_signal;
        Ok(session_info_to_terminal(&ended_info))
    }
}

/// Whether a session id is one plain folder name, so that joining it stays directly inside the staging folder.
fn names_staged_folder(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Deletes the folder of one session in `root`, and nothing else. `root` and the folder have to be real folders: a
/// link in either place could lead somewhere else. Links inside the folder are deleted, never followed.
fn remove_staged(root: &Path, session_id: &str) -> io::Result<()> {
    if !names_staged_folder(session_id) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a holder session id"));
    }
    let folder = root.join(session_id);
    for path in [root, folder.as_path()] {
        match fs::symlink_metadata(path) {
            Ok(found) if found.is_dir() => {}
            Ok(_) => return Err(io::Error::other(format!("{} is not a folder", path.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    fs::remove_dir_all(folder)
}

fn build_holder_env(env: &LaunchEnv<'_>, template: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert("SWARMHUB_JOURNAL".into(), env.journal.to_owned());
    map.insert("SWARMHUB_LAUNCH_KEY".into(), env.key.to_owned());
    map.insert("SWARMHUB_AI_ACCOUNT_TEMPLATE".into(), String::new());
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
    map.insert(
        crate::runtimes::MODEL_ENV.into(),
        env.model
            .and_then(crate::runtimes::LaunchModel::builtin)
            .unwrap_or_default()
            .to_owned(),
    );
    map.insert(
        crate::runtimes::CUSTOM_MODEL_ENV.into(),
        env.model
            .and_then(crate::runtimes::LaunchModel::environment)
            .unwrap_or_default()
            .to_owned(),
    );
    map.insert(
        crate::runtimes::EFFORT_ENV.into(),
        env.effort.unwrap_or_default().to_owned(),
    );
    map.insert(
        "SWARMHUB_RESULTS".into(),
        env.results.unwrap_or_default().to_owned(),
    );
    map.insert(
        crate::opencode_agent::first_task::ENV.into(),
        env.opencode_first_task.unwrap_or_default().to_owned(),
    );
    map.insert(
        crate::helpers::SPOOL_ENV.into(),
        crate::helpers::spool_directory()
            .and_then(|folder| folder.into_os_string().into_string().ok())
            .unwrap_or_default(),
    );
    if let Some((session, _)) = &env.vault_session {
        map.insert(crate::vault::SESSION_ENV.into(), session.clone());
    }
    if let Some(helper) = &env.helper {
        map.insert("SWARMHUB_HELPER_PARENT".into(), helper.parent.to_owned());
        if let Some(tmp_dir) = helper.tmp_dir {
            map.insert(crate::helpers::tmp::ENV.into(), tmp_dir.to_owned());
        }
    }
    if let Some((path, override_name, executable)) = crate::service::stock_ai_environment(template)
    {
        map.insert("PATH".into(), path.clone());
        map.insert(crate::service::AGENT_PATH_ENV.into(), path);
        map.insert(override_name.to_owned(), executable);
    } else if let Ok(path) = std::env::var(crate::service::AGENT_PATH_ENV)
        && !path.is_empty()
    {
        map.insert("PATH".into(), path);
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
    let mut terminal = Terminal::from_holder(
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
    );
    terminal.interactive = Some(!matches!(info.mode, SessionMode::Pipe));
    terminal
}

fn wrapper_program_for_subcommand(sub: &str) -> Option<&'static str> {
    match sub {
        "run-claude" => Some("claude"),
        "run-codex" => Some("codex"),
        "run-antigravity" => Some("antigravity"),
        "run-opencode" => Some("opencode"),
        "run-gemini" => Some("gemini"),
        _ => None,
    }
}

/// Whether `program` is the running workspace executable, also through a link to it.
fn same_executable(program: &str, current_exe: &str) -> bool {
    program == current_exe
        || (Path::new(program).is_absolute()
            && fs::canonicalize(program)
                .ok()
                .zip(fs::canonicalize(current_exe).ok())
                .is_some_and(|(program, exe)| program == exe))
}

fn format_argv_command(program: &str, args: &[String]) -> String {
    let mut out = String::from(program);
    for arg in args {
        out.push(' ');
        out.push_str(arg);
    }
    out
}

fn map_client_error(err: ClientError) -> Failure {
    match err {
        ClientError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied => Failure::Rejected(
            "holder_permission_denied".into(),
            format!("Refused holder socket due to security/permission check: {e}"),
        ),
        ClientError::Io(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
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

/// Returns `true` when this workspace has an active holder registry entry, any bot
/// configured for the holder backend, or any recorded holder session launch.
/// Prevents non-holder workspaces (and unit tests) from probing an unrelated host socket.
pub(crate) fn holder_active_for(history: &History) -> bool {
    if let Some(registry) = HOLDERS.get()
        && registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(history.file())
    {
        return true;
    }
    if let Ok(db) = history.reader() {
        if list_bot_session_backends(&db)
            .ok()
            .is_some_and(|map| map.values().any(|p| p.session_backend == SessionBackendKind::Holder))
        {
            return true;
        }
        if db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_launches WHERE backend='holder')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// Check whether `(id, created)` resolves to a holder-backed session in `session_launches`
/// or the live `HolderBackend` registry. Never claims legacy Core sessions.
pub(crate) async fn is_holder_session(history: &History, id: &str, created: u64) -> bool {
    // Asking must not register a backend: the registry keeps its journal open for good.
    if !holder_active_for(history) {
        return false;
    }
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
    async fn asking_about_a_session_does_not_register_a_holder_backend() {
        let (_jdir, history) = crate::bots::testing::journal(&["BotA"]);
        assert!(!is_holder_session(&history, "h_unknown", 1).await);
        assert!(!holder_active_for(&history), "asking registered a backend");
    }

    #[test]
    fn only_the_folder_of_the_session_itself_is_removed() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(STAGED_FOLDER);
        let outside = dir.path().join("outside");
        for folder in [root.join("h_1"), root.join("h_2"), outside.join("h_1")] {
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("note.txt"), b"kept").unwrap();
        }
        let kept = |folder: &Path| fs::read(folder.join("note.txt")).is_ok_and(|text| text == b"kept");

        // No name that leads out of the staging folder, or to the folder itself.
        let absolute = outside.join("h_1");
        for id in ["", ".", "..", "../outside", "../outside/h_1", "h_1/..", "h_1/", "holder:h_1", "h_1\0",
                   absolute.to_str().unwrap()] {
            assert!(remove_staged(&root, id).is_err(), "{id:?} was accepted");
        }
        assert!(kept(&root.join("h_1")) && kept(&root.join("h_2")) && kept(&outside.join("h_1")));

        // A link in place of the session's folder or of the staging folder is not followed.
        symlink(&outside, root.join("h_3")).unwrap();
        assert!(remove_staged(&root, "h_3").is_err());
        let linked = dir.path().join("linked");
        symlink(&outside, &linked).unwrap();
        assert!(remove_staged(&linked, "h_1").is_err());
        assert!(kept(&outside.join("h_1")));

        // Nor is one inside the folder.
        symlink(outside.join("h_1"), root.join("h_1").join("elsewhere")).unwrap();
        remove_staged(&root, "h_1").unwrap();
        assert!(!root.join("h_1").exists());
        assert!(kept(&root.join("h_2")) && kept(&outside.join("h_1")));

        // Nothing was staged for this session, or for any.
        remove_staged(&root, "h_1").unwrap();
        remove_staged(&dir.path().join("absent"), "h_1").unwrap();
    }

    #[tokio::test]
    async fn ending_a_session_removes_its_staged_files_and_no_others() {
        let (_hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["Canary"]);
        let backend = HolderBackend::new(sock, 1, "ws-staged", Some(history.clone()));
        let mut sessions = Vec::new();
        for key in ["lk-staged-1", "lk-staged-2"] {
            sessions.push(
                backend
                    .spawn_direct(
                        "canary".into(),
                        key.into(),
                        "/bin/sh".into(),
                        vec!["-c".into(), "sleep 30".into()],
                        None,
                        BTreeMap::new(),
                        SessionMode::Pipe,
                        BTreeMap::new(),
                    )
                    .await
                    .unwrap(),
            );
        }
        let (first, second) = (&sessions[0], &sessions[1]);
        let folder = |terminal: &Terminal| history.file().with_file_name(STAGED_FOLDER).join(&terminal.address);
        backend.stage(first, "a.txt", b"a").await.unwrap();
        backend.stage(first, "b.txt", b"b").await.unwrap();
        let other = backend.stage(second, "a.txt", b"other").await.unwrap();
        assert!(folder(first).is_dir());

        // An address that is a path is refused, and another start of the session ends and removes nothing.
        let mut astray = first.clone();
        astray.address = "../astray".into();
        assert!(matches!(backend.stage(&astray, "a.txt", b"a").await, Err(Failure::Input(_))));
        assert!(!history.file().with_file_name("astray").exists());
        let mut earlier = first.clone();
        earlier.created_ms -= 1;
        assert!(matches!(backend.end_session(&earlier).await, Err(Failure::Missing)));
        assert!(folder(first).is_dir());

        backend.end_session(first).await.unwrap();
        assert!(!folder(first).exists());
        assert_eq!(fs::read(&other.path).unwrap(), b"other");

        // An end that finds the session gone removes what is still there.
        backend.stage(first, "late.txt", b"late").await.unwrap();
        assert!(matches!(backend.end_session(first).await, Err(Failure::Missing)));
        assert!(!folder(first).exists());
        assert_eq!(fs::read(&other.path).unwrap(), b"other");

        backend.end_session(second).await.unwrap();
        assert!(!folder(second).exists());
        let _ = shutdown.send(true);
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
        // Another file of that name does not replace the first.
        let second = backend2.stage(&pty_term, "note.txt", b"another").await.unwrap();
        assert!(second.path.ends_with("/note.txt"));
        assert_eq!(fs::read(&second.path).unwrap(), b"another");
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
                "",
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
                "",
                env(),
            )
            .await;
        assert!(matches!(fallback_res, Err(Failure::Unreachable)));
        assert_eq!(backend.fallback_count(), 1);
    }

    #[test]
    fn a_template_command_keeps_its_program_flags_and_assignments() {
        let words = |list: &[&str]| list.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
        let parsed = |command: &str| {
            let parsed = TemplateCommand::parse(command).unwrap();
            assert_eq!(parsed.command, command, "a reviewed role is approved for the text as it stands");
            parsed
        };

        let stock = parsed("/opt/bin/swarmhub-herdr run-claude --workspace-approvals --workspace-preview");
        assert_eq!(stock.program, "/opt/bin/swarmhub-herdr");
        assert_eq!(stock.args, words(&["run-claude", "--workspace-approvals", "--workspace-preview"]));
        assert!(stock.env.is_empty());

        let account = parsed(
            "SWARMHUB_MANAGED_CODEX_HOME=L2E SWARMHUB_AI_ACCOUNT_TEMPLATE=swarmhub-codex-a1 /opt/bin/swarmhub-herdr run-codex --workspace-approvals",
        );
        assert_eq!(account.program, "/opt/bin/swarmhub-herdr");
        assert_eq!(account.args, words(&["run-codex", "--workspace-approvals"]));
        assert_eq!(
            account.env,
            BTreeMap::from([
                ("SWARMHUB_MANAGED_CODEX_HOME".to_owned(), "L2E".to_owned()),
                ("SWARMHUB_AI_ACCOUNT_TEMPLATE".to_owned(), "swarmhub-codex-a1".to_owned()),
            ])
        );

        let spaced = parsed("'/Users/Ada L/bin/swarmhub-herdr' run-codex --workspace-approvals");
        assert_eq!(spaced.program, "/Users/Ada L/bin/swarmhub-herdr");
        assert_eq!(spaced.args, words(&["run-codex", "--workspace-approvals"]));

        for shell in ["codex --config 'a b'", "~/bin/agent run", "agent *.md", "agent \"$HOME\" | tee log"] {
            let parsed = parsed(shell);
            assert_eq!((parsed.program.as_str(), parsed.args), ("/bin/sh", words(&["-c", shell])));
        }
        for nothing in ["", "  ", "ONLY=assignment"] {
            assert_eq!(TemplateCommand::parse(nothing), None);
        }
    }

    #[tokio::test]
    async fn the_holder_starts_the_command_of_the_template_and_does_not_guess_from_its_name() {
        let (hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["RealCommand"]);
        let backend = HolderBackend::new(sock, 1, "ws-command", Some(history.clone()));
        let core = Core(hdir.path().join("missing-core.sock"));
        let launch = async |key: &str, command: &str, strict: bool| {
            backend
                .launch_with_canary(
                    &core,
                    BotSessionBackend { session_backend: SessionBackendKind::Holder, strict },
                    Some("bot-real"),
                    "real-command".into(),
                    LaunchSource::Warm("swarmhub-codex".into()),
                    command,
                    LaunchEnv {
                        auto_mode: false,
                        review_every_tool: false,
                        key,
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
        };

        for (key, command, shown) in [
            ("lk-cmd-flags", "/bin/echo run-codex --workspace-approvals", "run-codex --workspace-approvals"),
            ("lk-cmd-env", "SWARMHUB_TEST_MARK=kept /usr/bin/printenv SWARMHUB_TEST_MARK", "kept"),
            ("lk-cmd-shell", "/bin/echo \"two words\" | /usr/bin/tr a-z A-Z", "TWO WORDS"),
        ] {
            let terminal = launch(key, command, true).await.unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let output = backend.observe(&terminal).await.unwrap();
                if output.text.contains(shown) {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline, "{command} showed: {}", output.text);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let _ = backend.end_session(&terminal).await;
        }

        // Core lists no command. The name says "codex", but not which flags the session needs.
        let refused = launch("lk-cmd-none", "", true).await;
        assert!(
            matches!(refused, Err(Failure::Rejected(ref code, _)) if code == "holder_template_unresolved"),
            "expected holder_template_unresolved, got {:?}",
            refused.err()
        );
        assert_eq!(backend.fallback_count(), 0);
        assert!(matches!(launch("lk-cmd-core", "", false).await, Err(Failure::Unreachable)));
        assert_eq!(backend.fallback_count(), 1, "a bot that is not strict goes to Core");
        let _ = shutdown.send(true);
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

    #[tokio::test]
    async fn holder_launch_propagates_prompt_model_effort_helper_and_reviewed_role() {
        use crate::{
            bot_agent_settings::ReviewedRole,
            core::HelperOf,
            runtimes::LaunchModel,
        };

        let (_hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["BotProp"]);
        let work_dir = tempfile::tempdir().unwrap();
        let work_canon = work_dir.path().canonicalize().unwrap();
        let backend = HolderBackend::new(sock.clone(), 1, "ws-prop", Some(history.clone()));

        let inspect_script = r#"
            IFS= read -r task_line
            printf 'TASK=%s\n' "$task_line"
            printf 'MODEL=%s\n' "$SWARMHUB_LAUNCH_MODEL"
            printf 'CUSTOM=%s\n' "$SWARMHUB_MODEL_ID"
            printf 'EFFORT=%s\n' "$SWARMHUB_EFFORT"
            printf 'HELPER=%s\n' "$SWARMHUB_HELPER_PARENT"
            printf 'PWD=%s\n' "$(pwd)"
            printf 'REV_CORE=%s\n' "$SWARMHUB_REVIEWED_CORE"
            printf 'REV_BOT=%s\n' "$SWARMHUB_REVIEWED_BOT"
            printf 'REV_PROG=%s\n' "$SWARMHUB_REVIEWED_PROGRAM"
            printf 'REV_SHA=%s\n' "$SWARMHUB_REVIEWED_COMMAND_SHA256"
            printf 'DONE_INSPECT\n'
            sleep 5
        "#;
        backend
            .register_template_command(
                "prop-tpl",
                vec!["/bin/sh".into(), "-c".into(), inspect_script.into()],
            )
            .await;

        // 1. Template launch with prompt + builtin model + effort + helper (parent & cwd) + vault_session.
        let model_builtin = LaunchModel::Builtin("gpt-5-codex".into());
        let term = backend
            .launch_session(
                "prop-agent".into(),
                LaunchSource::Template("prop-tpl".into(), "deliver-this-prompt".into()),
                LaunchEnv {
                    auto_mode: false,
                    review_every_tool: false,
                    key: "lk-prop-1",
                    journal: history.file().to_str().unwrap(),
                    approval_socket: "/tmp/appr.sock",
                    vault_session: Some(("vtok-1".into(), "kid-9")),
                    model: Some(&model_builtin),
                    effort: Some("high"),
                    results: Some("/tmp/res"),
                    opencode_first_task: None,
                    helper: Some(HelperOf {
                        parent: "parent-term-7",
                        cwd: Some(work_canon.to_str().unwrap()),
                        tmp_dir: None,
                    }),
                    workspace: None,
                },
            )
            .await
            .unwrap();
        assert!(
            term.first_message.as_ref().is_some_and(|m| m.sent),
            "expected first_message.sent == true"
        );
        assert_eq!(term.vault_kid(), Some("kid-9"));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let out = loop {
            let obs = backend.observe(&term).await.unwrap();
            if obs.text.contains("DONE_INSPECT") {
                break obs;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for inspect output: {}", obs.text);
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert!(out.text.contains("TASK=deliver-this-prompt"), "missing task prompt: {}", out.text);
        assert!(out.text.contains("MODEL=gpt-5-codex"), "missing model: {}", out.text);
        assert!(out.text.contains("EFFORT=high"), "missing effort: {}", out.text);
        assert!(out.text.contains("HELPER=parent-term-7"), "missing helper parent: {}", out.text);
        assert!(
            out.text.contains(&format!("PWD={}", work_canon.display())),
            "missing helper cwd: {}",
            out.text
        );
        let _ = backend.end_session(&term).await;

        // 2. Reviewed role launch: must reject when !review_every_tool or auto_mode == true,
        // and faithfully propagate role + custom model + prompt when valid and digest matches.
        let expected_digest =
            ReviewedRole::command_digest(&format!("/bin/sh -c {inspect_script}"));
        let role = ReviewedRole {
            core: "core-id-42".into(),
            bot: "bot-reviewed".into(),
            template: "prop-tpl".into(),
            program: "claude".into(),
            command_sha256: expected_digest.clone(),
        };
        let denied = backend
            .launch_session(
                "rev-denied".into(),
                LaunchSource::Reviewed {
                    role: role.clone(),
                    task: Some("should-not-run".into()),
                },
                LaunchEnv {
                    auto_mode: true,
                    review_every_tool: true,
                    key: "lk-rev-deny",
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
            .await;
        assert!(matches!(denied, Err(Failure::Input(_))));

        let model_custom = LaunchModel::Environment("custom-model-x".into());
        let rev_term = backend
            .launch_session(
                "rev-agent".into(),
                LaunchSource::Reviewed {
                    role: role.clone(),
                    task: Some("reviewed-task-42".into()),
                },
                LaunchEnv {
                    auto_mode: false,
                    review_every_tool: true,
                    key: "lk-rev-ok",
                    journal: history.file().to_str().unwrap(),
                    approval_socket: "",
                    vault_session: None,
                    model: Some(&model_custom),
                    effort: Some("medium"),
                    results: None,
                    opencode_first_task: None,
                    helper: None,
                    workspace: Some(work_canon.to_str().unwrap()),
                },
            )
            .await
            .unwrap();
        assert_eq!(rev_term.reviewed_command(), Some(expected_digest.as_str()));
        assert!(rev_term.first_message.as_ref().is_some_and(|m| m.sent));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let rev_out = loop {
            let obs = backend.observe(&rev_term).await.unwrap();
            if obs.text.contains("DONE_INSPECT") {
                break obs;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for reviewed output");
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert!(rev_out.text.contains("TASK=reviewed-task-42"), "missing reviewed task: {}", rev_out.text);
        assert!(rev_out.text.contains("CUSTOM=custom-model-x"), "missing custom model: {}", rev_out.text);
        assert!(rev_out.text.contains("EFFORT=medium"), "missing effort: {}", rev_out.text);
        assert!(rev_out.text.contains("REV_CORE=core-id-42"), "missing reviewed core: {}", rev_out.text);
        assert!(rev_out.text.contains("REV_BOT=bot-reviewed"), "missing reviewed bot: {}", rev_out.text);
        assert!(rev_out.text.contains("REV_PROG=claude"), "missing reviewed program: {}", rev_out.text);
        assert!(
            rev_out.text.contains(&format!("REV_SHA={expected_digest}")),
            "missing reviewed sha: {}",
            rev_out.text
        );

        let _ = backend.end_session(&rev_term).await;
        let _ = shutdown.send(true);
    }

    #[tokio::test]
    async fn end_session_waits_sigterm_grace_period_before_sigkill() {
        let (_hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["Grace"]);
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("clean-shutdown.txt");
        let backend = HolderBackend::new(sock.clone(), 1, "ws-grace", Some(history.clone()));

        let script = format!(
            "trap 'sleep 0.15; printf clean-term > \"{}\"; exit 0' TERM; printf 'TRAP-READY\\n'; while true; do sleep 0.1; done",
            marker.display()
        );
        let term = backend
            .spawn_direct(
                "grace-child".into(),
                "lk-grace-1".into(),
                "/bin/sh".into(),
                vec!["-c".into(), script],
                None,
                BTreeMap::new(),
                SessionMode::Pty { cols: 80, rows: 24 },
                BTreeMap::new(),
            )
            .await
            .unwrap();

        // Wait until trap is armed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let obs = backend.observe(&term).await.unwrap();
            if obs.text.contains("TRAP-READY") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "trap did not arm");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let ended = backend.end_session(&term).await.unwrap();
        assert_eq!(ended.state, "exited");
        assert_eq!(ended.exit_code, Some(0), "expected clean exit code 0, got reason={:?}", ended.reason);
        assert_eq!(ended.reason.as_deref(), Some("exited"));
        assert_eq!(fs::read_to_string(&marker).unwrap(), "clean-term");

        let _ = shutdown.send(true);
    }

    #[tokio::test]
    async fn observe_marks_large_unread_pty_and_pipe_output_incomplete() {
        let (_hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["Obs"]);
        let backend = HolderBackend::new(sock.clone(), 2, "ws-obs", Some(history.clone()));

        // 1. PTY ring larger than MAX_PTY_READ_BYTES with zero ring eviction (`truncated == false && gap_bytes == 0`),
        //    yet `next_cursor < end_offset` because total bytes exceed MAX_PTY_READ_BYTES!
        let mut hclient = HolderClient::connect(&sock, "obs-setup", Some(1))
            .await
            .unwrap();
        let pty_target_kb = (MAX_PTY_READ_BYTES / 1024) + 32;
        let pty_spawn = hclient
            .spawn(&SpawnRequest {
                launch_key: "lk-obs-pty".into(),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!("dd if=/dev/zero bs=1024 count={pty_target_kb} 2>/dev/null | tr '\\0' 'A'; sleep 10"),
                ],
                cwd: None,
                env: BTreeMap::new(),
                clear_env: false,
                mode: SessionMode::Pty { cols: 80, rows: 24 },
                labels: BTreeMap::from([("swarmhub.name".into(), "obs-pty".into())]),
                pty_ring_bytes: Some(MAX_PTY_READ_BYTES + 128 * 1024),
                spool_max_events: None,
                spool_max_bytes: None,
            })
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let info = hclient.get(&pty_spawn.session.session_id).await.unwrap();
            if info
                .pty_cursor
                .as_ref()
                .is_some_and(|c| c.end_offset > MAX_PTY_READ_BYTES as u64)
            {
                assert_eq!(info.pty_cursor.as_ref().unwrap().dropped_bytes, 0);
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for >MAX_PTY_READ_BYTES");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // 2. Pipe session with > MAX_REPLAY_LIMIT events retained without spool eviction (`gap_events == 0`),
        //    yet `next_seq < latest_seq`!
        let pipe_spawn = hclient
            .spawn(&SpawnRequest {
                launch_key: "lk-obs-pipe".into(),
                program: "/bin/sleep".into(),
                args: vec!["10".into()],
                cwd: None,
                env: BTreeMap::new(),
                clear_env: false,
                mode: SessionMode::Pipe,
                labels: BTreeMap::from([("swarmhub.name".into(), "obs-pipe".into())]),
                pty_ring_bytes: None,
                spool_max_events: Some(MAX_REPLAY_LIMIT + 100),
                spool_max_bytes: Some(crate::holder::protocol::MAX_SPOOL_BYTES),
            })
            .await
            .unwrap();
        let pipe_cap = pipe_spawn.session.capability.clone().unwrap();
        for i in 0..(MAX_REPLAY_LIMIT + 5) {
            hclient
                .push_event(&pipe_spawn.session.session_id, &pipe_cap, "s", json!(i))
                .await
                .unwrap();
        }
        hclient.detach().await.unwrap();

        backend.recover_startup().await.unwrap();
        let pty_term = backend
            .get(&pty_spawn.session.session_id, pty_spawn.session.created_ms)
            .await
            .unwrap();
        let pty_obs = backend.observe(&pty_term).await.unwrap();
        assert!(
            !pty_obs.is_complete(),
            "PTY output exceeding MAX_PTY_READ_BYTES must report complete=false"
        );

        let pipe_term = backend
            .get(&pipe_spawn.session.session_id, pipe_spawn.session.created_ms)
            .await
            .unwrap();
        let pipe_obs = backend.observe(&pipe_term).await.unwrap();
        assert!(
            !pipe_obs.is_complete(),
            "Pipe output exceeding MAX_REPLAY_LIMIT must report complete=false"
        );

        let _ = backend.end_session(&pty_term).await;
        let _ = backend.end_session(&pipe_term).await;
        let _ = shutdown.send(true);
    }

    #[tokio::test]
    async fn idempotent_spawn_retry_does_not_reinject_initial_task() {
        let (_hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["Idem"]);
        let backend = HolderBackend::new(sock.clone(), 1, "ws-idem", Some(history.clone()));

        let count_script = r#"
            count=0
            while IFS= read -r line; do
                if [ "$line" = "STOP_NOW" ]; then
                    break
                fi
                count=$((count + 1))
                printf 'LINE_%d=%s\n' "$count" "$line"
            done
            printf 'TOTAL_LINES=%d\n' "$count"
        "#;
        backend
            .register_template_command(
                "idem-tpl",
                vec!["/bin/sh".into(), "-c".into(), count_script.into()],
            )
            .await;

        let make_env = || LaunchEnv {
            auto_mode: false,
            review_every_tool: false,
            key: "lk-idem-once",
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

        // First spawn injects initial task once.
        let term1 = backend
            .launch_session(
                "idem-agent".into(),
                LaunchSource::Template("idem-tpl".into(), "first-only-prompt".into()),
                make_env(),
            )
            .await
            .unwrap();
        assert!(term1.first_message.as_ref().is_some_and(|m| m.sent));

        // Idempotent retry with the same launch_key must return the same session WITHOUT re-injecting the prompt.
        let term2 = backend
            .launch_session(
                "idem-agent".into(),
                LaunchSource::Template("idem-tpl".into(), "first-only-prompt".into()),
                make_env(),
            )
            .await
            .unwrap();
        assert_eq!(term2.address, term1.address);
        assert_eq!(term2.created_ms, term1.created_ms);
        assert!(
            term2.first_message.is_none(),
            "idempotent retry should not re-inject initial task"
        );

        // Send STOP_NOW directly via holder client and verify only 1 prompt line was received.
        let cap = backend.cached_capability(&term1.address).await.unwrap();
        let mut hclient = HolderClient::connect(&sock, "idem-check", Some(1))
            .await
            .unwrap();
        hclient
            .send_input(&term1.address, &cap, b"STOP_NOW\r")
            .await
            .unwrap();
        hclient.detach().await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let obs = loop {
            let obs = backend.observe(&term1).await.unwrap();
            if obs.text.contains("TOTAL_LINES=") {
                break obs;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for TOTAL_LINES: {:?}",
                obs.text
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert!(
            obs.text.contains("LINE_1=first-only-prompt"),
            "missing first prompt line: {}",
            obs.text
        );
        assert!(
            obs.text.contains("TOTAL_LINES=1"),
            "expected exactly 1 prompt line (no duplicate injection), got: {}",
            obs.text
        );
        assert!(
            !obs.text.contains("LINE_2="),
            "unexpected duplicate prompt injection: {}",
            obs.text
        );

        let _ = backend.end_session(&term1).await;
        let _ = shutdown.send(true);
    }

    #[tokio::test]
    async fn reviewed_role_refuses_hash_or_program_mismatch_and_supports_run_gemini() {
        use crate::bot_agent_settings::ReviewedRole;

        let dir = tempfile::tempdir().unwrap();
        let (_jdir, history) = crate::bots::testing::journal(&["RevCheck"]);
        let backend = HolderBackend::new(
            dir.path().join("unused-holder.sock"),
            1,
            "ws-revcheck",
            Some(history.clone()),
        );
        let env = LaunchEnv {
            auto_mode: false,
            review_every_tool: true,
            key: "lk-rev-check",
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

        let current_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.into_os_string().into_string().ok())
            .unwrap_or_else(|| "swarmhub-herdr".into());

        // 1. run-gemini receives --workspace-approvals and succeeds when program + sha256 match.
        let gemini_cmd = format!("{current_exe} run-gemini --workspace-approvals");
        let gemini_sha = ReviewedRole::command_digest(&gemini_cmd);
        let gemini_role = ReviewedRole {
            core: "core-1".into(),
            bot: "bot-gemini".into(),
            template: "swarmhub-gemini".into(),
            program: "gemini".into(),
            command_sha256: gemini_sha.clone(),
        };
        let prepared = backend
            .resolve_command(
                &LaunchSource::Reviewed {
                    role: gemini_role.clone(),
                    task: Some("check gemini".into()),
                },
                &gemini_cmd,
                &env,
            )
            .await
            .expect("matching run-gemini reviewed role should resolve");
        assert_eq!(prepared.program, current_exe);
        assert_eq!(
            prepared.args,
            vec!["run-gemini".to_owned(), "--workspace-approvals".to_owned()]
        );
        assert_eq!(
            prepared
                .extra_labels
                .get(crate::core::REVIEWED_LABEL)
                .map(String::as_str),
            Some(gemini_sha.as_str())
        );

        // 2. Wrong command_sha256 must fail closed (refused, never stamped).
        let bad_sha_role = ReviewedRole {
            command_sha256: "0".repeat(64),
            ..gemini_role.clone()
        };
        let bad_sha_res = backend
            .resolve_command(
                &LaunchSource::Reviewed {
                    role: bad_sha_role,
                    task: None,
                },
                &gemini_cmd,
                &env,
            )
            .await;
        assert!(
            matches!(bad_sha_res, Err(Failure::Rejected(ref code, _)) if code == "reviewed_command_mismatch"),
            "expected reviewed_command_mismatch for bad sha256, got {:?}",
            bad_sha_res.err()
        );

        // 3. Digest computed WITHOUT --workspace-approvals must also fail closed.
        let no_approvals_sha = ReviewedRole::command_digest(&format!("{current_exe} run-gemini"));
        let stale_role = ReviewedRole {
            command_sha256: no_approvals_sha,
            ..gemini_role.clone()
        };
        let stale_res = backend
            .resolve_command(
                &LaunchSource::Reviewed {
                    role: stale_role.clone(),
                    task: None,
                },
                &gemini_cmd,
                &env,
            )
            .await;
        assert!(
            matches!(stale_res, Err(Failure::Rejected(ref code, _)) if code == "reviewed_command_mismatch"),
            "expected reviewed_command_mismatch for digest missing --workspace-approvals, got {:?}",
            stale_res.err()
        );

        // The template itself lost the flag. Its digest matches, but the flag is not added behind the
        // reviewer's back and the role does not start without it.
        let unguarded_res = backend
            .resolve_command(
                &LaunchSource::Reviewed {
                    role: stale_role,
                    task: None,
                },
                &format!("{current_exe} run-gemini"),
                &env,
            )
            .await;
        assert!(
            matches!(unguarded_res, Err(Failure::Rejected(ref code, _)) if code == "reviewed_command_mismatch"),
            "expected reviewed_command_mismatch for a template without --workspace-approvals, got {:?}",
            unguarded_res.err()
        );

        // 4. Program mismatch (template resolves to run-gemini, role.program says claude) must fail closed.
        let bad_prog_role = ReviewedRole {
            program: "claude".into(),
            ..gemini_role
        };
        let bad_prog_res = backend
            .resolve_command(
                &LaunchSource::Reviewed {
                    role: bad_prog_role,
                    task: None,
                },
                &gemini_cmd,
                &env,
            )
            .await;
        assert!(
            matches!(bad_prog_res, Err(Failure::Rejected(ref code, _)) if code == "reviewed_command_mismatch"),
            "expected reviewed_command_mismatch for program mismatch, got {:?}",
            bad_prog_res.err()
        );
    }

    #[tokio::test]
    async fn observe_handles_over_1mib_spooled_pipe_events_without_dropping_socket() {
        let (_hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["LargeSpool"]);
        let backend = HolderBackend::new(sock.clone(), 2, "ws-large-spool", Some(history.clone()));

        let mut hclient = HolderClient::connect(&sock, "spool-setup", Some(1))
            .await
            .unwrap();
        let spawned = hclient
            .spawn(&SpawnRequest {
                launch_key: "lk-large-spool-1".into(),
                program: "/bin/sleep".into(),
                args: vec!["15".into()],
                cwd: None,
                env: BTreeMap::new(),
                clear_env: false,
                mode: SessionMode::Pipe,
                labels: BTreeMap::from([("swarmhub.name".into(), "large-spool".into())]),
                pty_ring_bytes: None,
                spool_max_events: Some(4096),
                spool_max_bytes: Some(crate::holder::protocol::MAX_SPOOL_BYTES),
            })
            .await
            .unwrap();
        let sid = spawned.session.session_id.clone();
        let cap = spawned.session.capability.clone().unwrap();

        // Push > 1.2 MiB of structured events (32 * 40 KiB = 1.28 MiB > MAX_FRAME_BYTES = 1 MiB).
        let big_payload = "E".repeat(40 * 1024);
        for i in 0..32u32 {
            hclient
                .push_event(&sid, &cap, "bulk", json!({ "idx": i, "data": big_payload }))
                .await
                .unwrap();
        }

        // Verify direct replay_events pages cleanly across batches on the SAME socket without dropping it.
        let batch1 = hclient
            .replay_events(&sid, 0, Some(MAX_REPLAY_LIMIT))
            .await
            .expect("first replay_events batch must fit under MAX_FRAME_BYTES");
        assert!(batch1.truncated, "expected byte-budget truncation on batch1");
        assert!(!batch1.events.is_empty());
        assert!(batch1.next_seq < batch1.latest_seq);

        let batch2 = hclient
            .replay_events(&sid, batch1.next_seq, Some(MAX_REPLAY_LIMIT))
            .await
            .expect("second replay_events batch must succeed on the same connection");
        assert!(!batch2.events.is_empty());
        assert_eq!(batch2.next_seq, batch2.latest_seq);
        assert!(!batch2.truncated);
        hclient.detach().await.unwrap();

        // Confirm HolderBackend::observe() succeeds cleanly (no socket drop / protocol error)
        // and reports incomplete because the replay batch was truncated by the frame budget.
        backend.recover_startup().await.unwrap();
        let term = backend
            .get(&sid, spawned.session.created_ms)
            .await
            .unwrap();
        let obs = backend
            .observe(&term)
            .await
            .expect("observe() must succeed on >1 MiB spooled pipe events");
        assert!(!obs.text.is_empty());
        assert!(!obs.is_complete());

        let _ = backend.end_session(&term).await;
        let _ = shutdown.send(true);
    }

    #[tokio::test]
    async fn permission_denied_is_surfaced_and_never_masked_as_fallback() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Direct unit check on map_client_error.
        let mapped = map_client_error(ClientError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe socket permissions",
        )));
        assert!(
            matches!(mapped, Failure::Rejected(ref code, _) if code == "holder_permission_denied"),
            "PermissionDenied must map to non-fallback Rejection, got {mapped:?}"
        );

        // 2. End-to-end launch_with_canary with strict=false against a symlinked/unsafe socket
        //    must fail closed with holder_permission_denied and NEVER fall back to Core.
        let dir = tempfile::Builder::new()
            .prefix("shld-perm-")
            .tempdir_in("/tmp")
            .unwrap();
        let unsafe_dir = dir.path().join("open");
        fs::create_dir(&unsafe_dir).unwrap();
        fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let unsafe_sock = unsafe_dir.join("h.sock");
        // Bind raw unix listener in 0755 dir so verify_socket_permissions returns PermissionDenied.
        let _raw_listener = std::os::unix::net::UnixListener::bind(&unsafe_sock).unwrap();

        let (_jdir, history) = crate::bots::testing::journal(&["PermBot"]);
        let backend = HolderBackend::new(unsafe_sock, 1, "ws-perm", Some(history.clone()));
        backend
            .register_template_command("perm-tpl", vec!["/bin/true".into()])
            .await;
        let core = Core(dir.path().join("unused-core.sock"));
        let res = backend
            .launch_with_canary(
                &core,
                BotSessionBackend {
                    session_backend: SessionBackendKind::Holder,
                    strict: false,
                },
                Some("perm-bot"),
                "perm-bot".into(),
                LaunchSource::Warm("perm-tpl".into()),
                "",
                LaunchEnv {
                    auto_mode: false,
                    review_every_tool: false,
                    key: "lk-perm-1",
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
            .await;
        assert!(
            matches!(res, Err(Failure::Rejected(ref code, _)) if code == "holder_permission_denied"),
            "expected holder_permission_denied refusal without fallback, got {:?}",
            res.err()
        );
        assert_eq!(
            backend.fallback_count(),
            0,
            "PermissionDenied must never increment fallback_to_core_count"
        );
    }

    #[tokio::test]
    async fn end_session_kills_sigterm_ignoring_child_and_grandchildren_and_preserves_other_bot() {
        fn pid_alive(pid: i32) -> bool {
            if pid <= 1 {
                return false;
            }
            let rc = unsafe { libc::kill(pid, 0) };
            rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
        fn pgrp_alive(pgid: i32) -> bool {
            if pgid <= 1 {
                return false;
            }
            let rc = unsafe { libc::kill(-pgid, 0) };
            rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }

        let (_hdir, sock, shutdown) = start_test_holder().await;
        let (_jdir, history) = crate::bots::testing::journal(&["BotA", "BotB"]);
        let pid_dir = tempfile::tempdir().unwrap();
        let backend = HolderBackend::new(sock.clone(), 1, "ws-pgrp", Some(history.clone()));

        // Healthy other bot session that must survive untouched.
        let other_term = backend
            .spawn_direct(
                "bot-b".into(),
                "lk-bot-b-healthy".into(),
                "/bin/sh".into(),
                vec!["-c".into(), "sleep 60".into()],
                None,
                BTreeMap::new(),
                SessionMode::Pipe,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        let other_pid = other_term.pid.unwrap() as i32;
        assert!(pid_alive(other_pid));

        // Case 1: Leader exits immediately on SIGTERM, leaving a SIGTERM-ignoring child AND grandchild in the same pgrp.
        let c1_child_file = pid_dir.path().join("c1-child.pid");
        let c1_grand_file = pid_dir.path().join("c1-grand.pid");
        let c1_script = format!(
            concat!(
                "sh -c \"trap '' TERM; ",
                "sh -c \\\"trap '' TERM; echo \\$\\$ > '{grand}'; sleep 60\\\" & ",
                "echo \\$\\$ > '{child}'; while true; do sleep 1; done\" & ",
                "trap 'exit 0' TERM; while true; do sleep 1; done"
            ),
            child = c1_child_file.display(),
            grand = c1_grand_file.display(),
        );
        let term1 = backend
            .spawn_direct(
                "bot-a-1".into(),
                "lk-bot-a-1".into(),
                "/bin/sh".into(),
                vec!["-c".into(), c1_script],
                None,
                BTreeMap::new(),
                SessionMode::Pipe,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let (c1_child, c1_grand): (i32, i32) = loop {
            if let (Ok(c), Ok(g)) = (
                fs::read_to_string(&c1_child_file),
                fs::read_to_string(&c1_grand_file),
            ) && let (Ok(cp), Ok(gp)) = (c.trim().parse::<i32>(), g.trim().parse::<i32>())
            {
                break (cp, gp);
            }
            assert!(tokio::time::Instant::now() < deadline, "case 1 child/grandchild did not start");
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        let pgid1 = term1.pid.unwrap() as i32;
        assert!(pid_alive(c1_child) && pid_alive(c1_grand));

        let ended1 = backend.end_session(&term1).await.unwrap();
        assert_eq!(ended1.state, "exited");
        assert!(!pid_alive(pgid1), "case 1 leader {pgid1} still alive");
        assert!(!pid_alive(c1_child), "case 1 SIGTERM-ignoring child {c1_child} still alive");
        assert!(!pid_alive(c1_grand), "case 1 SIGTERM-ignoring grandchild {c1_grand} still alive");
        assert!(!pgrp_alive(pgid1), "case 1 process group -{pgid1} still alive");

        // Case 2: Leader itself ignores SIGTERM AND spawns a SIGTERM-ignoring grandchild.
        let c2_grand_file = pid_dir.path().join("c2-grand.pid");
        let c2_script = format!(
            "trap '' TERM; sh -c \"trap '' TERM; echo \\$\\$ > '{}'; sleep 60\" & while true; do sleep 1; done",
            c2_grand_file.display(),
        );
        let term2 = backend
            .spawn_direct(
                "bot-a-2".into(),
                "lk-bot-a-2".into(),
                "/bin/sh".into(),
                vec!["-c".into(), c2_script],
                None,
                BTreeMap::new(),
                SessionMode::Pipe,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let c2_grand: i32 = loop {
            if let Ok(g) = fs::read_to_string(&c2_grand_file)
                && let Ok(gp) = g.trim().parse::<i32>()
            {
                break gp;
            }
            assert!(tokio::time::Instant::now() < deadline, "case 2 grandchild did not start");
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        let pgid2 = term2.pid.unwrap() as i32;
        assert!(pid_alive(pgid2) && pid_alive(c2_grand));

        let ended2 = backend.end_session(&term2).await.unwrap();
        assert_eq!(ended2.state, "exited");
        assert!(!pid_alive(pgid2), "case 2 SIGTERM-ignoring leader {pgid2} still alive");
        assert!(!pid_alive(c2_grand), "case 2 SIGTERM-ignoring grandchild {c2_grand} still alive");
        assert!(!pgrp_alive(pgid2), "case 2 process group -{pgid2} still alive");

        // Other bot's healthy session must still be alive and listed.
        assert!(pid_alive(other_pid), "other bot session was unexpectedly killed");
        let remaining = backend.list().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].address, other_term.address);

        let _ = backend.end_session(&other_term).await;
        let _ = shutdown.send(true);
    }

    #[test]
    fn build_holder_env_passes_helper_claude_code_tmpdir() {
        let base = LaunchEnv {
            auto_mode: false,
            review_every_tool: false,
            key: "0123456789abcdef0123456789abcdef",
            journal: "/tmp/journal",
            approval_socket: "/tmp/appr.sock",
            vault_session: None,
            model: None,
            effort: None,
            results: None,
            opencode_first_task: None,
            helper: Some(crate::core::HelperOf {
                parent: "p1",
                cwd: None,
                tmp_dir: Some("/tmp/helper-tmp/0123456789abcdef0123456789abcdef"),
            }),
            workspace: None,
        };
        let with_tmp = build_holder_env(&base, "swarmhub-claude");
        assert_eq!(
            with_tmp.get(crate::helpers::tmp::ENV).map(String::as_str),
            Some("/tmp/helper-tmp/0123456789abcdef0123456789abcdef")
        );

        let without_tmp = LaunchEnv {
            helper: Some(crate::core::HelperOf {
                parent: "p1",
                cwd: None,
                tmp_dir: None,
            }),
            ..base
        };
        assert!(
            !build_holder_env(&without_tmp, "swarmhub-claude")
                .contains_key(crate::helpers::tmp::ENV)
        );
    }
}
