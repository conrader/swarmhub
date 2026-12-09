//! Self-contained supervisor for the bundled Node Baileys WhatsApp linked-device worker.
//!
//! Communicates with `whatsapp-bridge/worker.mjs` over newline-delimited JSON (NDJSON) on
//! stdin/stdout, stores multi-file auth state privately under `<state_dir>/whatsapp/<id>/auth`
//! (`0700`/`0600`), maintains in-memory QR payloads with expiry, ingests messages into SQLite +
//! FTS5, forwards qualifying inbound messages into SwarmHub's trigger system with `quiet: true`
//! burst batching, and supports an in-process mock transport for deterministic unit tests.

use crate::{
    bots,
    history::{History, now},
    triggers,
};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

const WORKER_MJS: &str = include_str!("whatsapp-bridge/worker.mjs");
const WORKER_PACKAGE_JSON: &str = include_str!("whatsapp-bridge/package.json");

/// How long an emitted WhatsApp pairing QR remains valid before the UI treats it as expired.
pub(crate) const QR_TTL_MS: i64 = 60_000;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const AVAILABILITY_CACHE_TTL: Duration = Duration::from_secs(5);
const RECONNECT_BACKOFF_SECS: [u64; 5] = [2, 4, 8, 16, 30];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WorkerEvent {
    Qr {
        qr: String,
    },
    Status {
        status: String,
        #[serde(default)]
        jid: Option<String>,
        #[serde(default)]
        phone: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    Message {
        id: String,
        chat_jid: String,
        #[serde(default)]
        chat_name: Option<String>,
        #[serde(default)]
        is_group: bool,
        #[serde(default)]
        sender_jid: String,
        #[serde(default)]
        sender_name: String,
        #[serde(default)]
        from_me: bool,
        #[serde(default)]
        body: String,
        #[serde(default)]
        media_type: Option<String>,
        timestamp_ms: i64,
        #[serde(default)]
        raw_json: Option<String>,
    },
    SendResult {
        req_id: String,
        ok: bool,
        #[serde(default)]
        msg_id: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub(crate) enum WorkerCommand {
    Send {
        req_id: String,
        chat_jid: String,
        body: String,
    },
    Logout,
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct QrState {
    pub qr: String,
    pub received_ms: i64,
    pub expires_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveAccountState {
    pub status: String,
    pub jid: Option<String>,
    pub phone: Option<String>,
    pub last_error: Option<String>,
    pub qr: Option<QrState>,
    pub reconnect_attempts: u32,
}

impl Default for LiveAccountState {
    fn default() -> Self {
        Self {
            status: "disconnected".into(),
            jid: None,
            phone: None,
            last_error: None,
            qr: None,
            reconnect_attempts: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct BridgeAvailability {
    pub ready: bool,
    pub bridge_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// One live worker connection (either a Node subprocess or an in-process mock in unit tests).
pub(crate) struct WorkerSession {
    pub commands: mpsc::UnboundedSender<WorkerCommand>,
    pub events: mpsc::UnboundedReceiver<WorkerEvent>,
    pub exit: oneshot::Receiver<WorkerExit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkerExit {
    pub retryable: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpawnError {
    pub message: String,
    pub retryable: bool,
}

pub(crate) trait TransportFactory: Send + Sync {
    fn availability(&self, state_dir: &Path) -> BridgeAvailability;
    fn spawn(
        &self,
        state_dir: &Path,
        account_id: &str,
        auth_dir: &Path,
    ) -> Result<WorkerSession, SpawnError>;
}

struct AccountRuntime {
    state: LiveAccountState,
    commands: Option<mpsc::UnboundedSender<WorkerCommand>>,
    stop_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl Default for AccountRuntime {
    fn default() -> Self {
        Self {
            state: LiveAccountState::default(),
            commands: None,
            stop_tx: None,
            task: None,
        }
    }
}

static MANAGERS: OnceLock<Mutex<HashMap<PathBuf, Arc<BridgeManager>>>> = OnceLock::new();

/// Returns the singleton `BridgeManager` for a given workspace history file, creating it lazily.
pub(crate) fn manager_for(history: &History) -> Arc<BridgeManager> {
    let key = history.file().to_path_buf();
    let registry = MANAGERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| BridgeManager::new(history.clone()))
        .clone()
}

pub(crate) struct BridgeManager {
    history: History,
    state_dir: PathBuf,
    accounts: Mutex<HashMap<String, AccountRuntime>>,
    pending_sends: Mutex<HashMap<String, oneshot::Sender<Result<String, String>>>>,
    cached_availability: Mutex<Option<(Instant, BridgeAvailability)>>,
    factory: Arc<dyn TransportFactory>,
}

impl BridgeManager {
    pub(crate) fn new(history: History) -> Arc<Self> {
        let state_dir = history
            .file()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Arc::new(Self {
            history,
            state_dir,
            accounts: Mutex::new(HashMap::new()),
            pending_sends: Mutex::new(HashMap::new()),
            cached_availability: Mutex::new(None),
            factory: Arc::new(SubprocessTransportFactory),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_factory(history: History, factory: Arc<dyn TransportFactory>) -> Arc<Self> {
        let state_dir = history
            .file()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Arc::new(Self {
            history,
            state_dir,
            accounts: Mutex::new(HashMap::new()),
            pending_sends: Mutex::new(HashMap::new()),
            cached_availability: Mutex::new(None),
            factory,
        })
    }

    pub(crate) fn availability(&self) -> BridgeAvailability {
        self.factory.availability(&self.state_dir)
    }

    /// Returns bridge availability without blocking async worker threads, using a short TTL cache
    /// so frequent UI polling during pairing does not repeatedly spawn `node --version`.
    pub(crate) async fn availability_async(self: &Arc<Self>) -> BridgeAvailability {
        {
            let guard = self
                .cached_availability
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((fetched_at, cached)) = guard.as_ref()
                && fetched_at.elapsed() < AVAILABILITY_CACHE_TTL
            {
                return cached.clone();
            }
        }
        let manager = Arc::clone(self);
        let avail = tokio::task::spawn_blocking(move || manager.availability())
            .await
            .unwrap_or_else(|_| self.availability());
        let mut guard = self
            .cached_availability
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some((Instant::now(), avail.clone()));
        avail
    }

    pub(crate) fn auth_dir(&self, account_id: &str) -> PathBuf {
        self.state_dir
            .join("whatsapp")
            .join(sanitize_account_id(account_id))
            .join("auth")
    }

    pub(crate) fn live_state(&self, account_id: &str) -> Option<LiveAccountState> {
        let guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(account_id).map(|rt| rt.state.clone())
    }

    pub(crate) fn current_qr(&self, account_id: &str, now_ms: i64) -> Option<QrState> {
        let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
        let rt = guard.get_mut(account_id)?;
        if let Some(qr) = &rt.state.qr {
            if qr.expires_ms > now_ms {
                return Some(qr.clone());
            }
            rt.state.qr = None;
        }
        None
    }

    /// Starts enabled accounts that already have persisted session credentials on disk.
    pub(crate) fn start_enabled_accounts(self: &Arc<Self>) {
        let Ok(db) = self.history.db() else { return };
        let Ok(mut stmt) = db.prepare(
            "SELECT id, status FROM whatsapp_accounts WHERE enabled = 1 ORDER BY created_ms ASC",
        ) else {
            return;
        };
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .ok()
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();
        drop(stmt);
        drop(db);

        for (id, status) in rows {
            let has_creds = self.auth_dir(&id).join("creds.json").exists();
            if has_creds || matches!(status.as_str(), "connected" | "reconnecting") {
                let _ = self.connect(&id);
            }
        }
    }

    pub(crate) fn connect(self: &Arc<Self>, account_id: &str) -> Result<(), String> {
        // Stop any previous supervisor task for this account first.
        self.stop_supervisor(account_id, false);

        let auth_dir = self.auth_dir(account_id);
        ensure_private_dir(&auth_dir)
            .map_err(|e| format!("Could not prepare private WhatsApp auth directory: {e}"))?;

        let (stop_tx, stop_rx) = oneshot::channel();
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(account_id.to_owned()).or_default();
            rt.state.status = "pairing".into();
            rt.state.last_error = None;
            rt.state.qr = None;
            rt.state.reconnect_attempts = 0;
            rt.stop_tx = Some(stop_tx);
        }
        self.persist_status(account_id, "pairing", None, None, None, now());

        let manager = Arc::clone(self);
        let id = account_id.to_owned();
        let handle = tokio::spawn(async move {
            manager.supervise_account(id, auth_dir, stop_rx).await;
        });

        let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = guard.get_mut(account_id) {
            rt.task = Some(handle);
        }
        Ok(())
    }

    pub(crate) fn disconnect(&self, account_id: &str) {
        self.stop_supervisor(account_id, false);
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(account_id.to_owned()).or_default();
            rt.state.status = "disconnected".into();
            rt.state.qr = None;
            rt.state.last_error = None;
            rt.commands = None;
        }
        self.persist_status(account_id, "disconnected", None, None, None, now());
    }

    pub(crate) fn logout(&self, account_id: &str) {
        self.stop_supervisor(account_id, true);
        let auth_dir = self.auth_dir(account_id);
        let _ = fs::remove_dir_all(&auth_dir);
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(account_id.to_owned()).or_default();
            rt.state.status = "logged_out".into();
            rt.state.jid = None;
            rt.state.phone = None;
            rt.state.qr = None;
            rt.state.last_error = None;
            rt.commands = None;
        }
        if let Ok(db) = self.history.db() {
            let ts = now();
            let _ = db.execute(
                "UPDATE whatsapp_accounts
                 SET status = 'logged_out', jid = NULL, phone_number = NULL, last_error = NULL, updated_ms = ?2
                 WHERE id = ?1",
                params![account_id, ts],
            );
            self.history.notify_changed();
        }
    }

    fn stop_supervisor(&self, account_id: &str, logout: bool) {
        let (cmd_tx, stop_tx, task) = {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.get_mut(account_id) else {
                return;
            };
            (rt.commands.take(), rt.stop_tx.take(), rt.task.take())
        };
        if let Some(tx) = cmd_tx {
            let _ = tx.send(if logout {
                WorkerCommand::Logout
            } else {
                WorkerCommand::Stop
            });
        }
        if let Some(tx) = stop_tx {
            let _ = tx.send(());
        }
        if let Some(handle) = task {
            handle.abort();
        }
    }

    pub(crate) async fn send_message(
        &self,
        account_id: &str,
        chat_jid: &str,
        body: &str,
    ) -> Result<String, String> {
        let cmd_tx = {
            let guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.get(account_id) else {
                return Err("WhatsApp account is not connected.".into());
            };
            if rt.state.status != "connected" {
                return Err(format!(
                    "WhatsApp account is {} (must be connected to send).",
                    rt.state.status
                ));
            }
            rt.commands
                .clone()
                .ok_or_else(|| "WhatsApp bridge worker is not running.".to_owned())?
        };

        let req_id = random_hex_id();
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending_sends.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(req_id.clone(), tx);
        }

        if cmd_tx
            .send(WorkerCommand::Send {
                req_id: req_id.clone(),
                chat_jid: chat_jid.to_owned(),
                body: body.to_owned(),
            })
            .is_err()
        {
            let mut pending = self.pending_sends.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(&req_id);
            return Err("WhatsApp bridge worker closed before accepting send command.".into());
        }

        match tokio::time::timeout(SEND_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("WhatsApp bridge disconnected before confirming delivery.".into()),
            Err(_) => {
                let mut pending = self.pending_sends.lock().unwrap_or_else(|e| e.into_inner());
                pending.remove(&req_id);
                Err("Timed out waiting for WhatsApp delivery receipt.".into())
            }
        }
    }

    async fn supervise_account(
        self: Arc<Self>,
        account_id: String,
        auth_dir: PathBuf,
        mut stop_rx: oneshot::Receiver<()>,
    ) {
        let mut attempt: usize = 0;
        loop {
            let session = match self.factory.spawn(&self.state_dir, &account_id, &auth_dir) {
                Ok(session) => session,
                Err(err) => {
                    self.record_error(&account_id, "disconnected", &err.message, now());
                    if !err.retryable {
                        return;
                    }
                    let delay = backoff_duration(attempt);
                    attempt = attempt.saturating_add(1);
                    self.record_reconnect_attempt(&account_id, attempt as u32, &err.message, now());
                    tokio::select! {
                        _ = &mut stop_rx => return,
                        _ = tokio::time::sleep(delay) => continue,
                    }
                }
            };

            let WorkerSession {
                commands,
                mut events,
                mut exit,
            } = session;

            {
                let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                let rt = guard.entry(account_id.clone()).or_default();
                rt.commands = Some(commands.clone());
            }

            let mut logged_out = false;
            let mut exit_info: Option<WorkerExit> = None;

            loop {
                tokio::select! {
                    _ = &mut stop_rx => {
                        let _ = commands.send(WorkerCommand::Stop);
                        return;
                    }
                    maybe_event = events.recv() => {
                        match maybe_event {
                            Some(event) => {
                                if matches!(&event, WorkerEvent::Status { status, .. } if status == "connected") {
                                    attempt = 0;
                                }
                                if matches!(&event, WorkerEvent::Status { status, .. } if status == "logged_out") {
                                    logged_out = true;
                                }
                                self.handle_event(&account_id, event, now());
                            }
                            None => break,
                        }
                    }
                    exited = &mut exit => {
                        if let Ok(info) = exited {
                            exit_info = Some(info);
                        }
                        // Drain any remaining buffered events emitted right before exit.
                        while let Ok(event) = events.try_recv() {
                            if matches!(&event, WorkerEvent::Status { status, .. } if status == "logged_out") {
                                logged_out = true;
                            }
                            self.handle_event(&account_id, event, now());
                        }
                        break;
                    }
                }
            }

            {
                let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rt) = guard.get_mut(&account_id) {
                    rt.commands = None;
                }
            }

            if logged_out {
                return;
            }
            if let Some(info) = &exit_info
                && !info.retryable
            {
                if let Some(reason) = &info.reason {
                    self.record_error(&account_id, "disconnected", reason, now());
                }
                return;
            }

            let delay = backoff_duration(attempt);
            attempt = attempt.saturating_add(1);
            let reason = exit_info
                .and_then(|e| e.reason)
                .unwrap_or_else(|| "WhatsApp bridge connection interrupted; reconnecting.".into());
            self.record_reconnect_attempt(&account_id, attempt as u32, &reason, now());

            tokio::select! {
                _ = &mut stop_rx => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    fn record_error(&self, account_id: &str, status: &str, error: &str, at_ms: i64) {
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(account_id.to_owned()).or_default();
            rt.state.status = status.into();
            rt.state.last_error = Some(error.to_owned());
            rt.state.qr = None;
        }
        self.persist_status(account_id, status, None, None, Some(error), at_ms);
    }

    fn record_reconnect_attempt(&self, account_id: &str, attempts: u32, reason: &str, at_ms: i64) {
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(account_id.to_owned()).or_default();
            rt.state.status = "reconnecting".into();
            rt.state.last_error = Some(reason.to_owned());
            rt.state.qr = None;
            rt.state.reconnect_attempts = attempts;
        }
        self.persist_status(account_id, "reconnecting", None, None, Some(reason), at_ms);
    }

    /// Processes a single decoded worker event deterministically (used both by the live supervisor
    /// loop and directly in unit tests).
    pub(crate) fn handle_event(&self, account_id: &str, event: WorkerEvent, at_ms: i64) {
        match event {
            WorkerEvent::Qr { qr } => {
                {
                    let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                    let rt = guard.entry(account_id.to_owned()).or_default();
                    rt.state.status = "pairing".into();
                    rt.state.last_error = None;
                    rt.state.qr = Some(QrState {
                        qr,
                        received_ms: at_ms,
                        expires_ms: at_ms + QR_TTL_MS,
                    });
                }
                self.persist_status(account_id, "pairing", None, None, None, at_ms);
            }
            WorkerEvent::Status {
                status,
                jid,
                phone,
                error,
            } => {
                let normalized = normalize_status(&status);
                {
                    let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                    let rt = guard.entry(account_id.to_owned()).or_default();
                    rt.state.status = normalized.to_owned();
                    if let Some(j) = &jid {
                        rt.state.jid = Some(j.clone());
                    }
                    if let Some(p) = &phone {
                        rt.state.phone = Some(p.clone());
                    }
                    rt.state.last_error = error.clone();
                    if normalized != "pairing" {
                        rt.state.qr = None;
                    }
                    if normalized == "connected" {
                        rt.state.reconnect_attempts = 0;
                    }
                    if normalized == "logged_out" {
                        rt.state.jid = None;
                        rt.state.phone = None;
                    }
                }
                if normalized == "logged_out" {
                    let _ = fs::remove_dir_all(self.auth_dir(account_id));
                }
                self.persist_status(
                    account_id,
                    normalized,
                    jid.as_deref(),
                    phone.as_deref(),
                    error.as_deref(),
                    at_ms,
                );
            }
            WorkerEvent::Message {
                id,
                chat_jid,
                chat_name,
                is_group,
                sender_jid,
                sender_name,
                from_me,
                body,
                media_type,
                timestamp_ms,
                raw_json,
            } => {
                let msg = IngestMessage {
                    id,
                    chat_jid,
                    chat_name,
                    is_group,
                    sender_jid,
                    sender_name,
                    from_me,
                    body,
                    media_type,
                    timestamp_ms: if timestamp_ms > 0 { timestamp_ms } else { at_ms },
                    raw_json,
                };
                if let Ok(inserted) = self.ingest_message(account_id, &msg, at_ms)
                    && inserted
                {
                    self.history.notify_changed();
                }
            }
            WorkerEvent::SendResult {
                req_id,
                ok,
                msg_id,
                error,
            } => {
                let waiter = {
                    let mut pending = self.pending_sends.lock().unwrap_or_else(|e| e.into_inner());
                    pending.remove(&req_id)
                };
                if let Some(tx) = waiter {
                    let result = if ok {
                        Ok(msg_id.unwrap_or_else(|| req_id.clone()))
                    } else {
                        Err(error.unwrap_or_else(|| "WhatsApp send failed.".into()))
                    };
                    let _ = tx.send(result);
                }
            }
        }
    }

    fn persist_status(
        &self,
        account_id: &str,
        status: &str,
        jid: Option<&str>,
        phone: Option<&str>,
        error: Option<&str>,
        at_ms: i64,
    ) {
        let Ok(db) = self.history.db() else { return };
        let connected_ms = (status == "connected").then_some(at_ms);
        let _ = db.execute(
            "UPDATE whatsapp_accounts
             SET status = ?2,
                 jid = CASE WHEN ?2 = 'logged_out' THEN NULL ELSE COALESCE(?3, jid) END,
                 phone_number = CASE WHEN ?2 = 'logged_out' THEN NULL ELSE COALESCE(?4, phone_number) END,
                 last_connected_ms = COALESCE(?5, last_connected_ms),
                 last_error = ?6,
                 updated_ms = ?7
             WHERE id = ?1",
            params![account_id, status, jid, phone, connected_ms, error, at_ms],
        );
        self.history.notify_changed();
    }

    /// Persists an incoming/outgoing WhatsApp message into SQLite (+ FTS5 via trigger) and, for
    /// qualifying inbound messages, forwards them to any matching WhatsApp triggers with
    /// `quiet: true` burst batching.
    pub(crate) fn ingest_message(
        &self,
        account_id: &str,
        msg: &IngestMessage,
        at_ms: i64,
    ) -> Result<bool, String> {
        let is_group = msg.is_group || msg.chat_jid.ends_with("@g.us");
        let inserted = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history database.".to_owned())?;
            let flags: Option<(i64, i64)> = db
                .query_row(
                    "SELECT enabled, ingest_groups FROM whatsapp_accounts WHERE id = ?1",
                    [account_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| format!("Could not query WhatsApp account: {e}"))?;
            let Some((enabled, ingest_groups)) = flags else {
                return Ok(false);
            };
            if enabled == 0 || (is_group && ingest_groups == 0) {
                return Ok(false);
            }
            upsert_message_row(&db, account_id, msg, is_group)
                .map_err(|e| format!("Could not store WhatsApp message: {e}"))?
        };

        if inserted && !msg.from_me {
            let mut woke = false;
            let _ = bots::write(&self.history, |ctx| {
                woke = forward_to_triggers(ctx, account_id, msg, is_group, at_ms)?;
                Ok(())
            });
            if woke {
                bots::desk::kick();
            }
        }
        Ok(inserted)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct IngestMessage {
    pub id: String,
    pub chat_jid: String,
    pub chat_name: Option<String>,
    pub is_group: bool,
    pub sender_jid: String,
    pub sender_name: String,
    pub from_me: bool,
    pub body: String,
    pub media_type: Option<String>,
    pub timestamp_ms: i64,
    pub raw_json: Option<String>,
}

pub(crate) fn upsert_message_row(
    db: &Connection,
    account_id: &str,
    msg: &IngestMessage,
    is_group: bool,
) -> rusqlite::Result<bool> {
    let chat_name = msg
        .chat_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&msg.chat_jid);
    let unread_inc: i64 = if msg.from_me { 0 } else { 1 };
    db.execute(
        "INSERT INTO whatsapp_chats (account_id, jid, name, is_group, muted, last_message_ms, unread_count)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
         ON CONFLICT(account_id, jid) DO UPDATE SET
           name = CASE WHEN excluded.name != '' AND excluded.name != excluded.jid THEN excluded.name ELSE whatsapp_chats.name END,
           is_group = MAX(whatsapp_chats.is_group, excluded.is_group),
           last_message_ms = MAX(COALESCE(whatsapp_chats.last_message_ms, 0), excluded.last_message_ms),
           unread_count = whatsapp_chats.unread_count + excluded.unread_count",
        params![
            account_id,
            msg.chat_jid,
            chat_name,
            if is_group { 1 } else { 0 },
            msg.timestamp_ms,
            unread_inc,
        ],
    )?;

    let changed = db.execute(
        "INSERT OR IGNORE INTO whatsapp_messages
            (id, account_id, chat_jid, sender_jid, sender_name, from_me, body, media_type, timestamp_ms, raw_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            msg.id,
            account_id,
            msg.chat_jid,
            msg.sender_jid,
            msg.sender_name,
            if msg.from_me { 1 } else { 0 },
            msg.body,
            msg.media_type,
            msg.timestamp_ms,
            msg.raw_json,
        ],
    )?;
    Ok(changed > 0)
}

/// Forwards a newly ingested inbound WhatsApp message to any enabled webhook trigger configured
/// for `whatsapp` (via `accept_sources: ["whatsapp"]` or filter `source == "whatsapp"`) whose
/// owning bot holds a matching read/read_draft grant (and `allow_groups` for group chats).
fn forward_to_triggers(
    ctx: &bots::Ctx<'_>,
    account_id: &str,
    msg: &IngestMessage,
    is_group: bool,
    _at_ms: i64,
) -> rusqlite::Result<bool> {
    let all_triggers = triggers::list(ctx.db)?;
    if all_triggers.is_empty() {
        return Ok(false);
    }

    let chat_name = msg
        .chat_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&msg.chat_jid);
    let payload = json!({
        "source": "whatsapp",
        "quiet": true,
        "account_id": account_id,
        "message_id": msg.id,
        "chat_jid": msg.chat_jid,
        "chat_name": chat_name,
        "is_group": is_group,
        "sender_jid": msg.sender_jid,
        "sender_name": msg.sender_name,
        "media_type": msg.media_type,
        "body": msg.body,
        "timestamp_ms": msg.timestamp_ms,
    });
    let preview: String = msg.body.chars().take(180).collect();
    let summary = if is_group {
        format!(
            "WhatsApp group \"{chat_name}\" — {}: {}",
            msg.sender_name,
            if preview.is_empty() {
                msg.media_type.as_deref().unwrap_or("[media]")
            } else {
                &preview
            }
        )
    } else {
        format!(
            "WhatsApp from {}: {}",
            msg.sender_name,
            if preview.is_empty() {
                msg.media_type.as_deref().unwrap_or("[media]")
            } else {
                &preview
            }
        )
    };
    let dedupe_key = format!("whatsapp:{account_id}:{}", msg.id);

    let mut woke = false;
    for trigger in all_triggers {
        if !trigger.enabled || trigger.circuit_open || trigger.source_kind != "webhook" {
            continue;
        }
        let cfg = parse_webhook_config(&trigger.config);
        let explicitly_whatsapp = cfg
            .accept_sources
            .iter()
            .any(|s| s.trim().eq_ignore_ascii_case("whatsapp"))
            || cfg.filters.iter().any(|f| {
                f.field == "source" && f.equals.trim().eq_ignore_ascii_case("whatsapp")
            });
        if !explicitly_whatsapp || !triggers::webhooks::filters_match(&cfg.filters, &payload) {
            continue;
        }
        if !bot_may_read_trigger(ctx.db, account_id, &trigger.owner_bot, &trigger.owner_name, is_group)? {
            continue;
        }
        if let Some((_, true)) = triggers::fire_event(
            ctx,
            trigger.id,
            &dedupe_key,
            "normal",
            &summary,
            &payload,
        )? {
            woke = true;
        }
    }
    Ok(woke)
}

fn parse_webhook_config(raw: &Value) -> triggers::webhooks::WebhookConfig {
    let mut cleaned = raw.clone();
    if let Some(map) = cleaned.as_object_mut() {
        map.remove("only_if");
        map.remove("auth_entry");
    }
    serde_json::from_value(cleaned).unwrap_or_default()
}

fn bot_may_read_trigger(
    db: &Connection,
    account_id: &str,
    owner_bot_id: &str,
    owner_bot_name: &str,
    is_group: bool,
) -> rusqlite::Result<bool> {
    let grant: Option<(String, i64)> = db
        .query_row(
            "SELECT access, allow_groups FROM whatsapp_bot_grants
             WHERE account_id = ?1 AND (lower(bot_name) = lower(?2) OR lower(bot_name) = lower(?3))
             LIMIT 1",
            params![account_id, owner_bot_name, owner_bot_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((access, allow_groups)) = grant else {
        return Ok(false);
    };
    if !matches!(access.as_str(), "read" | "read_draft") {
        return Ok(false);
    }
    if is_group && allow_groups == 0 {
        return Ok(false);
    }
    Ok(true)
}

struct SubprocessTransportFactory;

impl TransportFactory for SubprocessTransportFactory {
    fn availability(&self, state_dir: &Path) -> BridgeAvailability {
        let bridge_dir = resolve_bridge_dir(state_dir);
        let _ = materialize_bridge_files(&bridge_dir);
        let dir_display = bridge_dir.display().to_string();

        if !node_available() {
            return BridgeAvailability {
                ready: false,
                bridge_dir: dir_display,
                hint: Some(
                    "Node.js (v18+) is required for the WhatsApp bridge. Install Node.js and try connecting again."
                        .into(),
                ),
            };
        }
        let baileys_dir = bridge_dir
            .join("node_modules")
            .join("@whiskeysockets")
            .join("baileys");
        if !baileys_dir.exists() {
            return BridgeAvailability {
                ready: false,
                bridge_dir: dir_display.clone(),
                hint: Some(format!(
                    "WhatsApp bridge dependencies not installed. Run: cd '{dir_display}' && npm install --omit=dev"
                )),
            };
        }
        BridgeAvailability {
            ready: true,
            bridge_dir: dir_display,
            hint: None,
        }
    }

    fn spawn(
        &self,
        state_dir: &Path,
        account_id: &str,
        auth_dir: &Path,
    ) -> Result<WorkerSession, SpawnError> {
        let avail = self.availability(state_dir);
        if !avail.ready {
            return Err(SpawnError {
                message: avail
                    .hint
                    .unwrap_or_else(|| "WhatsApp bridge dependencies are missing.".into()),
                retryable: false,
            });
        }
        let bridge_dir = PathBuf::from(&avail.bridge_dir);
        let worker_path = bridge_dir.join("worker.mjs");
        ensure_private_dir(auth_dir).map_err(|e| SpawnError {
            message: format!("Could not prepare private WhatsApp auth dir: {e}"),
            retryable: false,
        })?;

        let mut child = Command::new("node")
            .arg(&worker_path)
            .arg("--auth-dir")
            .arg(auth_dir)
            .arg("--account-id")
            .arg(account_id)
            .current_dir(&bridge_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| SpawnError {
                message: format!("Could not spawn Node WhatsApp bridge worker: {e}"),
                retryable: true,
            })?;

        let mut stdin = child.stdin.take().ok_or_else(|| SpawnError {
            message: "WhatsApp worker stdin unavailable.".into(),
            retryable: true,
        })?;
        let stdout = child.stdout.take().ok_or_else(|| SpawnError {
            message: "WhatsApp worker stdout unavailable.".into(),
            retryable: true,
        })?;
        let stderr = child.stderr.take();

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCommand>();
        let (evt_tx, evt_rx) = mpsc::unbounded_channel::<WorkerEvent>();
        let (exit_tx, exit_rx) = oneshot::channel::<WorkerExit>();

        // stdin writer task
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let Ok(mut line) = serde_json::to_string(&cmd) else {
                    continue;
                };
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        // stderr collector task (keeps last diagnostic line without polluting stdout)
        let last_stderr: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        if let Some(stderr) = stderr {
            let slot = Arc::clone(&last_stderr);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        if let Ok(mut guard) = slot.lock() {
                            *guard = Some(trimmed.chars().take(240).collect());
                        }
                    }
                }
            });
        }

        // stdout NDJSON reader + child wait task
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(event) = serde_json::from_str::<WorkerEvent>(trimmed) {
                    if evt_tx.send(event).is_err() {
                        break;
                    }
                }
            }
            let status = child.wait().await.ok();
            let code = status.and_then(|s| s.code());
            let stderr_hint = last_stderr.lock().ok().and_then(|g| g.clone());
            let (retryable, reason) = match code {
                Some(0) => (false, None),
                Some(2) => (
                    false,
                    stderr_hint.or_else(|| Some("WhatsApp bridge configuration error.".into())),
                ),
                other => (
                    true,
                    stderr_hint.or_else(|| {
                        Some(format!(
                            "WhatsApp bridge worker exited (code {:?}); retrying.",
                            other
                        ))
                    }),
                ),
            };
            let _ = exit_tx.send(WorkerExit { retryable, reason });
        });

        Ok(WorkerSession {
            commands: cmd_tx,
            events: evt_rx,
            exit: exit_rx,
        })
    }
}

fn resolve_bridge_dir(state_dir: &Path) -> PathBuf {
    if let Ok(custom) = std::env::var("SWARMHUB_WHATSAPP_BRIDGE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    state_dir.join("whatsapp").join("bridge")
}

fn materialize_bridge_files(bridge_dir: &Path) -> std::io::Result<()> {
    ensure_private_dir(bridge_dir)?;
    write_if_changed(&bridge_dir.join("worker.mjs"), WORKER_MJS)?;
    write_if_changed(&bridge_dir.join("package.json"), WORKER_PACKAGE_JSON)?;
    Ok(())
}

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
    if let Ok(existing) = fs::read_to_string(path)
        && existing == content
    {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

pub(crate) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn node_available() -> bool {
    std::process::Command::new("node")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn backoff_duration(attempt: usize) -> Duration {
    let idx = attempt.min(RECONNECT_BACKOFF_SECS.len() - 1);
    Duration::from_secs(RECONNECT_BACKOFF_SECS[idx])
}

fn normalize_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pairing" => "pairing",
        "connected" => "connected",
        "reconnecting" => "reconnecting",
        "logged_out" => "logged_out",
        _ => "disconnected",
    }
}

fn sanitize_account_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect()
}

pub(crate) fn random_hex_id() -> String {
    let mut bytes = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
pub(crate) mod mock {
    use super::*;

    /// Deterministic in-process mock transport for unit tests (zero Node subprocess or network).
    pub(crate) struct MockTransportFactory {
        inner: Arc<Mutex<MockInner>>,
    }

    #[derive(Default)]
    struct MockInner {
        sessions: HashMap<String, MockSessionHandle>,
    }

    pub(crate) struct MockSessionHandle {
        pub event_tx: mpsc::UnboundedSender<WorkerEvent>,
        pub cmd_rx: mpsc::UnboundedReceiver<WorkerCommand>,
        pub exit_tx: Option<oneshot::Sender<WorkerExit>>,
    }

    impl MockTransportFactory {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::new(Mutex::new(MockInner::default())),
            })
        }

        pub(crate) fn emit(&self, account_id: &str, event: WorkerEvent) {
            let guard = self.inner.lock().unwrap();
            if let Some(handle) = guard.sessions.get(account_id) {
                let _ = handle.event_tx.send(event);
            }
        }

        pub(crate) async fn next_command(&self, account_id: &str) -> Option<WorkerCommand> {
            // Take the receiver briefly so we never hold the mutex across await.
            let mut rx = {
                let mut guard = self.inner.lock().unwrap();
                let handle = guard.sessions.get_mut(account_id)?;
                let (_tx, dummy_rx) = mpsc::unbounded_channel();
                std::mem::replace(&mut handle.cmd_rx, dummy_rx)
            };
            let cmd = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .ok()
                .flatten();
            let mut guard = self.inner.lock().unwrap();
            if let Some(handle) = guard.sessions.get_mut(account_id) {
                handle.cmd_rx = rx;
            }
            cmd
        }

        pub(crate) fn wait_for_session(&self, account_id: &str) -> bool {
            self.inner
                .lock()
                .unwrap()
                .sessions
                .contains_key(account_id)
        }
    }

    impl TransportFactory for MockTransportFactory {
        fn availability(&self, state_dir: &Path) -> BridgeAvailability {
            BridgeAvailability {
                ready: true,
                bridge_dir: state_dir.join("whatsapp").join("bridge").display().to_string(),
                hint: None,
            }
        }

        fn spawn(
            &self,
            _state_dir: &Path,
            account_id: &str,
            _auth_dir: &Path,
        ) -> Result<WorkerSession, SpawnError> {
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (event_tx, event_rx) = mpsc::unbounded_channel();
            let (exit_tx, exit_rx) = oneshot::channel();
            let mut guard = self.inner.lock().unwrap();
            guard.sessions.insert(
                account_id.to_owned(),
                MockSessionHandle {
                    event_tx,
                    cmd_rx,
                    exit_tx: Some(exit_tx),
                },
            );
            Ok(WorkerSession {
                commands: cmd_tx,
                events: event_rx,
                exit: exit_rx,
            })
        }
    }
}
