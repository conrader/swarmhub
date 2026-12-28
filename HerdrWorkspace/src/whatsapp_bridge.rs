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
    triggers, whatsapp_accounts::{self, RELINK_MESSAGE, RELINK_REQUIRED},
};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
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

mod media;
mod node;
mod setup;

pub(crate) use media::{
    MediaDescriptor, MediaInfo, MediaMessage, StoredMedia, is_file_kind, load_media, store_media,
};

const WORKER_MJS: &str = include_str!("whatsapp-bridge/worker.mjs");
const WORKER_PACKAGE_JSON: &str = include_str!("whatsapp-bridge/package.json");

/// How long an emitted WhatsApp pairing QR remains valid before the UI treats it as expired.
pub(crate) const QR_TTL_MS: i64 = 60_000;
/// How long an unlinked pairing session with no active QR may sit idle before automatic cleanup.
pub(crate) const ABANDONED_PAIRING_TTL_MS: i64 = 5 * 60 * 1_000;
/// Minimum grace period after creation/update before an unlinked row without a live task
/// can be pruned as dead (protects brand-new sessions racing with list/create calls).
pub(crate) const UNLINKED_PRUNE_GRACE_MS: i64 = 30_000;
pub(crate) const UNLINK_WARNING: &str = "Local access retired. Remote logout was not confirmed. Open WhatsApp on your phone and remove this device under Linked devices.";
/// How long a pairing code for the phone is shown. WhatsApp itself ends it with the pairing connection.
pub(crate) const PAIRING_CODE_TTL_MS: i64 = 150_000;
/// Starts the reasons for which a phone that was just linked is turned away from a bot's number.
const LINK_REFUSED: &str = "This phone was not linked:";
const CLEANUP_FAILED: &str = "Local session cleanup failed. Retry logout.";
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const MEDIA_SEND_TIMEOUT: Duration = Duration::from_secs(120);
const AVAILABILITY_CACHE_TTL: Duration = Duration::from_secs(5);
const RECONNECT_BACKOFF_SECS: [u64; 5] = [2, 4, 8, 16, 30];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WorkerEvent {
    Qr {
        qr: String,
    },
    PairingCode {
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        phone: Option<String>,
        #[serde(default)]
        error: Option<String>,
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
    ChatMetadata {
        jid: String,
        name: String,
        #[serde(default)]
        is_group: bool,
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
        /// Part of the history WhatsApp hands over, not a message that just came in.
        #[serde(default)]
        history: bool,
        /// The sender's other JID, when WhatsApp names both the phone number and the `@lid`.
        #[serde(default)]
        sender_alt_jid: Option<String>,
    },
    /// The file of a message, reported right after the message itself.
    Media {
        message_id: String,
        chat_jid: String,
        #[serde(default)]
        sender_jid: String,
        #[serde(default)]
        from_me: bool,
        #[serde(default)]
        timestamp_ms: i64,
        media: MediaInfo,
    },
    /// A download ended. `descriptor` is set when the phone had to upload the file again.
    MediaResult {
        req_id: String,
        ok: bool,
        #[serde(default)]
        descriptor: Option<MediaDescriptor>,
        #[serde(default)]
        error: Option<String>,
    },
    LogoutResult { remote_unlinked: bool },
    SendResult {
        req_id: String,
        ok: bool,
        #[serde(default)]
        msg_id: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReplyQuote {
    pub id: String,
    pub sender_jid: Option<String>,
    pub from_me: Option<bool>,
    pub body: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutboundAttachment {
    pub file_path: String,
    pub mimetype: String,
    pub file_name: String,
    pub media_type: String,
    pub size_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeleteUnlinkedOutcome {
    Deleted,
    AlreadyLinked,
    NotFound,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PruneDeadReason {
    LoggedOut,
    UnlinkedStale { startup: bool },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub(crate) enum WorkerCommand {
    Send {
        owner_jid: String,
        req_id: String,
        chat_jid: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to_sender_jid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to_from_me: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to_body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mimetype: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_kind: Option<String>,
    },
    DownloadMedia {
        req_id: String,
        chat_jid: String,
        message_id: String,
        from_me: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        participant: Option<String>,
        descriptor: MediaDescriptor,
        dest_path: String,
        max_bytes: u64,
        urgent: bool,
    },
    SetConfig {
        ingest_groups: bool,
    },
    Pair {
        phone_number: String,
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

/// A code to type on the phone under Linked devices, instead of scanning the QR.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PairingCode {
    pub code: String,
    pub phone: Option<String>,
    pub expires_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveAccountState {
    pub status: String,
    pub jid: Option<String>,
    pub phone: Option<String>,
    pub last_error: Option<String>,
    pub qr: Option<QrState>,
    pub pairing_code: Option<PairingCode>,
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
            pairing_code: None,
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
    fn prepare<'a>(
        &'a self,
        _state_dir: &'a Path,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn spawn(
        &self,
        state_dir: &Path,
        account_id: &str,
        auth_dir: &Path,
        ingest_groups: bool,
    ) -> Result<WorkerSession, SpawnError>;
}

enum SupervisorStop {
    Stop,
    Logout(oneshot::Sender<bool>),
}

struct AccountRuntime {
    state: LiveAccountState,
    commands: Option<mpsc::UnboundedSender<WorkerCommand>>,
    stop_tx: Option<oneshot::Sender<SupervisorStop>>,
    task: Option<JoinHandle<()>>,
    /// A pairing code was asked for before the worker ran: sent once, when it starts.
    pair_phone: Option<String>,
}

impl Default for AccountRuntime {
    fn default() -> Self {
        Self {
            state: LiveAccountState::default(),
            commands: None,
            stop_tx: None,
            task: None,
            pair_phone: None,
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

#[derive(Debug)]
pub(crate) enum SendError {
    NotSent(String),
    Unconfirmed(String),
}

impl From<String> for SendError {
    fn from(reason: String) -> Self { Self::NotSent(reason) }
}

pub(crate) struct BridgeManager {
    // Serialize supervisor replacement with event processing, including DB writes.
    lifecycle: Mutex<()>,
    history: History,
    state_dir: PathBuf,
    accounts: Mutex<HashMap<String, AccountRuntime>>,
    pending_sends: Mutex<HashMap<String, oneshot::Sender<Result<String, String>>>>,
    pending_downloads: Mutex<HashMap<String, media::PendingDownload>>,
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
            lifecycle: Mutex::new(()),
            accounts: Mutex::new(HashMap::new()),
            pending_sends: Mutex::new(HashMap::new()),
            pending_downloads: Mutex::new(HashMap::new()),
            cached_availability: Mutex::new(None),
            factory: Arc::new(SubprocessTransportFactory::default()),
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
            lifecycle: Mutex::new(()),
            accounts: Mutex::new(HashMap::new()),
            pending_sends: Mutex::new(HashMap::new()),
            pending_downloads: Mutex::new(HashMap::new()),
            cached_availability: Mutex::new(None),
            factory,
        })
    }

    pub(crate) fn availability(&self) -> BridgeAvailability {
        self.factory.availability(&self.state_dir)
    }

    /// Returns bridge availability without blocking async worker threads, using a short TTL cache
    /// so frequent UI polling during pairing does not repeatedly probe Node.js.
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

    pub(crate) fn account_dir(&self, account_id: &str) -> PathBuf {
        self.state_dir
            .join("whatsapp")
            .join(sanitize_account_id(account_id))
    }

    pub(crate) fn auth_dir(&self, account_id: &str) -> PathBuf {
        self.account_dir(account_id).join("auth")
    }

    fn remove_auth_dir_and_empty_parent(&self, account_id: &str) -> std::io::Result<()> {
        remove_auth_dir_and_empty_parent_paths(&self.auth_dir(account_id), &self.account_dir(account_id))
    }

    fn cleanup_removed_account_runtime(&self, account_id: &str) {
        let task = self.detach_supervisor(account_id);
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(account_id);
        }
        let auth_dir = self.auth_dir(account_id);
        let account_dir = self.account_dir(account_id);
        if let Some(handle) = task {
            if !handle.is_finished() {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    let id = account_id.to_owned();
                    rt.spawn(async move {
                        finish_removed_account_cleanup_async(&id, auth_dir, account_dir, Some(handle)).await;
                    });
                    return;
                }
                handle.abort();
            }
        }
        if let Err(err) = remove_auth_dir_and_empty_parent_paths(&auth_dir, &account_dir) {
            eprintln!(
                "[whatsapp] warning: failed to remove auth dir for removed account {account_id}: {err}"
            );
        }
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

    pub(crate) fn current_pairing_code(&self, account_id: &str, now_ms: i64) -> Option<PairingCode> {
        self.live_state(account_id)?.pairing_code.filter(|code| code.expires_ms > now_ms)
    }

    /// Whether the account is a bot's own number: unlinking and clean-up never delete those.
    fn is_bot_account(&self, account_id: &str) -> bool {
        self.history
            .db()
            .ok()
            .and_then(|db| whatsapp_accounts::AccountPolicy::load(&db, account_id).ok().flatten())
            .is_some_and(|policy| policy.is_bot())
    }

    /// Asks for a code to type on the phone `digits`, starting the pairing connection if none runs.
    pub(crate) fn request_pairing_code(self: &Arc<Self>, account_id: &str, digits: &str) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let (status, jid, phone): (String, Option<String>, Option<String>) = self
            .history
            .db()
            .map_err(|_| "Could not open WhatsApp history.")?
            .query_row(
                "SELECT status, jid, phone_number FROM whatsapp_accounts WHERE id=?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|_| "Could not verify WhatsApp account.")?;
        if status != RELINK_REQUIRED && has_linked_creds(&self.auth_dir(account_id)) {
            return Err("This account is already linked. Log it out before linking it again.".into());
        }
        if let Some(known) = canonical_identity_key(jid.as_deref(), phone.as_deref())
            && known != digits
        {
            return Err(format!("This account belongs to +{known}. Link it with that number."));
        }
        let running = {
            let guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(account_id).and_then(|rt| rt.task.as_ref()).is_some_and(|task| !task.is_finished())
        };
        if !running {
            self.connect_locked(account_id)?;
        }
        let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
        let rt = guard.entry(account_id.to_owned()).or_default();
        rt.state.pairing_code = None;
        rt.state.last_error = None;
        let command = WorkerCommand::Pair { phone_number: digits.to_owned() };
        if !rt.commands.as_ref().is_some_and(|commands| commands.send(command).is_ok()) {
            rt.pair_phone = Some(digits.to_owned());
        }
        Ok(())
    }

    /// Prunes dead `logged_out` ghost rows (whose credentials are already gone), abandoned
    /// unlinked QR sessions, and duplicate rows for the same phone number / JID while never
    /// disturbing an active `connected` session.
    pub(crate) fn prune_stale_accounts(&self, now_ms: i64, startup: bool) -> usize {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut db) = self.history.db() else {
            return 0;
        };

        struct RowInfo {
            id: String,
            label: String,
            phone_number: Option<String>,
            jid: Option<String>,
            status: String,
            enabled: bool,
            last_connected_ms: Option<i64>,
            last_error: Option<String>,
            created_ms: i64,
            updated_ms: i64,
            has_private_data: bool,
            is_bot: bool,
        }

        let rows: Vec<RowInfo> = {
            let Ok(mut stmt) = db.prepare(
                "SELECT a.id, a.label, a.phone_number, a.jid, a.status, a.enabled,
                        a.last_connected_ms, a.last_error, a.created_ms, a.updated_ms,
                        (EXISTS(SELECT 1 FROM whatsapp_chats WHERE account_id = a.id)
                         OR EXISTS(SELECT 1 FROM whatsapp_messages WHERE account_id = a.id)
                         OR EXISTS(SELECT 1 FROM whatsapp_bot_grants WHERE account_id = a.id)
                         OR EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE account_id = a.id)
                         OR a.purpose = 'bot'),
                        a.purpose = 'bot'
                 FROM whatsapp_accounts a
                 ORDER BY a.created_ms ASC",
            ) else {
                return 0;
            };
            stmt.query_map([], |row| {
                Ok(RowInfo {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    phone_number: row.get(2)?,
                    jid: row.get(3)?,
                    status: row.get(4)?,
                    enabled: row.get::<_, i64>(5)? != 0,
                    last_connected_ms: row.get(6)?,
                    last_error: row.get(7)?,
                    created_ms: row.get(8)?,
                    updated_ms: row.get(9)?,
                    has_private_data: row.get::<_, i64>(10)? != 0,
                    is_bot: row.get(11)?,
                })
            })
            .ok()
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default()
        };

        if rows.is_empty() {
            return 0;
        }

        let runtime_snapshot: HashMap<String, (String, bool, bool)> = {
            let guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(id, rt)| {
                    let has_live_task = rt.task.as_ref().is_some_and(|t| !t.is_finished());
                    let has_valid_qr = rt.state.qr.as_ref().is_some_and(|q| q.expires_ms > now_ms);
                    (id.clone(), (rt.state.status.clone(), has_live_task, has_valid_qr))
                })
                .collect()
        };

        let mut dead_ids: Vec<(String, PruneDeadReason)> = Vec::new();
        let mut by_identity: HashMap<String, Vec<&RowInfo>> = HashMap::new();

        for row in &rows {
            // A bot's number waits for its phone as long as it takes, and is never merged into another account.
            if row.is_bot {
                continue;
            }
            if row.status == "logged_out" {
                // Only prune retired rows once their auth directory is confirmed gone on disk;
                // rows with leftover credentials stay visible so the operator can retry logout.
                if matches!(self.auth_dir(&row.id).try_exists(), Ok(false)) {
                    dead_ids.push((row.id.clone(), PruneDeadReason::LoggedOut));
                }
                continue;
            }

            let is_unlinked = row.jid.is_none() && row.phone_number.is_none();
            if is_unlinked && !row.has_private_data {
                if startup {
                    if matches!(self.auth_dir(&row.id).join("creds.json").try_exists(), Ok(false)) {
                        dead_ids.push((row.id.clone(), PruneDeadReason::UnlinkedStale { startup: true }));
                        continue;
                    }
                } else {
                    let (live_status, has_live_task, has_valid_qr) = runtime_snapshot
                        .get(&row.id)
                        .map(|(s, t, q)| (s.as_str(), *t, *q))
                        .unwrap_or((row.status.as_str(), false, false));
                    let recent_ts = row.updated_ms.max(row.created_ms);
                    let past_grace = now_ms.saturating_sub(recent_ts) >= UNLINKED_PRUNE_GRACE_MS;
                    let idle_expired = now_ms.saturating_sub(recent_ts) >= ABANDONED_PAIRING_TTL_MS;
                    let dead_disconnected =
                        past_grace && live_status == "disconnected" && row.last_error.is_none() && !has_live_task;
                    if dead_disconnected || (idle_expired && !has_valid_qr) {
                        dead_ids.push((row.id.clone(), PruneDeadReason::UnlinkedStale { startup: false }));
                        continue;
                    }
                }
            }

            if let Some(key) = canonical_identity_key(row.jid.as_deref(), row.phone_number.as_deref()) {
                by_identity.entry(key).or_default().push(row);
            }
        }

        // Consolidate any duplicate rows sharing the same canonical phone number / JID.
        let mut consolidations: Vec<(String, String)> = Vec::new(); // (keeper_id, dup_id)
        for (_key, mut group) in by_identity {
            if group.len() <= 1 {
                continue;
            }
            group.sort_by(|a, b| {
                let rank = |row: &RowInfo| -> (i8, bool, i64, i64, i64) {
                    let eff_status = runtime_snapshot
                        .get(&row.id)
                        .map(|(s, _, _)| s.as_str())
                        .unwrap_or(row.status.as_str());
                    let s_rank = match eff_status {
                        "connected" => 3,
                        "reconnecting" => 2,
                        "pairing" => 1,
                        "disconnected" => 0,
                        _ => -1,
                    };
                    (
                        s_rank,
                        row.enabled,
                        row.last_connected_ms.unwrap_or(0),
                        row.updated_ms,
                        row.created_ms,
                    )
                };
                rank(b).cmp(&rank(a))
            });
            let keeper = group[0];
            for dup in &group[1..] {
                consolidations.push((keeper.id.clone(), dup.id.clone()));
            }
        }

        if dead_ids.is_empty() && consolidations.is_empty() {
            return 0;
        }

        let mut removed_ids: Vec<String> = Vec::new();
        if let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) {
            for (keeper_id, dup_id) in &consolidations {
                if consolidate_duplicate_if_still_eligible_in_tx(
                    &tx,
                    keeper_id,
                    dup_id,
                    now_ms,
                    "Consolidated duplicate WhatsApp session for the same phone number",
                )
                .unwrap_or(false)
                {
                    removed_ids.push(dup_id.clone());
                }
            }
            for (dead_id, reason) in &dead_ids {
                if prune_dead_row_if_still_eligible_in_tx(
                    &tx,
                    dead_id,
                    *reason,
                    &self.auth_dir(dead_id),
                    now_ms,
                    "Pruned stale WhatsApp session",
                )
                .unwrap_or(false)
                {
                    removed_ids.push(dead_id.clone());
                }
            }
            if tx.commit().is_err() {
                return 0;
            }
        } else {
            return 0;
        }
        drop(db);

        for id in &removed_ids {
            self.cleanup_removed_account_runtime(id);
        }
        if !removed_ids.is_empty() {
            self.history.notify_changed();
        }
        removed_ids.len()
    }

    /// Removes abandoned unlinked (`jid IS NULL AND phone_number IS NULL`, no private data) rows
    /// before starting a brand-new QR pairing flow so repeated QR attempts never pile up.
    pub(crate) fn prune_unlinked_pairing_before_create(&self, now_ms: i64) -> usize {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_unlinked_pairing_before_create_locked(now_ms)
    }

    fn prune_unlinked_pairing_before_create_locked(&self, now_ms: i64) -> usize {
        let Ok(mut db) = self.history.db() else {
            return 0;
        };
        let mut removed = Vec::new();
        if let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) {
            let candidates: Vec<(String, String)> = {
                let Ok(mut stmt) = tx.prepare(
                    "SELECT a.id, a.status
                     FROM whatsapp_accounts a
                     WHERE a.jid IS NULL AND a.phone_number IS NULL AND a.purpose != 'bot'
                       AND NOT EXISTS(SELECT 1 FROM whatsapp_chats WHERE account_id = a.id)
                       AND NOT EXISTS(SELECT 1 FROM whatsapp_messages WHERE account_id = a.id)
                       AND NOT EXISTS(SELECT 1 FROM whatsapp_bot_grants WHERE account_id = a.id)
                       AND NOT EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE account_id = a.id)",
                ) else {
                    return 0;
                };
                stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .ok()
                    .map(|iter| iter.filter_map(Result::ok).collect())
                    .unwrap_or_default()
            };
            for (id, status) in candidates {
                if status == "logged_out"
                    && !matches!(self.auth_dir(&id).try_exists(), Ok(false))
                {
                    continue;
                }
                if delete_account_rows_in_tx(
                    &tx,
                    &id,
                    now_ms,
                    "Replaced by new WhatsApp QR pairing session",
                )
                .unwrap_or(false)
                {
                    removed.push(id);
                }
            }
            if removed.is_empty() {
                return 0;
            }
            if tx.commit().is_err() {
                return 0;
            }
        } else {
            return 0;
        }
        drop(db);

        for id in &removed {
            self.cleanup_removed_account_runtime(id);
        }
        if !removed.is_empty() {
            self.history.notify_changed();
        }
        removed.len()
    }

    /// Atomically prunes superseded unlinked pairing rows, inserts a new pairing row, and starts
    /// its supervisor under the lifecycle guard so concurrent `list` or `create` calls cannot
    /// race the window between DB insert and `connect`.
    /// `ownership` (a bot as owner, contact rules, limits) is saved before any phone is linked.
    pub(crate) fn create_and_connect_account(
        self: &Arc<Self>,
        id: &str,
        label: &str,
        ingest_groups: bool,
        self_chat_drafts: bool,
        ownership: &whatsapp_accounts::OwnershipChange,
        ts: i64,
    ) -> Result<(), whatsapp_accounts::Refusal> {
        let broken = |reason: &str| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, reason.to_owned());
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.prune_unlinked_pairing_before_create_locked(ts);
        {
            let mut db = self.history.db().map_err(|_| broken("Could not open workspace history."))?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| broken("Could not create WhatsApp account."))?;
            tx.execute(
                "INSERT INTO whatsapp_accounts
                    (id, label, status, enabled, ingest_groups, self_chat_drafts, created_ms, updated_ms)
                 VALUES (?1, ?2, 'pairing', 1, ?3, ?4, ?5, ?5)",
                params![
                    id,
                    label,
                    if ingest_groups { 1 } else { 0 },
                    if self_chat_drafts { 1 } else { 0 },
                    ts,
                ],
            )
            .map_err(|_| broken("Could not create WhatsApp account."))?;
            if !ownership.is_empty() {
                whatsapp_accounts::apply_ownership(&tx, id, ownership, ts)?;
            }
            tx.commit().map_err(|_| broken("Could not create WhatsApp account."))?;
        }
        if let Err(err) = self.connect_locked(id) {
            if let Ok(mut db) = self.history.db()
                && let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate)
            {
                let _ = tx.execute(
                    "DELETE FROM whatsapp_accounts WHERE id=?1 AND jid IS NULL AND phone_number IS NULL
                     AND NOT EXISTS(SELECT 1 FROM whatsapp_messages WHERE account_id=?1)
                     AND NOT EXISTS(SELECT 1 FROM whatsapp_chats WHERE account_id=?1)
                     AND NOT EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE account_id=?1)
                     AND NOT EXISTS(SELECT 1 FROM whatsapp_bot_grants WHERE account_id=?1)",
                    [id],
                );
                let _ = tx.commit();
            }
            return Err(broken(&err));
        }
        Ok(())
    }

    /// Starts enabled accounts that already have persisted session credentials on disk.
    pub(crate) fn start_enabled_accounts(self: &Arc<Self>) {
        self.prune_stale_accounts(now(), true);
        crate::whatsapp_integration::sweep_outbound_spool(&self.history, now());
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
            if !has_creds && self.is_bot_account(&id) {
                // Nothing to reconnect with: it waits for "Link again", and does not start pairing by itself.
                if let Ok(db) = self.history.db() {
                    let _ = db.execute(
                        "UPDATE whatsapp_accounts SET status=CASE WHEN jid IS NULL THEN 'disconnected' ELSE ?2 END, linked_ms=NULL WHERE id=?1",
                        params![id, RELINK_REQUIRED],
                    );
                }
                continue;
            }
            if status != "logged_out" && (has_creds || matches!(status.as_str(), "connected" | "reconnecting")) {
                let _ = self.connect(&id);
            }
        }
    }

    pub(crate) fn has_linked_creds(&self, account_id: &str) -> bool {
        has_linked_creds(&self.auth_dir(account_id))
    }

    pub(crate) fn connect(self: &Arc<Self>, account_id: &str) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        self.connect_locked(account_id)
    }

    fn connect_locked(self: &Arc<Self>, account_id: &str) -> Result<(), String> {
        if account_id.is_empty() || sanitize_account_id(account_id) != account_id {
            return Err("Invalid WhatsApp account ID.".into());
        }
        let (existing_status, existing_jid, existing_phone): (String, Option<String>, Option<String>) = self
            .history
            .db()
            .map_err(|_| "Could not open WhatsApp history.")?
            .query_row(
                "SELECT status, jid, phone_number FROM whatsapp_accounts WHERE id=?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|_| "Could not verify WhatsApp account.")?;
        if existing_status == "logged_out" {
            return Err("This account was retired. Connect a new account instead.".into());
        }
        self.stop_supervisor(account_id);

        let auth_dir = self.auth_dir(account_id);
        if existing_status == RELINK_REQUIRED {
            // What is left of the unlinked session cannot log in any more.
            self.remove_auth_dir_and_empty_parent(account_id).map_err(|_| CLEANUP_FAILED)?;
        }
        if let Err(e) = ensure_private_dir(&auth_dir) {
            let reason = format!("Could not prepare private WhatsApp auth directory: {e}");
            self.record_error(account_id, "disconnected", &reason, now());
            return Err(reason);
        }

        let has_creds = has_linked_creds(&auth_dir);
        let has_identity = existing_jid.as_deref().is_some_and(|s| !s.trim().is_empty())
            || existing_phone.as_deref().is_some_and(|s| !s.trim().is_empty());
        let initial_status = if has_creds || (has_identity && !self.is_bot_account(account_id)) {
            "reconnecting"
        } else {
            "pairing"
        };

        {
            let db = self.history.db().map_err(|_| "Could not open WhatsApp history.")?;
            if !matches!(db.execute(
                "UPDATE whatsapp_accounts SET enabled=1, status=?2, last_error=NULL, updated_ms=?3 WHERE id=?1",
                params![account_id, initial_status, now()],
            ), Ok(1)) {
                return Err(if initial_status == "reconnecting" {
                    "Could not prepare WhatsApp account for reconnection.".into()
                } else {
                    "Could not prepare WhatsApp account for pairing.".into()
                });
            }
        }
        let (stop_tx, stop_rx) = oneshot::channel();
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(account_id.to_owned()).or_default();
            rt.state.status = initial_status.into();
            rt.state.last_error = None;
            rt.state.qr = None;
            rt.state.pairing_code = None;
            rt.pair_phone = None;
            rt.state.reconnect_attempts = 0;
            rt.stop_tx = Some(stop_tx);
        }
        self.history.notify_changed();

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

    /// Disconnects an account. If the account was never linked (`jid IS NULL` and no private data),
    /// removes the empty pairing row and auth directory cleanly and returns `Ok(true)`.
    /// For linked accounts, pauses access while preserving credentials so Reconnect works (`Ok(false)`).
    pub(crate) fn disconnect(&self, account_id: &str) -> Result<bool, String> {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let mut db = self.history.db().map_err(|_| "Could not open WhatsApp history.")?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "Could not save WhatsApp disconnect.")?;
        let row: Option<(String, Option<String>, Option<String>, bool)> = tx
            .query_row(
                "SELECT a.status, a.jid, a.phone_number,
                        (EXISTS(SELECT 1 FROM whatsapp_chats WHERE account_id = a.id)
                         OR EXISTS(SELECT 1 FROM whatsapp_messages WHERE account_id = a.id)
                         OR EXISTS(SELECT 1 FROM whatsapp_bot_grants WHERE account_id = a.id)
                         OR EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE account_id = a.id)
                         OR a.purpose = 'bot')
                 FROM whatsapp_accounts a WHERE a.id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)),
            )
            .optional()
            .map_err(|_| "Could not save WhatsApp disconnect.")?;
        let Some((status, jid, phone_number, has_private_data)) = row else {
            return Err("Could not save WhatsApp disconnect.".into());
        };
        if status == "logged_out" {
            return Err("Could not save WhatsApp disconnect.".into());
        }

        let ts = now();
        if jid.is_none() && phone_number.is_none() && !has_private_data {
            delete_account_rows_in_tx(&tx, account_id, ts, "Unlinked WhatsApp session cancelled")
                .map_err(|_| "Could not save WhatsApp disconnect.")?;
            tx.commit().map_err(|_| "Could not save WhatsApp disconnect.")?;
            drop(db);
            self.cleanup_removed_account_runtime(account_id);
            self.history.notify_changed();
            return Ok(true);
        }

        if !matches!(tx.execute(
            "UPDATE whatsapp_accounts SET enabled=0, status='disconnected', last_error=NULL,
             updated_ms=?2 WHERE id=?1 AND status!='logged_out'", params![account_id, ts],
        ), Ok(1)) {
            return Err("Could not save WhatsApp disconnect.".into());
        }
        tx.commit().map_err(|_| "Could not save WhatsApp disconnect.")?;
        drop(db);
        self.stop_supervisor(account_id);
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(account_id.to_owned()).or_default();
            rt.state.status = "disconnected".into();
            rt.state.qr = None;
            rt.state.last_error = None;
            rt.commands = None;
        }
        self.history.notify_changed();
        Ok(false)
    }

    /// Guarded deletion for cancelling/cleaning up an unlinked pairing session.
    /// Verifies `jid IS NULL AND phone_number IS NULL` inside an IMMEDIATE write transaction under
    /// the lifecycle lock before deleting. If the phone already completed linking, leaves the
    /// account intact and returns `Ok(DeleteUnlinkedOutcome::AlreadyLinked)`.
    pub(crate) async fn delete_if_unlinked(&self, account_id: &str) -> Result<DeleteUnlinkedOutcome, String> {
        let auth_dir = self.auth_dir(account_id);
        let account_dir = self.account_dir(account_id);
        let task = {
            let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            let mut db = self.history.db().map_err(|_| "Could not open WhatsApp history.")?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| "Could not cancel WhatsApp pairing.")?;
            let row: Option<(String, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT status, jid, phone_number FROM whatsapp_accounts WHERE id = ?1",
                    [account_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|_| "Could not verify WhatsApp account.")?;
            let Some((status, jid, phone_number)) = row else {
                return Ok(DeleteUnlinkedOutcome::NotFound);
            };
            if jid.is_some() || phone_number.is_some() {
                return Ok(DeleteUnlinkedOutcome::AlreadyLinked);
            }
            if status == "logged_out" && !matches!(auth_dir.try_exists(), Ok(false)) {
                return Err(CLEANUP_FAILED.into());
            }
            let ts = now();
            let deleted = delete_account_rows_in_tx(
                &tx,
                account_id,
                ts,
                "Unlinked WhatsApp pairing cancelled",
            )
            .map_err(|_| "Could not delete WhatsApp pairing session.")?;
            if !deleted {
                return Ok(DeleteUnlinkedOutcome::NotFound);
            }
            tx.commit()
                .map_err(|_| "Could not delete WhatsApp pairing session.")?;
            drop(db);

            let task = self.detach_supervisor(account_id);
            {
                let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(account_id);
            }
            task
        };

        finish_removed_account_cleanup_async(account_id, auth_dir, account_dir, task).await;
        self.history.notify_changed();
        Ok(DeleteUnlinkedOutcome::Deleted)
    }

    pub(crate) async fn logout(self: &Arc<Self>, id: &str) -> Result<bool, String> {
        let reply = {
            let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            {
                let accounts = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                if accounts.get(id).is_some_and(|rt| rt.state.status == "logged_out" && rt.task.is_some()) {
                    return Err("WhatsApp logout is already in progress.".into());
                }
            }
            // Commit revocation and conservative recovery guidance before requesting unlink.
            let _ = self.persist_identity(id, None, None, Some(UNLINK_WARNING), now())?;
            let mut accounts = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = accounts.entry(id.to_owned()).or_default();
            let connected = rt.state.status == "connected" && rt.commands.take().is_some();
            rt.state = LiveAccountState {
                status: "logged_out".into(),
                last_error: Some(UNLINK_WARNING.into()),
                ..Default::default()
            };
            let (tx, rx) = oneshot::channel();
            if connected && rt.stop_tx.take().is_some_and(|stop| stop.send(SupervisorStop::Logout(tx)).is_ok()) {
                rx
            } else {
                drop(accounts);
                self.finish_logout(id, Some(UNLINK_WARNING.into()))?;
                return Ok(false);
            }
        };

        // Finish retirement even if the HTTP caller disconnects during logout.
        let manager = Arc::clone(self);
        let id = id.to_owned();
        tokio::spawn(async move {
            let confirmed = matches!(
                tokio::time::timeout(Duration::from_secs(5), reply).await,
                Ok(Ok(true))
            );
            let _lifecycle = manager.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            manager.finish_logout(&id, (!confirmed).then(|| UNLINK_WARNING.into()))?;
            Ok(confirmed)
        }).await.map_err(|_| "WhatsApp logout interrupted. Retry logout.")?
    }

    fn finish_logout(&self, id: &str, mut error: Option<String>) -> Result<(), String> {
        self.stop_supervisor(id);
        let cleanup = self.remove_auth_dir_and_empty_parent(id);
        let failed = cleanup.is_err();
        if self.is_bot_account(id) {
            // Only the link is gone. `connect_locked` tries the clean-up again before the next one.
            let message = match error.filter(|error| error == UNLINK_WARNING) {
                Some(warning) => format!("{RELINK_MESSAGE} {warning}"),
                None => RELINK_MESSAGE.to_owned(),
            };
            self.accounts.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
            if let Ok(db) = self.history.db() {
                let _ = db.execute("UPDATE whatsapp_accounts SET linked_ms=NULL WHERE id=?1", [id]);
            }
            self.persist_status(id, RELINK_REQUIRED, Some(&message), now());
            return if failed { Err(CLEANUP_FAILED.into()) } else { Ok(()) };
        }
        if failed {
            error = Some(match error {
                Some(message) => format!("{message} {CLEANUP_FAILED}"),
                None => CLEANUP_FAILED.into(),
            });
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(id.to_owned()).or_default();
            rt.state = LiveAccountState {
                status: "logged_out".into(),
                last_error: error.clone(),
                ..Default::default()
            };
            drop(guard);
            self.persist_status(id, "logged_out", error.as_deref(), now());
            return Err(error.unwrap());
        }

        // Credentials are gone from disk; remove the dead session row cleanly so logged-out
        // sessions never accumulate as clutter in the UI or database.
        let ts = now();
        let removed_in_db = self.history.db().ok().is_some_and(|mut db| {
            db.transaction().ok().is_some_and(|tx| {
                delete_account_rows_in_tx(&tx, id, ts, "WhatsApp account logged out").is_ok()
                    && tx.commit().is_ok()
            })
        });

        if removed_in_db {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(id);
            drop(guard);
            self.history.notify_changed();
        } else {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(id.to_owned()).or_default();
            rt.state = LiveAccountState {
                status: "logged_out".into(),
                last_error: error.clone(),
                ..Default::default()
            };
            drop(guard);
            self.persist_status(id, "logged_out", error.as_deref(), ts);
        }
        Ok(())
    }

    /// Deletes a bot's number for good, history and contacts included: only when the person deletes the account.
    pub(crate) fn delete_unlinked_bot_account(&self, id: &str) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let failure = "Could not delete the WhatsApp account.";
        let mut db = self.history.db().map_err(|_| failure)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|_| failure)?;
        delete_account_rows_in_tx(&tx, id, now(), "WhatsApp account deleted").map_err(|_| failure)?;
        tx.commit().map_err(|_| failure)?;
        drop(db);
        self.cleanup_removed_account_runtime(id);
        self.history.notify_changed();
        Ok(())
    }

    pub(crate) fn set_ingest_groups(&self, account_id: &str, ingest_groups: bool) {
        let tx = self
            .accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account_id)
            .and_then(|rt| rt.commands.clone());
        if let Some(tx) = tx {
            let _ = tx.send(WorkerCommand::SetConfig { ingest_groups });
        }
    }

    fn detach_supervisor(&self, account_id: &str) -> Option<JoinHandle<()>> {
        let (cmd_tx, stop_tx, task) = {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.get_mut(account_id)?;
            (rt.commands.take(), rt.stop_tx.take(), rt.task.take())
        };
        self.fail_pending_downloads(account_id);
        if let Some(tx) = cmd_tx {
            let _ = tx.send(WorkerCommand::Stop);
        }
        if let Some(tx) = stop_tx {
            let _ = tx.send(SupervisorStop::Stop);
        }
        task
    }

    fn stop_supervisor(&self, account_id: &str) {
        if let Some(handle) = self.detach_supervisor(account_id) {
            handle.abort();
        }
    }

    pub(crate) async fn send_message(
        &self,
        account_id: &str,
        owner_jid: &str,
        chat_jid: &str,
        body: &str,
    ) -> Result<String, SendError> {
        self.send_message_with_reply(account_id, owner_jid, chat_jid, body, None)
            .await
    }

    pub(crate) async fn send_message_with_reply(
        &self,
        account_id: &str,
        owner_jid: &str,
        chat_jid: &str,
        body: &str,
        reply_to: Option<&ReplyQuote>,
    ) -> Result<String, SendError> {
        self.send_message_with_options(account_id, owner_jid, chat_jid, body, reply_to, None)
            .await
    }

    pub(crate) async fn send_message_with_options(
        &self,
        account_id: &str,
        owner_jid: &str,
        chat_jid: &str,
        body: &str,
        reply_to: Option<&ReplyQuote>,
        attachment: Option<&OutboundAttachment>,
    ) -> Result<String, SendError> {
        let (req_id, rx) =
            self.enqueue_send(account_id, owner_jid, chat_jid, body, reply_to, attachment)?;
        let timeout = if attachment.is_some() {
            MEDIA_SEND_TIMEOUT
        } else {
            SEND_TIMEOUT
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result.map_err(SendError::Unconfirmed),
            Ok(Err(_)) => Err(SendError::Unconfirmed("Bridge disconnected.".into())),
            Err(_) => {
                let mut pending = self.pending_sends.lock().unwrap_or_else(|e| e.into_inner());
                pending.remove(&req_id);
                Err(SendError::Unconfirmed("Timed out waiting for WhatsApp delivery receipt.".into()))
            }
        }
    }

    fn enqueue_send(
        &self,
        account_id: &str,
        owner_jid: &str,
        chat_jid: &str,
        body: &str,
        reply_to: Option<&ReplyQuote>,
        attachment: Option<&OutboundAttachment>,
    ) -> Result<(String, oneshot::Receiver<Result<String, String>>), SendError> {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let cmd_tx = {
            let guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rt) = guard.get(account_id) else {
                return Err(SendError::NotSent("WhatsApp account is not connected.".into()));
            };
            if rt.state.jid.as_deref() != Some(owner_jid) {
                return Err(SendError::NotSent("WhatsApp sender identity changed.".into()));
            }
            if rt.state.status != "connected" {
                return Err(format!(
                    "WhatsApp account is {} (must be connected to send).",
                    rt.state.status
                ).into());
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
                owner_jid: owner_jid.to_owned(),
                req_id: req_id.clone(),
                chat_jid: chat_jid.to_owned(),
                body: body.to_owned(),
                reply_to: reply_to.map(|q| q.id.clone()),
                reply_to_sender_jid: reply_to.and_then(|q| q.sender_jid.clone()),
                reply_to_from_me: reply_to.and_then(|q| q.from_me),
                reply_to_body: reply_to.and_then(|q| q.body.clone()),
                file_path: attachment.map(|a| a.file_path.clone()),
                mimetype: attachment.map(|a| a.mimetype.clone()),
                file_name: attachment.map(|a| a.file_name.clone()),
                media_kind: attachment.map(|a| a.media_type.clone()),
            })
            .is_err()
        {
            let mut pending = self.pending_sends.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(&req_id);
            return Err(SendError::NotSent("WhatsApp bridge worker closed before accepting send command.".into()));
        }

        Ok((req_id, rx))
    }

    async fn supervise_account(
        self: Arc<Self>,
        account_id: String,
        auth_dir: PathBuf,
        mut stop_rx: oneshot::Receiver<SupervisorStop>,
    ) {
        let mut attempt: usize = 0;
        loop {
            if !matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                return;
            }
            // Dropping the handle detaches preparation. Another account may be
            // waiting on the same OnceCell initializer while this one stops.
            let manager = Arc::clone(&self);
            let preparation = tokio::spawn(async move {
                let result = manager.factory.prepare(&manager.state_dir).await;
                manager.cached_availability
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                result
            });
            let prepared = tokio::select! {
                biased;
                _ = &mut stop_rx => return,
                result = preparation => result.unwrap_or_else(|e| Err(format!("Setup task failed ({e})."))),
            };
            let spawned = {
                let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                if !matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                    return;
                }
                if let Err(message) = prepared {
                    self.record_error(
                        &account_id,
                        "disconnected",
                        &format!("WhatsApp setup failed. {message}"),
                        now(),
                    );
                    return;
                }
                let ingest_groups = self
                    .history
                    .db()
                    .ok()
                    .and_then(|db| {
                        db.query_row(
                            "SELECT ingest_groups FROM whatsapp_accounts WHERE id = ?1",
                            [&account_id],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()
                        .ok()
                        .flatten()
                    })
                    .map(|v| v != 0)
                    .unwrap_or(true);
                self.factory
                    .spawn(&self.state_dir, &account_id, &auth_dir, ingest_groups)
            };
            let session = match spawned {
                Ok(session) => session,
                Err(err) => {
                    let lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                    if !matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                        return;
                    }
                    self.record_error(&account_id, "disconnected", &err.message, now());
                    if !err.retryable {
                        return;
                    }
                    let delay = backoff_duration(attempt);
                    attempt = attempt.saturating_add(1);
                    self.record_reconnect_attempt(&account_id, attempt as u32, &err.message, now());
                    drop(lifecycle);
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
                if !matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                    let _ = commands.send(WorkerCommand::Stop);
                    return;
                }
                rt.commands = Some(commands.clone());
                if let Some(phone_number) = rt.pair_phone.take() {
                    let _ = commands.send(WorkerCommand::Pair { phone_number });
                }
            }

            let mut logged_out = false;
            let mut exit_info: Option<WorkerExit> = None;

            loop {
                tokio::select! {
                    stop = &mut stop_rx => {
                        if let Ok(SupervisorStop::Logout(reply)) = stop
                            && commands.send(WorkerCommand::Logout).is_ok()
                        {
                            // The session has been detached. Ignore late status and message events.
                            while let Some(event) = events.recv().await {
                                if let WorkerEvent::LogoutResult { remote_unlinked } = event {
                                    let _ = reply.send(remote_unlinked);
                                    return;
                                }
                            }
                        }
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
                                self.session_event(&account_id, &commands, event);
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
                            self.session_event(&account_id, &commands, event);
                        }
                        break;
                    }
                }
            }

            let lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            {
                let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                let Some(rt) = guard.get_mut(&account_id) else {
                    return;
                };
                if !rt.commands.as_ref().is_some_and(|tx| tx.same_channel(&commands)) {
                    return;
                }
                rt.commands = None;
            }
            self.fail_pending_downloads(&account_id);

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
            drop(lifecycle);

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
            rt.state.pairing_code = None;
        }
        self.persist_status(account_id, status, Some(error), at_ms);
    }

    fn record_reconnect_attempt(&self, account_id: &str, attempts: u32, reason: &str, at_ms: i64) {
        {
            let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.entry(account_id.to_owned()).or_default();
            rt.state.status = "reconnecting".into();
            rt.state.last_error = Some(reason.to_owned());
            rt.state.qr = None;
            rt.state.pairing_code = None;
            rt.state.reconnect_attempts = attempts;
        }
        self.persist_status(account_id, "reconnecting", Some(reason), at_ms);
    }

    fn session_event(&self, id: &str, commands: &mpsc::UnboundedSender<WorkerCommand>, event: WorkerEvent) {
        let _lifecycle = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.accounts.lock().unwrap_or_else(|e| e.into_inner())
            .get(id).and_then(|rt| rt.commands.as_ref())
            .is_some_and(|tx| tx.same_channel(commands));
        if current {
            self.handle_event(id, event, now());
        }
    }

    /// Processes a single decoded worker event deterministically (used both by the live supervisor
    /// loop and directly in unit tests).
    pub(crate) fn handle_event(&self, account_id: &str, event: WorkerEvent, at_ms: i64) {
        match event {
            WorkerEvent::LogoutResult { .. } => {} // Only meaningful during explicit logout.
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
                self.persist_status(account_id, "pairing", None, at_ms);
            }
            WorkerEvent::PairingCode { code, phone, error } => {
                let code = code.filter(|code| !code.trim().is_empty());
                let error = code
                    .is_none()
                    .then(|| error.unwrap_or_else(|| "WhatsApp gave no pairing code. Try again or scan the QR.".into()));
                {
                    let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                    let rt = guard.entry(account_id.to_owned()).or_default();
                    rt.state.status = "pairing".into();
                    rt.state.last_error = error.clone();
                    rt.state.pairing_code =
                        code.map(|code| PairingCode { code, phone, expires_ms: at_ms + PAIRING_CODE_TTL_MS });
                }
                self.persist_status(account_id, "pairing", error.as_deref(), at_ms);
            }
            WorkerEvent::Status {
                status,
                jid,
                phone,
                error,
            } => {
                let normalized = normalize_status(&status);
                let mut deduplicated_ids = Vec::new();
                if normalized == "connected" || normalized == "logged_out" {
                    let owner = if normalized == "connected" {
                        let Some(owner) = jid.as_deref().filter(|j| crate::whatsapp_integration::normalize_self_jid(j).is_some()) else {
                            self.stop_supervisor(account_id);
                            self.record_error(account_id, "disconnected", "Missing WhatsApp sender identity.", at_ms);
                            return;
                        };
                        Some(owner)
                    } else {
                        None
                    };
                    match self.persist_identity(account_id, owner, phone.as_deref(), error.as_deref(), at_ms) {
                        Ok(removed) => deduplicated_ids = removed,
                        Err(reason) => {
                            self.stop_supervisor(account_id);
                            let mut status = "disconnected";
                            if reason.starts_with(LINK_REFUSED) {
                                // The wrong phone was linked. Without its session the right one can be linked next.
                                let _ = self.remove_auth_dir_and_empty_parent(account_id);
                                status = RELINK_REQUIRED;
                            }
                            self.record_error(account_id, status, &reason, at_ms);
                            return;
                        }
                    }
                    if normalized == "logged_out" {
                        let _ = self.finish_logout(account_id, error);
                        let _ = bots::write(&self.history, |ctx| whatsapp_accounts::tell_unlinked(ctx, account_id));
                        return;
                    }
                } else {
                    self.persist_status(account_id, normalized, error.as_deref(), at_ms);
                }
                {
                    let mut guard = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
                    let rt = guard.entry(account_id.to_owned()).or_default();
                    rt.state.status = normalized.to_owned();
                    if normalized == "connected" {
                        rt.state.jid = jid;
                        rt.state.phone = phone;
                    }
                    rt.state.last_error = error.clone();
                    if normalized != "pairing" {
                        rt.state.pairing_code = None;
                        rt.state.qr = None;
                    }
                    if normalized == "connected" {
                        rt.state.reconnect_attempts = 0;
                    }
                }
                if normalized != "connected" {
                    self.fail_pending_downloads(account_id);
                }
                for old_id in deduplicated_ids {
                    self.cleanup_removed_account_runtime(&old_id);
                }
            }
            WorkerEvent::ChatMetadata {
                jid,
                name,
                is_group,
            } => {
                if !self.live_state(account_id).is_some_and(|state| state.status == "connected") {
                    return;
                }
                if let Ok(changed) = self.upsert_chat_metadata(account_id, &jid, &name, is_group)
                    && changed
                {
                    self.history.notify_changed();
                }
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
                history,
                sender_alt_jid,
            } => {
                if !self.live_state(account_id).is_some_and(|state| state.status == "connected") {
                    return;
                }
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
                    history,
                    sender_alt_jid,
                };
                if let Ok(inserted) = self.ingest_message(account_id, &msg, at_ms)
                    && inserted
                {
                    self.history.notify_changed();
                }
            }
            WorkerEvent::Media {
                message_id,
                chat_jid,
                sender_jid,
                from_me,
                timestamp_ms,
                media,
            } => {
                if !self.live_state(account_id).is_some_and(|state| state.status == "connected") {
                    return;
                }
                let message = MediaMessage {
                    id: message_id,
                    chat_jid: chat_jid.trim().to_owned(),
                    sender_jid,
                    from_me,
                    timestamp_ms: if timestamp_ms > 0 { timestamp_ms } else { at_ms },
                };
                self.ingest_media(account_id, &message, &media, at_ms);
            }
            WorkerEvent::MediaResult {
                req_id,
                ok,
                descriptor,
                error,
            } => self.finish_download(account_id, &req_id, ok, descriptor, error, at_ms),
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
                        msg_id.filter(|id| !id.trim().is_empty())
                            .ok_or_else(|| "Missing WhatsApp delivery receipt.".to_owned())
                    } else {
                        Err(error.unwrap_or_else(|| "WhatsApp send failed.".into()))
                    };
                    let _ = tx.send(result);
                }
            }
        }
    }

    // A linked device suffix can change without changing the owner. A NULL
    // previous JID may represent a legacy logout with unowned data left behind.
    // When connecting a known identity, any prior row for the same phone number / JID
    // is consolidated into `id` (migrating active bot grants) and its ID is returned
    // so the caller can stop its supervisor and delete its auth directory.
    fn persist_identity(
        &self,
        id: &str,
        owner: Option<&str>,
        phone: Option<&str>,
        error: Option<&str>,
        ts: i64,
    ) -> Result<Vec<String>, String> {
        use crate::whatsapp_integration::normalize_self_jid;
        if id.is_empty() || sanitize_account_id(id) != id {
            return Err("Invalid WhatsApp account ID.".into());
        }
        let mut db = self.history.db().map_err(|_| "Could not open WhatsApp history.")?;
        let failure = "Could not save WhatsApp identity and isolate account data.";
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| failure)?;
        // An account ID belongs to one owner for life. Never overwrite an unknown
        // legacy history or attach a different device owner to existing rows.
        let (old, retired, current_label): (Option<String>, bool, String) = tx.query_row(
            "SELECT jid, status='logged_out', label FROM whatsapp_accounts WHERE id=?1",
            [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).map_err(|_| failure)?;
        let is_bot = is_bot_row(&tx, id).map_err(|_| failure)?;
        let first_link = old.is_none();
        if let Some(jid) = owner {
            let new = normalize_self_jid(jid).ok_or("Invalid WhatsApp owner.")?;
            let matches = match old {
                Some(previous) => normalize_self_jid(&previous).as_ref() == Some(&new),
                None => tx.query_row(
                    "SELECT NOT (EXISTS(SELECT 1 FROM whatsapp_chats WHERE account_id=?1)
                     OR EXISTS(SELECT 1 FROM whatsapp_messages WHERE account_id=?1)
                     OR (?2=0 AND EXISTS(SELECT 1 FROM whatsapp_bot_grants WHERE account_id=?1))
                     OR EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE account_id=?1))",
                    // A bot's number may have rights before it has a phone.
                    params![id, is_bot], |r| r.get(0),
                ).map_err(|_| failure)?,
            };
            if is_bot && !matches {
                return Err(format!(
                    "{LINK_REFUSED} it is not the number this account belongs to. Remove SwarmHub under Linked devices on it and link the original phone."
                ));
            }
            if retired || !matches {
                return Err("Cannot verify the original WhatsApp owner. History preserved. Connect a new account.".into());
            }
        } else if is_bot {
            // Unlinking takes only the link away. The owner's JID stays, so that only the same number comes back.
            tx.execute(
                "UPDATE whatsapp_accounts SET status=?2, linked_ms=NULL, last_error=?3, updated_ms=?4 WHERE id=?1",
                params![id, RELINK_REQUIRED, error.unwrap_or(RELINK_MESSAGE), ts],
            ).map_err(|_| failure)?;
            tx.commit().map_err(|_| failure)?;
            self.history.notify_changed();
            return Ok(Vec::new());
        } else {
            close_account_draft_cards_in_tx(&tx, id, ts, "WhatsApp account logged out")
                .map_err(|_| failure)?;
            tx.execute("DELETE FROM whatsapp_bot_grants WHERE account_id=?1", [id])
                .map_err(|_| failure)?;
            tx.execute(
                "UPDATE whatsapp_outbound_drafts SET status='rejected', updated_ms=?2
                 WHERE account_id=?1 AND status IN ('pending','approved')",
                params![id, ts],
            ).map_err(|_| failure)?;
        }
        let status = if owner.is_some() { "connected" } else { "logged_out" };
        if !matches!(tx.execute(
            "UPDATE whatsapp_accounts SET status=?2, jid=?3, phone_number=?4,
             last_connected_ms=?5, last_error=?6, updated_ms=?7,
             linked_ms=CASE WHEN ?3 IS NULL THEN NULL ELSE coalesce(linked_ms,?7) END,
             enabled=CASE WHEN ?3 IS NULL THEN 0 ELSE enabled END WHERE id=?1",
            params![id, status, owner, owner.and(phone), owner.map(|_| ts), error, ts],
        ), Ok(1)) {
            return Err(failure.into());
        }

        let mut deduplicated_ids = Vec::new();
        if let Some(new_key) = owner.and_then(|jid| canonical_identity_key(Some(jid), phone)) {
            let others: Vec<(String, String, Option<String>, Option<String>)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT id, label, jid, phone_number FROM whatsapp_accounts
                         WHERE id != ?1
                         ORDER BY updated_ms DESC, created_ms DESC",
                    )
                    .map_err(|_| failure)?;
                stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map_err(|_| failure)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|_| failure)?
            };
            let mut adopted_label = !is_default_account_label(&current_label);
            for (other_id, other_label, other_jid, other_phone) in others {
                if canonical_identity_key(other_jid.as_deref(), other_phone.as_deref()).as_deref()
                    != Some(new_key.as_str())
                {
                    continue;
                }
                // Merging would delete a bot's number, or take a person's number over for a bot.
                if is_bot || is_bot_row(&tx, &other_id).map_err(|_| failure)? {
                    return Err(format!(
                        "{LINK_REFUSED} its number is already used by the WhatsApp account \"{other_label}\". Remove SwarmHub under Linked devices on it and link another phone."
                    ));
                }
                let adopt = if !adopted_label && !is_default_account_label(&other_label) {
                    adopted_label = true;
                    Some(other_label.as_str())
                } else {
                    None
                };
                consolidate_duplicate_in_tx(
                    &tx,
                    id,
                    &other_id,
                    adopt,
                    ts,
                    "Replaced by re-linked WhatsApp session for the same phone number",
                )
                .map_err(|_| failure)?;
                deduplicated_ids.push(other_id);
            }
        }

        if is_bot {
            whatsapp_accounts::settle_owner(&tx, id, first_link, ts).map_err(|_| failure)?;
        }
        tx.commit().map_err(|_| failure)?;
        self.history.notify_changed();
        Ok(deduplicated_ids)
    }

    fn persist_status(
        &self,
        account_id: &str,
        status: &str,
        error: Option<&str>,
        at_ms: i64,
    ) {
        let Ok(db) = self.history.db() else { return };
        let _ = db.execute(
            "UPDATE whatsapp_accounts SET status=?2, last_error=?3, updated_ms=?4 WHERE id=?1 AND (status!='logged_out' OR ?2='logged_out')",
            params![account_id, status, error, at_ms],
        );
        self.history.notify_changed();
    }

    /// Updates or inserts a chat's display name / group subject while respecting `enabled` and
    /// `ingest_groups` flags and never overwriting a real name with a raw JID.
    pub(crate) fn upsert_chat_metadata(
        &self,
        account_id: &str,
        jid: &str,
        name: &str,
        is_group: bool,
    ) -> Result<bool, String> {
        let trimmed_jid = jid.trim();
        let trimmed_name = name.trim();
        if trimmed_jid.is_empty()
            || trimmed_name.is_empty()
            || trimmed_name.eq_ignore_ascii_case(trimmed_jid)
        {
            return Ok(false);
        }
        let is_group = is_group || trimmed_jid.ends_with("@g.us");
        let db = self
            .history
            .db()
            .map_err(|_| "Could not open workspace history database.".to_owned())?;
        let flags: Option<(i64, i64)> = db
            .query_row(
                "SELECT enabled, ingest_groups FROM whatsapp_accounts WHERE id = ?1 AND status = 'connected' AND jid IS NOT NULL",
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
        upsert_chat_metadata_row(&db, account_id, trimmed_jid, trimmed_name, is_group)
            .map_err(|e| format!("Could not store WhatsApp chat metadata: {e}"))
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
        let is_group = msg.is_group || msg.chat_jid.trim().ends_with("@g.us");
        let live;
        let inserted = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history database.".to_owned())?;
            let flags: Option<(i64, i64, Option<i64>)> = db
                .query_row(
                    "SELECT enabled, ingest_groups, linked_ms FROM whatsapp_accounts WHERE id = ?1 AND status = 'connected' AND jid IS NOT NULL",
                    [account_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|e| format!("Could not query WhatsApp account: {e}"))?;
            let Some((enabled, ingest_groups, linked_ms)) = flags else {
                return Ok(false);
            };
            live = whatsapp_accounts::is_live(linked_ms, msg);
            if enabled == 0 || (is_group && ingest_groups == 0) {
                return Ok(false);
            }
            upsert_message_row(&db, account_id, msg, is_group)
                .map_err(|e| format!("Could not store WhatsApp message: {e}"))?
        };

        if inserted && live && !msg.from_me {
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
    /// Handed over as history: kept, but nobody wakes for it.
    pub history: bool,
    pub sender_alt_jid: Option<String>,
}

pub(crate) fn upsert_chat_metadata_row(
    db: &Connection,
    account_id: &str,
    jid: &str,
    name: &str,
    is_group: bool,
) -> rusqlite::Result<bool> {
    let trimmed_jid = jid.trim();
    let trimmed_name = name.trim();
    if trimmed_jid.is_empty()
        || trimmed_name.is_empty()
        || trimmed_name.eq_ignore_ascii_case(trimmed_jid)
    {
        return Ok(false);
    }
    let is_group = is_group || trimmed_jid.ends_with("@g.us");
    let changed = db.execute(
        "INSERT INTO whatsapp_chats (account_id, jid, name, is_group, muted, last_message_ms, unread_count)
         VALUES (?1, ?2, ?3, ?4, 0, NULL, 0)
         ON CONFLICT(account_id, jid) DO UPDATE SET
           name = excluded.name,
           is_group = MAX(whatsapp_chats.is_group, excluded.is_group)
         WHERE whatsapp_chats.name IS NOT excluded.name
            OR whatsapp_chats.is_group < excluded.is_group",
        params![
            account_id,
            trimmed_jid,
            trimmed_name,
            if is_group { 1 } else { 0 },
        ],
    )?;
    Ok(changed > 0)
}

pub(crate) fn upsert_message_row(
    db: &Connection,
    account_id: &str,
    msg: &IngestMessage,
    is_group: bool,
) -> rusqlite::Result<bool> {
    let trimmed_jid = msg.chat_jid.trim();
    let chat_name = msg
        .chat_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(trimmed_jid))
        .unwrap_or(trimmed_jid);
    let unread_inc: i64 = if msg.from_me || msg.history { 0 } else { 1 };
    db.execute(
        "INSERT INTO whatsapp_chats (account_id, jid, name, is_group, muted, last_message_ms, unread_count)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
         ON CONFLICT(account_id, jid) DO UPDATE SET
           name = CASE
             WHEN excluded.name != '' AND lower(excluded.name) != lower(excluded.jid) THEN excluded.name
             WHEN whatsapp_chats.name = '' THEN excluded.name
             ELSE whatsapp_chats.name
           END,
           is_group = MAX(whatsapp_chats.is_group, excluded.is_group),
           last_message_ms = MAX(COALESCE(whatsapp_chats.last_message_ms, 0), excluded.last_message_ms),
           unread_count = whatsapp_chats.unread_count + excluded.unread_count",
        params![
            account_id,
            trimmed_jid,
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
            trimmed_jid,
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
    let Some(admitted) = whatsapp_accounts::admit(ctx.db, account_id, msg, is_group, ctx.now, ctx.zone)? else {
        return Ok(false);
    };
    let all_triggers = triggers::list(ctx.db)?;
    if all_triggers.is_empty() {
        return Ok(false);
    }

    let trimmed_jid = msg.chat_jid.trim();
    let chat_name_owned: String = msg
        .chat_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(trimmed_jid))
        .map(str::to_owned)
        .or_else(|| {
            ctx.db
                .query_row(
                    "SELECT name FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
                    params![account_id, trimmed_jid],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| trimmed_jid.to_owned());
    let chat_name = chat_name_owned.as_str();
    let mut payload = json!({
        "source": "whatsapp",
        "quiet": true,
        "account_id": account_id,
        "message_id": msg.id,
        "chat_jid": trimmed_jid,
        "chat_name": chat_name,
        "is_group": is_group,
        "sender_jid": msg.sender_jid,
        "sender_name": msg.sender_name,
        "media_type": msg.media_type,
        "body": msg.body,
        "timestamp_ms": msg.timestamp_ms,
    });
    if let Some(until) = admitted.hold_until_ms {
        payload[triggers::HOLD_UNTIL] = json!(until);
    }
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
        // The owner of the number gets each message once, by the number's own trigger.
        if admitted.owner.as_ref() == Some(&trigger.owner_bot) && !triggers::config_direct(&trigger.config) {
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
    serde_json::from_value(triggers::source_config(raw)).unwrap_or_default()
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
             ORDER BY (lower(bot_name) = lower(?2)) DESC, updated_ms DESC
             LIMIT 1",
            params![account_id, owner_bot_name, owner_bot_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((access, allow_groups)) = grant else {
        return Ok(false);
    };
    if !matches!(access.as_str(), "read" | "read_draft" | "read_send") {
        return Ok(false);
    }
    if is_group && allow_groups == 0 {
        return Ok(false);
    }
    Ok(true)
}

#[derive(Default)]
struct SubprocessTransportFactory {
    /// The Node.js the last setup ran on. Every spawn follows a setup.
    node: Mutex<Option<PathBuf>>,
}

impl TransportFactory for SubprocessTransportFactory {
    fn availability(&self, state_dir: &Path) -> BridgeAvailability {
        let bridge_dir = resolve_bridge_dir(state_dir);
        let found = node::find(state_dir);
        BridgeAvailability {
            ready: found != node::Found::Missing,
            bridge_dir: bridge_dir.display().to_string(),
            hint: availability_hint(&found, setup::in_progress(&bridge_dir)).map(Into::into),
        }
    }

    fn prepare<'a>(
        &'a self,
        state_dir: &'a Path,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let runtime = node::obtain(state_dir.to_path_buf());
            let node = setup::prepare(resolve_bridge_dir(state_dir), runtime).await?;
            *self.node.lock().unwrap_or_else(|e| e.into_inner()) = Some(node.node);
            Ok(())
        })
    }

    fn spawn(
        &self,
        state_dir: &Path,
        account_id: &str,
        auth_dir: &Path,
        ingest_groups: bool,
    ) -> Result<WorkerSession, SpawnError> {
        let bridge_dir = resolve_bridge_dir(state_dir);
        ensure_private_dir(auth_dir).map_err(|e| SpawnError {
            message: format!("Could not prepare private WhatsApp auth dir: {e}"),
            retryable: false,
        })?;

        let node = self.node.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut child = Command::new(node.unwrap_or_else(|| "node".into()))
            .arg("worker.mjs")
            .arg("--auth-dir")
            .arg(auth_dir)
            .arg("--account-id")
            .arg(account_id)
            .arg("--ingest-groups")
            .arg(if ingest_groups { "1" } else { "0" })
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

fn availability_hint(found: &node::Found, preparing: bool) -> Option<&'static str> {
    match (found, preparing) {
        (node::Found::Missing, _) => Some(node::HINT),
        (node::Found::Downloadable, true) => Some("Downloading Node.js for WhatsApp…"),
        (node::Found::Ready(_), true) => Some("Preparing WhatsApp dependencies…"),
        (node::Found::Downloadable, false) => {
            Some("SwarmHub downloads Node.js (about 55 MB) for itself when you connect.")
        }
        (node::Found::Ready(_), false) => None,
    }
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

/// Canonical numeric WhatsApp phone identity key derived from either a Baileys JID
/// (stripping `:device` suffix and `@s.whatsapp.net`) or a formatted phone number.
pub(crate) fn canonical_identity_key(jid: Option<&str>, phone: Option<&str>) -> Option<String> {
    if let Some(raw_jid) = jid
        && let Some(norm) = crate::whatsapp_integration::normalize_self_jid(raw_jid.trim())
        && let Some((digits, _)) = norm.split_once('@')
        && !digits.is_empty()
    {
        return Some(digits.to_owned());
    }
    let digits: String = phone
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then_some(digits)
}

fn is_default_account_label(label: &str) -> bool {
    let trimmed = label.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("personal")
        || trimmed.eq_ignore_ascii_case("whatsapp")
}

fn close_account_draft_cards_in_tx(
    tx: &rusqlite::Transaction<'_>,
    account_id: &str,
    ts: i64,
    note: &str,
) -> rusqlite::Result<()> {
    let card_ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT card_id FROM whatsapp_outbound_drafts
             WHERE account_id = ?1 AND status IN ('pending', 'approved') AND card_id IS NOT NULL",
        )?;
        stmt.query_map([account_id], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .filter_map(|raw| raw.parse::<i64>().ok())
            .collect()
    };
    for card_id in card_ids {
        let _ = bots::card_life::close_draft_card(tx, ts, card_id, "withdrawn", Some(note));
    }
    Ok(())
}

pub(crate) fn delete_account_rows_in_tx(
    tx: &rusqlite::Transaction<'_>,
    account_id: &str,
    ts: i64,
    note: &str,
) -> rusqlite::Result<bool> {
    close_account_draft_cards_in_tx(tx, account_id, ts, note)?;
    // Explicitly delete messages first so `whatsapp_messages_fts_ad` runs even without
    // `PRAGMA recursive_triggers = ON`.
    tx.execute("DELETE FROM whatsapp_message_media WHERE account_id = ?1", [account_id])?;
    tx.execute("DELETE FROM whatsapp_messages WHERE account_id = ?1", [account_id])?;
    tx.execute("DELETE FROM whatsapp_chats WHERE account_id = ?1", [account_id])?;
    tx.execute("DELETE FROM whatsapp_bot_grants WHERE account_id = ?1", [account_id])?;
    tx.execute("DELETE FROM whatsapp_outbound_drafts WHERE account_id = ?1", [account_id])?;
    tx.execute("DELETE FROM whatsapp_account_contacts WHERE account_id = ?1", [account_id])?;
    triggers::remove_direct_whatsapp(tx, account_id)?;
    let deleted = tx.execute("DELETE FROM whatsapp_accounts WHERE id = ?1", [account_id])?;
    Ok(deleted > 0)
}

fn remove_auth_dir_and_empty_parent_paths(
    auth_dir: &Path,
    account_dir: &Path,
) -> std::io::Result<()> {
    // Downloaded files go with the credentials: their messages are deleted at the same time.
    for dir in [auth_dir, account_dir.join("media").as_path()] {
        match fs::remove_dir_all(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    // Best-effort cleanup of the now-empty `<state_dir>/whatsapp/<id>` wrapper directory.
    let _ = fs::remove_dir(account_dir);
    Ok(())
}

async fn finish_removed_account_cleanup_async(
    account_id: &str,
    auth_dir: PathBuf,
    account_dir: PathBuf,
    task: Option<JoinHandle<()>>,
) {
    if let Some(mut handle) = task {
        if !handle.is_finished() {
            if tokio::time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
    }
    if let Err(err) = remove_auth_dir_and_empty_parent_paths(&auth_dir, &account_dir) {
        eprintln!(
            "[whatsapp] warning: failed to remove auth dir for removed account {account_id}: {err}"
        );
    }
}

fn is_bot_row(db: &Connection, account_id: &str) -> rusqlite::Result<bool> {
    Ok(whatsapp_accounts::AccountPolicy::load(db, account_id)?.is_some_and(|policy| policy.is_bot()))
}

pub(crate) fn prune_dead_row_if_still_eligible_in_tx(
    tx: &rusqlite::Transaction<'_>,
    account_id: &str,
    reason: PruneDeadReason,
    auth_dir: &Path,
    now_ms: i64,
    note: &str,
) -> rusqlite::Result<bool> {
    let row: Option<(String, Option<String>, Option<String>, i64, i64, bool)> = tx
        .query_row(
            "SELECT a.status, a.jid, a.phone_number, a.created_ms, a.updated_ms,
                    (EXISTS(SELECT 1 FROM whatsapp_chats WHERE account_id = a.id)
                     OR EXISTS(SELECT 1 FROM whatsapp_messages WHERE account_id = a.id)
                     OR EXISTS(SELECT 1 FROM whatsapp_bot_grants WHERE account_id = a.id)
                     OR EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE account_id = a.id)
                     OR a.purpose = 'bot')
             FROM whatsapp_accounts a WHERE a.id = ?1",
            [account_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, i64>(5)? != 0,
                ))
            },
        )
        .optional()?;
    let Some((status, jid, phone_number, created_ms, updated_ms, has_private_data)) = row else {
        return Ok(false);
    };
    let still_eligible = match reason {
        PruneDeadReason::LoggedOut => {
            status == "logged_out" && !is_bot_row(tx, account_id)? && matches!(auth_dir.try_exists(), Ok(false))
        }
        PruneDeadReason::UnlinkedStale { startup } => {
            let unlinked_clean = status != "logged_out"
                && status != "connected"
                && jid.is_none()
                && phone_number.is_none()
                && !has_private_data;
            if !unlinked_clean {
                false
            } else if startup {
                matches!(auth_dir.join("creds.json").try_exists(), Ok(false))
            } else {
                now_ms.saturating_sub(updated_ms.max(created_ms)) >= UNLINKED_PRUNE_GRACE_MS
            }
        }
    };
    if !still_eligible {
        return Ok(false);
    }
    delete_account_rows_in_tx(tx, account_id, now_ms, note)
}

pub(crate) fn consolidate_duplicate_if_still_eligible_in_tx(
    tx: &rusqlite::Transaction<'_>,
    keeper_id: &str,
    duplicate_id: &str,
    ts: i64,
    note: &str,
) -> rusqlite::Result<bool> {
    if keeper_id == duplicate_id || is_bot_row(tx, keeper_id)? || is_bot_row(tx, duplicate_id)? {
        return Ok(false);
    }
    let keeper: Option<(String, String, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT label, status, jid, phone_number FROM whatsapp_accounts WHERE id = ?1",
            [keeper_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let dup: Option<(String, String, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT label, status, jid, phone_number FROM whatsapp_accounts WHERE id = ?1",
            [duplicate_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (Some((keeper_label, keeper_status, keeper_jid, keeper_phone)), Some((dup_label, dup_status, dup_jid, dup_phone))) =
        (keeper, dup)
    else {
        return Ok(false);
    };
    if keeper_status == "logged_out" {
        return Ok(false);
    }
    if dup_status == "connected" && keeper_status != "connected" {
        return Ok(false);
    }
    let keeper_key = canonical_identity_key(keeper_jid.as_deref(), keeper_phone.as_deref());
    let dup_key = canonical_identity_key(dup_jid.as_deref(), dup_phone.as_deref());
    if keeper_key.is_none() || keeper_key != dup_key {
        return Ok(false);
    }
    let adopted_label =
        (is_default_account_label(&keeper_label) && !is_default_account_label(&dup_label))
            .then_some(dup_label.as_str());
    consolidate_duplicate_in_tx(tx, keeper_id, duplicate_id, adopted_label, ts, note)?;
    Ok(true)
}

fn consolidate_duplicate_in_tx(
    tx: &rusqlite::Transaction<'_>,
    keeper_id: &str,
    duplicate_id: &str,
    adopted_label: Option<&str>,
    ts: i64,
    note: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO whatsapp_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
         SELECT ?1, bot_name, access, allow_groups, updated_ms
         FROM whatsapp_bot_grants
         WHERE account_id = ?2 AND access != 'none'
         ON CONFLICT(account_id, bot_name) DO NOTHING",
        params![keeper_id, duplicate_id],
    )?;
    if let Some(label) = adopted_label {
        tx.execute(
            "UPDATE whatsapp_accounts SET label = ?2, updated_ms = ?3 WHERE id = ?1",
            params![keeper_id, label, ts],
        )?;
    }
    let _ = delete_account_rows_in_tx(tx, duplicate_id, ts, note)?;
    Ok(())
}

pub(crate) fn random_hex_id() -> String {
    let mut bytes = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Returns `true` when `creds.json` exists, is valid JSON within a size cap,
/// and reflects a linked WhatsApp session (`registered == true` or non-empty `me.id`).
fn has_linked_creds(auth_dir: &Path) -> bool {
    const MAX_CREDS_BYTES: u64 = 1_048_576;
    let Ok(file) = fs::File::open(auth_dir.join("creds.json")) else {
        return false;
    };
    let mut buf = Vec::new();
    if file.take(MAX_CREDS_BYTES + 1).read_to_end(&mut buf).is_err()
        || buf.len() as u64 > MAX_CREDS_BYTES
    {
        return false;
    }
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf) else {
        return false;
    };
    let registered = obj
        .get("registered")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_me_id = obj
        .get("me")
        .and_then(Value::as_object)
        .and_then(|me| me.get("id"))
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty());
    // A code that was asked for and never typed on the phone leaves a `me` without the phone's signature.
    let code_not_typed = obj.get("pairingCode").and_then(Value::as_str).is_some_and(|code| !code.is_empty())
        && obj.get("account").is_none_or(Value::is_null);
    registered || (has_me_id && !code_not_typed)
}

#[cfg(test)]
pub(crate) mod mock {
    use super::*;

    #[test]
    fn only_a_server_that_cannot_get_node_asks_the_person_for_it() {
        let ready = node::Found::Ready(node::Node { node: "node".into(), npm: "npm".into() });
        assert_eq!(availability_hint(&ready, false), None);
        assert_eq!(availability_hint(&node::Found::Missing, false), Some(node::HINT));
        for preparing in [false, true] {
            let hint = availability_hint(&node::Found::Downloadable, preparing).unwrap();
            assert!(hint.contains("Node.js") && !hint.contains("Install"), "{hint}");
        }
        assert!(availability_hint(&ready, true).unwrap().starts_with("Preparing"));
    }

    #[tokio::test]
    async fn stop_before_or_during_setup_exits_without_cancelling_install() {
        #[derive(Default)]
        struct PendingSetup {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
            finished: tokio::sync::Notify,
        }
        impl TransportFactory for PendingSetup {
            fn availability(&self, _: &Path) -> BridgeAvailability {
                unreachable!()
            }

            fn prepare<'a>(
                &'a self,
                _: &'a Path,
            ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
                Box::pin(async {
                    self.started.notify_one();
                    self.release.notified().await;
                    self.finished.notify_one();
                    Ok(())
                })
            }

            fn spawn(&self, _: &Path, _: &str, _: &Path, _: bool) -> Result<WorkerSession, SpawnError> {
                panic!("stopped account spawned a worker")
            }
        }

        let root = tempfile::tempdir().unwrap();
        let history = History::open_at(&root.path().join("workspace")).unwrap();
        let setup = Arc::new(PendingSetup::default());
        let bridge = BridgeManager::with_factory(history, setup.clone());
        let (stop, rx) = oneshot::channel();
        assert!(stop.send(SupervisorStop::Stop).is_ok());
        let limit = Duration::from_secs(2);
        tokio::time::timeout(
            limit,
            bridge
                .clone()
                .supervise_account("early".into(), root.path().into(), rx),
        )
        .await
        .unwrap();
        tokio::task::yield_now().await;
        assert!(futures_util::FutureExt::now_or_never(setup.started.notified()).is_none());

        let (stop, rx) = oneshot::channel();
        let supervisor =
            tokio::spawn(bridge.supervise_account("pending".into(), root.path().into(), rx));
        tokio::time::timeout(limit, setup.started.notified())
            .await
            .unwrap();
        assert!(stop.send(SupervisorStop::Stop).is_ok());
        tokio::time::timeout(limit, supervisor)
            .await
            .unwrap()
            .unwrap();
        setup.release.notify_one();
        tokio::time::timeout(limit, setup.finished.notified())
            .await
            .unwrap();
    }

    #[test]
    fn chat_metadata_event_upgrades_raw_jid_and_respects_ingest_groups() {
        let root = tempfile::tempdir().unwrap();
        let history = History::open_at(&root.path().join("workspace")).unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO whatsapp_accounts
                    (id, label, status, enabled, ingest_groups, self_chat_drafts, created_ms, updated_ms)
                 VALUES ('acc1', 'Personal', 'disconnected', 1, 1, 1, 1000, 1000),
                        ('acc-nogrp', 'DMOnly', 'disconnected', 1, 0, 1, 1000, 1000)",
                [],
            )
            .unwrap();
        }
        let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        bridge.handle_event(
            "acc1",
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("48111222333:1@s.whatsapp.net".into()),
                phone: Some("+48111222333".into()),
                error: None,
            },
            1001,
        );
        bridge.handle_event(
            "acc-nogrp",
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("48111222334:1@s.whatsapp.net".into()),
                phone: Some("+48111222334".into()),
                error: None,
            },
            1001,
        );

        let group_jid = "120363000000000105@g.us";
        // First message arrives before group metadata -> stored with raw JID as fallback name.
        bridge.handle_event(
            "acc1",
            WorkerEvent::Message {
                id: "m1".into(),
                chat_jid: group_jid.into(),
                chat_name: Some(group_jid.into()),
                is_group: true,
                sender_jid: "48500111222@s.whatsapp.net".into(),
                sender_name: "Konrad".into(),
                from_me: false,
                body: "REF\n0000000123".into(),
                media_type: None,
                timestamp_ms: 2000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            2000,
        );

        let name_before: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT name FROM whatsapp_chats WHERE account_id = 'acc1' AND jid = ?1",
                [group_jid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(name_before, group_jid);

        // NDJSON chat_metadata event upgrades raw JID to real group subject.
        let event: WorkerEvent = serde_json::from_str(
            r#"{"type":"chat_metadata","jid":"120363000000000105@g.us","name":"studio.example","is_group":true}"#,
        )
        .unwrap();
        bridge.handle_event("acc1", event.clone(), 2100);
        bridge.handle_event("acc-nogrp", event, 2100);

        let db = history.db().unwrap();
        let (name_after, last_ms, unread): (String, Option<i64>, i64) = db
            .query_row(
                "SELECT name, last_message_ms, unread_count FROM whatsapp_chats WHERE account_id = 'acc1' AND jid = ?1",
                [group_jid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(name_after, "studio.example");
        assert_eq!(last_ms, Some(2000));
        assert_eq!(unread, 1);

        // Account with ingest_groups = 0 must ignore group chat_metadata.
        let nogrp_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM whatsapp_chats WHERE account_id = 'acc-nogrp' AND jid = ?1",
                [group_jid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nogrp_count, 0);

        // Later message without a subject (or raw JID) never reverts real name back to raw JID.
        drop(db);
        bridge.handle_event(
            "acc1",
            WorkerEvent::Message {
                id: "m2".into(),
                chat_jid: group_jid.into(),
                chat_name: None,
                is_group: true,
                sender_jid: "48500111222@s.whatsapp.net".into(),
                sender_name: "Konrad".into(),
                from_me: false,
                body: "follow up".into(),
                media_type: None,
                timestamp_ms: 2200,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            2200,
        );
        let name_final: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT name FROM whatsapp_chats WHERE account_id = 'acc1' AND jid = ?1",
                [group_jid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(name_final, "studio.example");

        // Whitespace-padded chat_jid is trimmed consistently across storage and trigger forwarding.
        let padded_jid = format!("  {group_jid}  ");
        let trigger_bot = {
            let (_s2, h2) = crate::bots::testing::journal(&["WaTrigBot"]);
            let b = crate::bots::testing::bot(&h2, "WaTrigBot");
            let bridge2 = BridgeManager::with_factory(h2.clone(), MockTransportFactory::new());
            let trigger_id = {
                let db = h2.db().unwrap();
                db.execute(
                    "INSERT INTO whatsapp_accounts
                        (id, label, status, enabled, ingest_groups, self_chat_drafts, created_ms, updated_ms)
                     VALUES ('acc-trim', 'Trim', 'disconnected', 1, 1, 1, 1000, 1000)",
                    [],
                )
                .unwrap();
                let (trigger, _) = crate::triggers::create(
                    &db,
                    &crate::triggers::CreateTrigger {
                        name: "wa-watch".into(),
                        owner_bot: b.name.clone(),
                        source_kind: "webhook".into(),
                        config_json: json!({ "accept_sources": ["whatsapp"] }).to_string(),
                        remediation_scope: Some("investigate_only".into()),
                        poll_interval_secs: None,
                        cooldown_secs: Some(60),
                        max_consecutive_failures: None,
                        daily_action_cap: None,
                        webhook_secret: None,
                    },
                    1000,
                )
                .unwrap()
                .unwrap();
                trigger.id
            };
            bridge2.handle_event(
                "acc-trim",
                WorkerEvent::Status {
                    status: "connected".into(),
                    jid: Some("48111222335:1@s.whatsapp.net".into()),
                    phone: Some("+48111222335".into()),
                    error: None,
                },
                1001,
            );
            {
                let db = h2.db().unwrap();
                db.execute(
                    "INSERT INTO whatsapp_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                     VALUES ('acc-trim', ?1, 'read', 1, 1001)",
                    [&b.name],
                )
                .unwrap();
            }
            bridge2.handle_event(
                "acc-trim",
                WorkerEvent::ChatMetadata {
                    jid: group_jid.into(),
                    name: "studio.example".into(),
                    is_group: true,
                },
                1002,
            );
            bridge2.handle_event(
                "acc-trim",
                WorkerEvent::Message {
                    id: "m-trim".into(),
                    chat_jid: padded_jid.clone(),
                    chat_name: Some(padded_jid),
                    is_group: false, // inferred from trimmed jid ending in @g.us
                    sender_jid: "48500111222@s.whatsapp.net".into(),
                    sender_name: "Konrad".into(),
                    from_me: false,
                    body: "trimmed check".into(),
                    media_type: None,
                    timestamp_ms: 2300,
                    raw_json: None,
                    history: false,
                    sender_alt_jid: None,
                },
                2300,
            );
            let db = h2.db().unwrap();
            let stored_jid: String = db
                .query_row(
                    "SELECT chat_jid FROM whatsapp_messages WHERE account_id = 'acc-trim' AND id = 'm-trim'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stored_jid, group_jid);
            let events = crate::triggers::events(&db, trigger_id, 10).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].payload["chat_jid"], group_jid);
            assert_eq!(events[0].payload["chat_name"], "studio.example");
            assert_eq!(events[0].payload["is_group"], true);
            b.name
        };
        assert_eq!(trigger_bot, "WaTrigBot");
    }

    #[test]
    fn upsert_chat_metadata_row_uses_is_not_so_null_name_upgrades() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE whatsapp_chats (
                account_id TEXT NOT NULL,
                jid TEXT NOT NULL,
                name TEXT,
                is_group INTEGER NOT NULL DEFAULT 0,
                muted INTEGER NOT NULL DEFAULT 0,
                last_message_ms INTEGER,
                unread_count INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (account_id, jid)
            );
            INSERT INTO whatsapp_chats (account_id, jid, name, is_group)
            VALUES ('acc1', '120363null@g.us', NULL, 1);",
        )
        .unwrap();

        let changed =
            upsert_chat_metadata_row(&conn, "acc1", "120363null@g.us", "Recovered Group", true)
                .unwrap();
        assert!(changed, "IS NOT must treat NULL != 'Recovered Group' as changed");
        let name: String = conn
            .query_row(
                "SELECT name FROM whatsapp_chats WHERE account_id = 'acc1' AND jid = '120363null@g.us'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(name, "Recovered Group");

        let unchanged =
            upsert_chat_metadata_row(&conn, "acc1", "120363null@g.us", "Recovered Group", true)
                .unwrap();
        assert!(!unchanged);
    }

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
            _ingest_groups: bool,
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

    #[tokio::test]
    async fn connect_requires_linked_creds_before_entering_reconnecting() {
        let root = tempfile::tempdir().unwrap();
        let history = History::open_at(&root.path().join("workspace")).unwrap();
        let cases = [
            ("acc-empty", "", "pairing"),
            ("acc-corrupt", "{not valid json", "pairing"),
            ("acc-unreg", r#"{"registered":false}"#, "pairing"),
            ("acc-reg", r#"{"registered":true}"#, "reconnecting"),
            (
                "acc-me",
                r#"{"registered":false,"me":{"id":"15551234567:1@s.whatsapp.net"}}"#,
                "reconnecting",
            ),
        ];

        {
            let db = history.db().unwrap();
            for (id, _, _) in &cases {
                db.execute(
                    "INSERT INTO whatsapp_accounts
                        (id, label, status, enabled, ingest_groups, self_chat_drafts, created_ms, updated_ms)
                     VALUES (?1, ?1, 'disconnected', 1, 1, 1, 1000, 1000)",
                    params![id],
                )
                .unwrap();
            }
        }

        let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        for (id, creds_body, expected_status) in &cases {
            let auth_dir = bridge.auth_dir(id);
            ensure_private_dir(&auth_dir).unwrap();
            fs::write(auth_dir.join("creds.json"), creds_body).unwrap();

            bridge.connect(id).unwrap();

            let db_status: String = history
                .db()
                .unwrap()
                .query_row(
                    "SELECT status FROM whatsapp_accounts WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(db_status, *expected_status, "DB status mismatch for {id}");

            let mem_status = bridge
                .accounts
                .lock()
                .unwrap()
                .get(*id)
                .unwrap()
                .state
                .status
                .clone();
            assert_eq!(
                mem_status, *expected_status,
                "in-memory status mismatch for {id}"
            );

            bridge.stop_supervisor(id);
        }
    }
}
