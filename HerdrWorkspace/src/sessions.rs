//! Compatibility boundary. Address and creation time always travel together.
use crate::core::{self, Core, Failure, LaunchEnv, LaunchSource, Output, StagedFile, Terminal};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::{io::BufReader, net::UnixStream};

pub(crate) mod bound;
pub(crate) mod holder;
pub(crate) use holder::{
    BotSessionBackend, SessionBackendKind, effective_session_backend,
    get_bot_session_backend, holder_for, is_holder_session, list_bot_session_backends,
    set_bot_session_backend, valid_session_backend_name,
};

pub(crate) trait SessionBackend {
    type Attachment;
    async fn list(&self) -> Result<Vec<Terminal>, Failure>;
    async fn get(&self, id: &str, created: u64) -> Result<Terminal, Failure>;
    async fn launch_session(
        &self,
        name: String,
        source: LaunchSource,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure>;
    async fn attach(
        &self,
        id: &str,
        created: u64,
        cols: u16,
        rows: u16,
        observe: bool,
    ) -> std::io::Result<Self::Attachment>;
    async fn stage(
        &self,
        agent: &Terminal,
        name: &str,
        bytes: &[u8],
    ) -> Result<StagedFile, Failure>;
    async fn observe(&self, agent: &Terminal) -> Result<Output, Failure>;
    async fn end_session(&self, agent: &Terminal) -> Result<Terminal, Failure>;
}

impl SessionBackend for Core {
    type Attachment = (BufReader<UnixStream>, u32);
    async fn list(&self) -> Result<Vec<Terminal>, Failure> {
        self.agents().await
    }
    async fn get(&self, id: &str, created: u64) -> Result<Terminal, Failure> {
        self.agent(id, created).await
    }
    async fn launch_session(
        &self,
        name: String,
        source: LaunchSource,
        env: LaunchEnv<'_>,
    ) -> Result<Terminal, Failure> {
        self.launch(name, source, env).await
    }
    async fn attach(
        &self,
        id: &str,
        created: u64,
        cols: u16,
        rows: u16,
        observe: bool,
    ) -> std::io::Result<Self::Attachment> {
        crate::terminal::attach(&self.0, id, created, cols, rows, observe).await
    }
    async fn stage(
        &self,
        agent: &Terminal,
        name: &str,
        bytes: &[u8],
    ) -> Result<StagedFile, Failure> {
        self.stage_file(agent, name, bytes).await
    }
    async fn observe(&self, agent: &Terminal) -> Result<Output, Failure> {
        self.output(agent).await
    }
    async fn end_session(&self, agent: &Terminal) -> Result<Terminal, Failure> {
        self.end(agent).await
    }
}

// Stored bindings are available to compatibility readers before live routing.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Launch {
    pub backend: String,
    pub launch_key: Option<String>,
    pub address: String,
    pub created_ms: u64,
    pub provider_session: Option<String>,
}

#[allow(dead_code)]
impl Launch {
    pub fn session_id(&self) -> Option<String> {
        if self.backend == "core" {
            return core::local_address(&self.address).then(|| self.address.clone());
        }
        // Namespace by immutable launch key, never a PID or reusable address.
        let key = self.launch_key.as_deref()?;
        (core::valid_name(&self.backend)
            && !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
        .then(|| format!("{}:{key}", self.backend))
    }

    /// Exact replay and first provider binding are allowed. Never rebind.
    pub fn record(&self, db: &Connection, workspace: &str) -> rusqlite::Result<bool> {
        let id = self.session_id().ok_or(rusqlite::Error::InvalidQuery)?;
        Ok(db.execute(
            "INSERT INTO session_launches
             (workspace_id,session_id,created_ms,backend,launch_key,address,provider_session)
             VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(workspace_id,session_id,created_ms) DO UPDATE SET provider_session=?7
             WHERE backend=?4 AND launch_key=?5 AND address=?6
               AND (provider_session IS NULL OR provider_session=?7)
             ON CONFLICT(workspace_id,launch_key) DO NOTHING",
            params![
                workspace,
                id,
                self.created_ms,
                self.backend,
                self.launch_key,
                self.address,
                self.provider_session
            ],
        )? == 1)
    }

    pub fn resolve(
        db: &Connection,
        workspace: &str,
        id: &str,
        created: u64,
    ) -> rusqlite::Result<Option<Self>> {
        let stored = db
            .query_row(
                "SELECT backend,launch_key,address,provider_session FROM session_launches
             WHERE workspace_id=?1 AND session_id=?2 AND created_ms=?3",
                params![workspace, id, created],
                |r| {
                    Ok(Self {
                        backend: r.get(0)?,
                        launch_key: r.get(1)?,
                        address: r.get(2)?,
                        created_ms: created,
                        provider_session: r.get(3)?,
                    })
                },
            )
            .optional()?;
        // Historical Core references still require Core::agent(id, created).
        Ok(stored.or_else(|| {
            core::local_address(id).then(|| Self {
                backend: "core".into(),
                launch_key: None,
                address: id.into(),
                created_ms: created,
                provider_session: None,
            })
        }))
    }

    pub fn matches(&self, agent: &Terminal) -> bool {
        self.address == agent.address
            && self.created_ms == agent.created_ms
            && self
                .launch_key
                .as_deref()
                .is_none_or(|key| Some(key) == agent.launch_key())
    }

    /// Resolve a holder launch record by either namespaced `session_id` (`holder:<launch_key>`)
    /// or raw holder `address` (`ses_<hex>`) paired with `created_ms`.
    pub fn resolve_holder_or_address(
        db: &Connection,
        id: &str,
        created: u64,
    ) -> rusqlite::Result<Option<Self>> {
        db.query_row(
            "SELECT backend,launch_key,address,provider_session FROM session_launches
             WHERE backend='holder' AND (session_id=?1 OR address=?1) AND created_ms=?2
             LIMIT 1",
            params![id, created],
            |r| {
                Ok(Self {
                    backend: r.get(0)?,
                    launch_key: r.get(1)?,
                    address: r.get(2)?,
                    created_ms: created,
                    provider_session: r.get(3)?,
                })
            },
        )
        .optional()
    }
}
