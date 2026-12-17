//! Native Telegram runtime:
//! - Encrypted token/session storage (SwarmHub Vault when configured, or workspace-private
//!   AES-256-GCM keyfile fallback; plaintext secrets are never stored in SQLite or logs).
//! - Native Telegram Bot API HTTP client (`getMe`, `getUpdates`, `sendMessage`) + per-account
//!   long-polling supervisor that caches chats and messages into SQLite.
//! - Clean MTProto personal-account session & sidecar bridge interface (`mode = 'mtproto'`)
//!   supporting QR/phone pairing and external bridge dispatch without bloating Cargo dependencies.

use crate::{
    history::{History, now},
    vault::Vault,
};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::watch;

pub(crate) const DEFAULT_BOT_API_BASE: &str = "https://api.telegram.org";
const SECRETS_DIR_NAME: &str = "telegram-secrets";
const MASTER_KEY_FILE: &str = ".master.key";
const LONG_POLL_TIMEOUT_SECS: u64 = 25;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 20;
const HTTP_POLL_REQUEST_TIMEOUT_SECS: u64 = 35;

pub(crate) const MTPROTO_BRIDGE_HINT: &str =
    "Bot API works natively with a BotFather token. Personal MTProto accounts store encrypted session credentials and require a configured MTProto bridge URL (or SWARMHUB_TELEGRAM_MTPROTO_BRIDGE_URL) for live sync.";

static MANAGERS: OnceLock<Mutex<HashMap<PathBuf, Arc<TelegramManager>>>> = OnceLock::new();

pub(crate) fn manager_for(history: &History) -> Arc<TelegramManager> {
    let key = history.file().to_path_buf();
    let registry = MANAGERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| {
            let base = std::env::var("SWARMHUB_TELEGRAM_API_BASE")
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_BOT_API_BASE.to_owned());
            TelegramManager::new(history.clone(), base)
        })
        .clone()
}

#[cfg(test)]
pub(crate) fn register_manager_for_test(history: &History, mgr: Arc<TelegramManager>) {
    let registry = MANAGERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(history.file().to_path_buf(), mgr);
}

pub(crate) fn random_hex_id() -> String {
    let mut bytes = [0u8; 12];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return format!("tg{nanos:024x}");
    }
    let mut out = String::with_capacity(24);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn vault_key_for_account(account_id: &str) -> String {
    format!("telegram_account_{account_id}")
}

/// Encrypted secret payload stored in Vault or workspace-local AES-256-GCM file.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum AccountSecret {
    BotApi {
        token: String,
    },
    Mtproto {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_string: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bridge_token: Option<String>,
    },
}

/// Non-secret MTProto configuration persisted in `telegram_accounts.mtproto_config_json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MtprotoConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_url: Option<String>,
    #[serde(default = "default_mtproto_auth_method")]
    pub auth_method: String,
    #[serde(default)]
    pub has_session: bool,
}

fn default_mtproto_auth_method() -> String {
    "qr".to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BotIdentity {
    pub user_id: i64,
    pub username: Option<String>,
    pub first_name: String,
    pub is_bot: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IngestMessage {
    pub id: String,
    pub chat_id: String,
    pub chat_type: String,
    pub chat_title: String,
    pub chat_username: Option<String>,
    pub is_group: bool,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_username: Option<String>,
    pub from_me: bool,
    pub body: String,
    pub media_type: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub timestamp_ms: i64,
    pub raw_json: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SendError {
    NotSent(String),
    Unconfirmed(String),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct LiveState {
    pub status: String,
    pub last_error: Option<String>,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyncOutcome {
    pub synced_messages: usize,
    pub update_offset: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MtprotoStartOutcome {
    pub status: String,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
    pub username: Option<String>,
    pub user_id: Option<i64>,
    pub last_error: Option<String>,
}

// ---------------------------------------------------------------------------
// Encrypted secret storage (Vault when available + AES-256-GCM local fallback)
// ---------------------------------------------------------------------------

fn secrets_dir(history: &History) -> PathBuf {
    history
        .file()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(SECRETS_DIR_NAME)
}

fn ensure_secrets_dir(dir: &Path) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|_| "Could not create private Telegram secrets directory.".to_owned())?;
    let mode = fs::symlink_metadata(dir)
        .map_err(|_| "Could not inspect Telegram secrets directory.".to_owned())?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn load_or_create_local_key(dir: &Path) -> Result<LessSafeKey, String> {
    ensure_secrets_dir(dir)?;
    let key_path = dir.join(MASTER_KEY_FILE);
    let raw: [u8; 32] = match fs::read(&key_path) {
        Ok(bytes) => {
            if bytes.len() != 32 {
                return Err("Telegram local encryption key is corrupted.".to_owned());
            }
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            out
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut raw = [0u8; 32];
            SystemRandom::new()
                .fill(&mut raw)
                .map_err(|_| "Could not generate Telegram encryption key.".to_owned())?;
            let tmp = dir.join(format!("{MASTER_KEY_FILE}.{}.tmp", random_hex_id()));
            let write_res = (|| -> std::io::Result<()> {
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&tmp)?;
                file.write_all(&raw)?;
                file.sync_all()?;
                Ok(())
            })();
            if write_res.is_err() {
                let _ = fs::remove_file(&tmp);
                return Err("Could not create Telegram local encryption key.".to_owned());
            }
            let link_res = fs::hard_link(&tmp, &key_path);
            let _ = fs::remove_file(&tmp);
            match link_res {
                Ok(()) => raw,
                Err(link_err) if link_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let bytes = fs::read(&key_path)
                        .map_err(|_| "Could not read Telegram local encryption key.".to_owned())?;
                    if bytes.len() != 32 {
                        return Err("Telegram local encryption key is corrupted.".to_owned());
                    }
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&bytes);
                    out
                }
                Err(_) => {
                    return Err("Could not publish Telegram local encryption key.".to_owned());
                }
            }
        }
        Err(_) => {
            return Err("Could not read Telegram local encryption key.".to_owned());
        }
    };
    let unbound = UnboundKey::new(&AES_256_GCM, &raw)
        .map_err(|_| "Could not initialize Telegram AES-256-GCM key.".to_owned())?;
    Ok(LessSafeKey::new(unbound))
}

fn secret_file_path(history: &History, vault_key: &str) -> Result<PathBuf, String> {
    if vault_key.is_empty()
        || !vault_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("Invalid Telegram secret key name.".to_owned());
    }
    Ok(secrets_dir(history).join(format!("{vault_key}.enc")))
}

pub(crate) fn save_account_secret(
    history: &History,
    vault: Option<&Vault>,
    vault_key: &str,
    secret: &AccountSecret,
) -> Result<(), String> {
    let serialized = serde_json::to_string(secret)
        .map_err(|_| "Could not serialize Telegram credentials.".to_owned())?;
    if let Some(vault) = vault {
        vault
            .put_connector(history, vault_key, serialized)
            .map_err(|_| "Could not save Telegram credentials in Vault.".to_owned())?;
        // Remove any legacy local encrypted file if migrating into Vault.
        if let Ok(path) = secret_file_path(history, vault_key) {
            let _ = fs::remove_file(path);
        }
        return Ok(());
    }
    let dir = secrets_dir(history);
    let key = load_or_create_local_key(&dir)?;
    let path = secret_file_path(history, vault_key)?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| "Could not generate encryption nonce.".to_owned())?;
    let mut buffer = serialized.into_bytes();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(vault_key.as_bytes()),
        &mut buffer,
    )
    .map_err(|_| "Could not encrypt Telegram credentials.".to_owned())?;
    let mut out = Vec::with_capacity(NONCE_LEN + buffer.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&buffer);

    let tmp = dir.join(format!("{vault_key}.{}.tmp", random_hex_id()));
    {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| "Could not create Telegram encrypted credential file.".to_owned())?;
        file.write_all(&out)
            .map_err(|_| "Could not write Telegram encrypted credential file.".to_owned())?;
    }
    fs::rename(&tmp, &path).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "Could not persist Telegram encrypted credential file.".to_owned()
    })?;
    Ok(())
}

pub(crate) fn load_account_secret(
    history: &History,
    vault: Option<&Vault>,
    vault_key: &str,
) -> Result<Option<AccountSecret>, String> {
    if let Some(vault) = vault
        && let Some(raw) = vault
            .lookup(history, vault_key)
            .map_err(|_| "Could not read Telegram credentials from Vault.".to_owned())?
    {
        let parsed: AccountSecret = serde_json::from_str(&raw)
            .map_err(|_| "Stored Telegram Vault credentials are invalid.".to_owned())?;
        return Ok(Some(parsed));
    }
    let path = secret_file_path(history, vault_key)?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes =
        fs::read(&path).map_err(|_| "Could not read Telegram encrypted credential file.".to_owned())?;
    if bytes.len() <= NONCE_LEN {
        return Err("Stored Telegram credential file is truncated.".to_owned());
    }
    let dir = secrets_dir(history);
    let key = load_or_create_local_key(&dir)?;
    let nonce = Nonce::try_assume_unique_for_key(&bytes[..NONCE_LEN])
        .map_err(|_| "Invalid Telegram encryption nonce.".to_owned())?;
    let mut ciphertext = bytes[NONCE_LEN..].to_vec();
    let plaintext = key
        .open_in_place(nonce, Aad::from(vault_key.as_bytes()), &mut ciphertext)
        .map_err(|_| "Could not decrypt Telegram credentials.".to_owned())?;
    let parsed: AccountSecret = serde_json::from_slice(plaintext)
        .map_err(|_| "Decrypted Telegram credentials are invalid JSON.".to_owned())?;
    Ok(Some(parsed))
}

pub(crate) fn delete_account_secret(
    history: &History,
    vault: Option<&Vault>,
    vault_key: &str,
) -> Result<(), String> {
    if let Some(vault) = vault {
        vault
            .remove_connector(history, vault_key)
            .map_err(|_| "Could not delete Telegram credentials from Vault.".to_owned())?;
    }
    if let Ok(path) = secret_file_path(history, vault_key)
        && path.exists()
    {
        fs::remove_file(&path)
            .map_err(|_| "Could not delete local Telegram encrypted credentials.".to_owned())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Telegram Bot API HTTP Client
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct TgApiEnvelope<T> {
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    error_code: Option<i64>,
}

#[derive(Deserialize)]
struct TgUser {
    id: i64,
    #[serde(default)]
    is_bot: bool,
    #[serde(default)]
    first_name: String,
    #[serde(default)]
    last_name: Option<String>,
    #[serde(default)]
    username: Option<String>,
}

#[derive(Deserialize)]
struct TgChat {
    id: i64,
    #[serde(rename = "type")]
    chat_type: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    first_name: Option<String>,
    #[serde(default)]
    last_name: Option<String>,
}

#[derive(Deserialize)]
struct TgReplyMessage {
    message_id: i64,
}

#[derive(Deserialize)]
struct TgMessage {
    message_id: i64,
    date: i64,
    chat: TgChat,
    #[serde(default)]
    from: Option<TgUser>,
    #[serde(default)]
    sender_chat: Option<TgChat>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    reply_to_message: Option<TgReplyMessage>,
    #[serde(default)]
    photo: Option<Value>,
    #[serde(default)]
    document: Option<Value>,
    #[serde(default)]
    audio: Option<Value>,
    #[serde(default)]
    video: Option<Value>,
    #[serde(default)]
    voice: Option<Value>,
    #[serde(default)]
    sticker: Option<Value>,
    #[serde(default)]
    location: Option<Value>,
    #[serde(default)]
    contact: Option<Value>,
}

#[derive(Deserialize)]
struct TgUpdate {
    update_id: i64,
    #[serde(default)]
    message: Option<TgMessage>,
    #[serde(default)]
    edited_message: Option<TgMessage>,
    #[serde(default)]
    channel_post: Option<TgMessage>,
    #[serde(default)]
    edited_channel_post: Option<TgMessage>,
}

fn format_user_name(u: &TgUser) -> String {
    let full = match u.last_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(last) => format!("{} {last}", u.first_name.trim()),
        None => u.first_name.trim().to_owned(),
    };
    if !full.is_empty() {
        return full;
    }
    u.username
        .as_deref()
        .map(|s| format!("@{s}"))
        .unwrap_or_else(|| u.id.to_string())
}

fn format_chat_title(c: &TgChat) -> String {
    if let Some(title) = c.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return title.to_owned();
    }
    let first = c.first_name.as_deref().map(str::trim).unwrap_or("");
    let last = c.last_name.as_deref().map(str::trim).unwrap_or("");
    let combined = match (first.is_empty(), last.is_empty()) {
        (false, false) => format!("{first} {last}"),
        (false, true) => first.to_owned(),
        (true, false) => last.to_owned(),
        (true, true) => String::new(),
    };
    if !combined.is_empty() {
        return combined;
    }
    if let Some(username) = c.username.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return format!("@{username}");
    }
    c.id.to_string()
}

fn detect_media_type(m: &TgMessage) -> Option<String> {
    if m.photo.is_some() {
        Some("photo".into())
    } else if m.document.is_some() {
        Some("document".into())
    } else if m.voice.is_some() {
        Some("voice".into())
    } else if m.audio.is_some() {
        Some("audio".into())
    } else if m.video.is_some() {
        Some("video".into())
    } else if m.sticker.is_some() {
        Some("sticker".into())
    } else if m.location.is_some() {
        Some("location".into())
    } else if m.contact.is_some() {
        Some("contact".into())
    } else {
        None
    }
}

fn sanitize_api_error(raw: &str, token: &str) -> String {
    if token.is_empty() {
        raw.to_owned()
    } else {
        raw.replace(token, "[REDACTED]")
    }
}

fn parse_tg_message(msg: &TgMessage, bot_user_id: Option<i64>, raw: Option<String>) -> IngestMessage {
    let chat_id = msg.chat.id.to_string();
    let chat_type = msg.chat.chat_type.to_ascii_lowercase();
    let is_group = matches!(chat_type.as_str(), "group" | "supergroup" | "channel");
    let chat_title = format_chat_title(&msg.chat);
    let chat_username = msg.chat.username.clone();
    let (sender_id, sender_name, sender_username, from_me) = if let Some(ref user) = msg.from {
        (
            user.id.to_string(),
            format_user_name(user),
            user.username.clone(),
            bot_user_id.is_some_and(|bid| bid == user.id),
        )
    } else if let Some(ref sender_chat) = msg.sender_chat {
        (
            sender_chat.id.to_string(),
            format_chat_title(sender_chat),
            sender_chat.username.clone(),
            false,
        )
    } else {
        (
            chat_id.clone(),
            chat_title.clone(),
            chat_username.clone(),
            false,
        )
    };
    let media_type = detect_media_type(msg);
    let body = msg
        .text
        .as_deref()
        .or(msg.caption.as_deref())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            media_type
                .as_deref()
                .map(|m| format!("[{m}]"))
                .unwrap_or_default()
        });
    IngestMessage {
        id: msg.message_id.to_string(),
        chat_id,
        chat_type,
        chat_title,
        chat_username,
        is_group,
        sender_id,
        sender_name,
        sender_username,
        from_me,
        body,
        media_type,
        reply_to_message_id: msg
            .reply_to_message
            .as_ref()
            .map(|r| r.message_id.to_string()),
        timestamp_ms: msg.date.saturating_mul(1_000),
        raw_json: raw,
    }
}

pub(crate) fn upsert_message_row(
    db: &Connection,
    account_id: &str,
    msg: &IngestMessage,
    ingest_groups: bool,
) -> rusqlite::Result<bool> {
    if msg.is_group && !ingest_groups {
        return Ok(false);
    }
    let already_exists: bool = db
        .query_row(
            "SELECT 1 FROM telegram_messages WHERE account_id = ?1 AND chat_id = ?2 AND id = ?3",
            params![account_id, msg.chat_id, msg.id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let unread_delta: i64 = if !msg.from_me && !already_exists { 1 } else { 0 };
    db.execute(
        "INSERT INTO telegram_chats
            (account_id, chat_id, chat_type, title, username, is_group, last_message_ms, unread_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(account_id, chat_id) DO UPDATE SET
            chat_type = CASE WHEN excluded.chat_type != '' THEN excluded.chat_type ELSE telegram_chats.chat_type END,
            title = CASE WHEN excluded.title != '' THEN excluded.title ELSE telegram_chats.title END,
            username = COALESCE(excluded.username, telegram_chats.username),
            is_group = excluded.is_group,
            last_message_ms = MAX(COALESCE(telegram_chats.last_message_ms, 0), excluded.last_message_ms),
            unread_count = telegram_chats.unread_count + ?8",
        params![
            account_id,
            msg.chat_id,
            msg.chat_type,
            msg.chat_title,
            msg.chat_username,
            if msg.is_group { 1 } else { 0 },
            msg.timestamp_ms,
            unread_delta,
        ],
    )?;
    db.execute(
        "INSERT INTO telegram_messages
            (id, account_id, chat_id, sender_id, sender_name, sender_username, from_me,
             body, media_type, reply_to_message_id, timestamp_ms, raw_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(account_id, chat_id, id) DO UPDATE SET
            body = excluded.body,
            sender_name = CASE WHEN excluded.sender_name != '' THEN excluded.sender_name ELSE telegram_messages.sender_name END,
            media_type = COALESCE(excluded.media_type, telegram_messages.media_type),
            raw_json = COALESCE(excluded.raw_json, telegram_messages.raw_json)",
        params![
            msg.id,
            account_id,
            msg.chat_id,
            msg.sender_id,
            msg.sender_name,
            msg.sender_username,
            if msg.from_me { 1 } else { 0 },
            msg.body,
            msg.media_type,
            msg.reply_to_message_id,
            msg.timestamp_ms,
            msg.raw_json,
        ],
    )?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// TelegramManager: Bot API client + polling supervisor + MTProto bridge client
// ---------------------------------------------------------------------------

pub(crate) struct TelegramManager {
    history: History,
    api_base: String,
    http: reqwest::Client,
    poll_http: reqwest::Client,
    pollers: Mutex<HashMap<String, watch::Sender<bool>>>,
    sync_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    live: Mutex<HashMap<String, LiveState>>,
}

impl TelegramManager {
    pub(crate) fn new(history: History, api_base: impl Into<String>) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("reqwest client builds");
        let poll_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(HTTP_POLL_REQUEST_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("reqwest poll client builds");
        Arc::new(Self {
            history,
            api_base: api_base.into().trim_end_matches('/').to_owned(),
            http,
            poll_http,
            pollers: Mutex::new(HashMap::new()),
            sync_locks: Mutex::new(HashMap::new()),
            live: Mutex::new(HashMap::new()),
        })
    }

    fn sync_lock_for(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.sync_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(account_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    pub(crate) fn default_mtproto_bridge_url() -> Option<String> {
        std::env::var("SWARMHUB_TELEGRAM_MTPROTO_BRIDGE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn live_state(&self, account_id: &str) -> Option<LiveState> {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account_id)
            .cloned()
    }

    fn set_live_state(&self, account_id: &str, state: LiveState) {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account_id.to_owned(), state);
    }

    pub(crate) fn clear_live_state(&self, account_id: &str) {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
    }

    pub(crate) async fn bot_api_get_me(&self, token: &str) -> Result<BotIdentity, String> {
        let url = format!("{}/bot{}/getMe", self.api_base, token);
        let resp = self.http.get(&url).send().await.map_err(|err| {
            format!(
                "Could not reach Telegram Bot API: {}",
                sanitize_api_error(&err.to_string(), token)
            )
        })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|err| {
            format!(
                "Could not read Telegram getMe response: {}",
                sanitize_api_error(&err.to_string(), token)
            )
        })?;
        let parsed: TgApiEnvelope<TgUser> = serde_json::from_str(&text).map_err(|_| {
            format!("Telegram Bot API returned unexpected response (HTTP {status}).")
        })?;
        if !parsed.ok {
            let desc = parsed
                .description
                .unwrap_or_else(|| format!("HTTP {}", parsed.error_code.unwrap_or(status.as_u16() as i64)));
            return Err(format!(
                "Telegram Bot API rejected token: {}",
                sanitize_api_error(&desc, token)
            ));
        }
        let user = parsed
            .result
            .ok_or_else(|| "Telegram getMe response missed user identity.".to_owned())?;
        Ok(BotIdentity {
            user_id: user.id,
            username: user.username,
            first_name: user.first_name,
            is_bot: user.is_bot,
        })
    }

    pub(crate) async fn bot_api_send_message(
        &self,
        token: &str,
        chat_id: &str,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> Result<String, SendError> {
        let url = format!("{}/bot{}/sendMessage", self.api_base, token);
        let chat_id_val: Value = chat_id
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(chat_id.to_owned()));
        let mut payload = json!({
            "chat_id": chat_id_val,
            "text": text,
        });
        if let Some(reply_id) = reply_to_message_id.and_then(|s| s.parse::<i64>().ok()) {
            payload["reply_parameters"] = json!({ "message_id": reply_id });
        }
        let payload_str = serde_json::to_string(&payload).map_err(|_| {
            SendError::NotSent("Could not serialize Telegram sendMessage payload.".to_owned())
        })?;
        let resp = match self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload_str)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let msg = sanitize_api_error(&err.to_string(), token);
                if err.is_connect() {
                    return Err(SendError::NotSent(format!(
                        "Could not connect to Telegram Bot API: {msg}"
                    )));
                }
                return Err(SendError::Unconfirmed(format!(
                    "Telegram sendMessage transport interrupted: {msg}"
                )));
            }
        };
        let status = resp.status();
        let body = match resp.text().await {
            Ok(b) => b,
            Err(err) => {
                return Err(SendError::Unconfirmed(format!(
                    "Could not read Telegram sendMessage response: {}",
                    sanitize_api_error(&err.to_string(), token)
                )));
            }
        };
        let parsed: TgApiEnvelope<TgMessage> = match serde_json::from_str(&body) {
            Ok(p) => p,
            Err(_) => {
                if status.is_client_error() {
                    return Err(SendError::NotSent(format!(
                        "Telegram Bot API rejected sendMessage (HTTP {status})."
                    )));
                }
                return Err(SendError::Unconfirmed(format!(
                    "Telegram sendMessage returned unreadable response (HTTP {status})."
                )));
            }
        };
        if !parsed.ok {
            let desc = parsed
                .description
                .unwrap_or_else(|| format!("HTTP {}", parsed.error_code.unwrap_or(status.as_u16() as i64)));
            return Err(SendError::NotSent(format!(
                "Telegram Bot API error: {}",
                sanitize_api_error(&desc, token)
            )));
        }
        let msg = parsed.result.ok_or_else(|| {
            SendError::Unconfirmed("Telegram sendMessage succeeded without message_id.".to_owned())
        })?;
        Ok(msg.message_id.to_string())
    }

    async fn poll_bot_api_updates(
        &self,
        token: &str,
        offset: i64,
        timeout_secs: u64,
    ) -> Result<Vec<TgUpdate>, String> {
        let allowed = r#"["message","edited_message","channel_post","edited_channel_post"]"#;
        let url = format!(
            "{}/bot{}/getUpdates?offset={}&timeout={}&allowed_updates={}",
            self.api_base,
            token,
            offset,
            timeout_secs,
            percent_encoding::utf8_percent_encode(allowed, percent_encoding::NON_ALPHANUMERIC)
        );
        let client = if timeout_secs > 0 {
            &self.poll_http
        } else {
            &self.http
        };
        let resp = client.get(&url).send().await.map_err(|err| {
            format!(
                "Telegram getUpdates request failed: {}",
                sanitize_api_error(&err.to_string(), token)
            )
        })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|err| {
            format!(
                "Could not read Telegram getUpdates response: {}",
                sanitize_api_error(&err.to_string(), token)
            )
        })?;
        let parsed: TgApiEnvelope<Vec<TgUpdate>> = serde_json::from_str(&text).map_err(|_| {
            format!("Telegram getUpdates returned unexpected payload (HTTP {status}).")
        })?;
        if !parsed.ok {
            let desc = parsed
                .description
                .unwrap_or_else(|| format!("HTTP {}", parsed.error_code.unwrap_or(status.as_u16() as i64)));
            return Err(format!(
                "Telegram getUpdates error: {}",
                sanitize_api_error(&desc, token)
            ));
        }
        Ok(parsed.result.unwrap_or_default())
    }

    pub(crate) async fn sync_bot_api_once(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
        timeout_secs: u64,
    ) -> Result<SyncOutcome, String> {
        let sync_lock = self.sync_lock_for(account_id);
        let _sync_guard = sync_lock.lock().await;

        let (vault_key, offset, bot_user_id, ingest_groups) = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let row: Option<(String, Option<String>, i64, Option<i64>, bool, bool)> = db
                .query_row(
                    "SELECT mode, vault_token_key, update_offset, bot_user_id, ingest_groups, enabled
                     FROM telegram_accounts WHERE id = ?1",
                    [account_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get::<_, i64>(4)? != 0,
                            r.get::<_, i64>(5)? != 0,
                        ))
                    },
                )
                .optional()
                .map_err(|_| "Could not load Telegram account.".to_owned())?;
            let Some((mode, key, offset, bot_user_id, ingest_groups, enabled)) = row else {
                return Err("Telegram account not found.".to_owned());
            };
            if mode != "bot_api" {
                return Err("Direct Bot API sync is only available for Bot API accounts.".to_owned());
            }
            if !enabled {
                return Err("Telegram account is disconnected. Connect it before syncing.".to_owned());
            }
            let key = key.ok_or_else(|| "Telegram account has no stored credentials.".to_owned())?;
            (key, offset, bot_user_id, ingest_groups)
        };

        let secret = load_account_secret(&self.history, vault, &vault_key)?
            .ok_or_else(|| "Telegram bot token not found in secure storage.".to_owned())?;
        let token = match secret {
            AccountSecret::BotApi { token } => token,
            AccountSecret::Mtproto { .. } => {
                return Err("Expected Bot API token credentials for this account.".to_owned());
            }
        };

        let updates = self.poll_bot_api_updates(&token, offset, timeout_secs).await?;
        let ts = now();
        let mut next_offset = offset;
        let mut synced_messages = 0usize;

        let changed = {
            let mut db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let tx = db
                .transaction()
                .map_err(|_| "Could not start Telegram sync transaction.".to_owned())?;
            let still_enabled: bool = tx
                .query_row(
                    "SELECT enabled FROM telegram_accounts WHERE id = ?1",
                    [account_id],
                    |r| Ok(r.get::<_, i64>(0)? != 0),
                )
                .optional()
                .map_err(|_| "Could not verify Telegram account state.".to_owned())?
                .unwrap_or(false);
            if !still_enabled {
                return Ok(SyncOutcome {
                    synced_messages: 0,
                    update_offset: offset,
                });
            }
            for upd in updates {
                next_offset = next_offset.max(upd.update_id.saturating_add(1));
                let msg_opt = upd
                    .message
                    .or(upd.edited_message)
                    .or(upd.channel_post)
                    .or(upd.edited_channel_post);
                if let Some(msg) = msg_opt {
                    let ingested = parse_tg_message(&msg, bot_user_id, None);
                    if upsert_message_row(&tx, account_id, &ingested, ingest_groups)
                        .map_err(|_| "Could not persist Telegram message.".to_owned())?
                    {
                        synced_messages += 1;
                    }
                }
            }
            let changed = tx
                .execute(
                    "UPDATE telegram_accounts
                     SET update_offset = ?2, last_poll_ms = ?3, last_connected_ms = ?3,
                         status = 'connected', last_error = NULL, updated_ms = ?3
                     WHERE id = ?1 AND enabled = 1",
                    params![account_id, next_offset, ts],
                )
                .map_err(|_| "Could not update Telegram sync offset.".to_owned())?;
            if changed == 1 {
                tx.commit()
                    .map_err(|_| "Could not commit Telegram sync transaction.".to_owned())?;
            }
            changed
        };
        if changed == 1 {
            self.set_live_state(
                account_id,
                LiveState {
                    status: "connected".into(),
                    last_error: None,
                    qr: None,
                    qr_expires_ms: None,
                },
            );
            if synced_messages > 0 {
                self.history.notify_changed();
            }
        }
        Ok(SyncOutcome {
            synced_messages: if changed == 1 { synced_messages } else { 0 },
            update_offset: if changed == 1 { next_offset } else { offset },
        })
    }

    pub(crate) async fn mtproto_start_session(
        &self,
        account_id: &str,
        config: &MtprotoConfig,
        phone_number: Option<&str>,
        secret: &AccountSecret,
    ) -> MtprotoStartOutcome {
        let bridge_url = config
            .bridge_url
            .clone()
            .or_else(Self::default_mtproto_bridge_url);
        let outcome = if let Some(bridge_url) = bridge_url {
            let (api_hash, session_string, bridge_token) = match secret {
                AccountSecret::Mtproto {
                    api_hash,
                    session_string,
                    bridge_token,
                } => (
                    api_hash.clone(),
                    session_string.clone(),
                    bridge_token.clone(),
                ),
                AccountSecret::BotApi { .. } => (None, None, None),
            };

            let url = format!("{}/sessions/{account_id}/start", bridge_url.trim_end_matches('/'));
            let payload_str = serde_json::to_string(&json!({
                "api_id": config.api_id,
                "api_hash": api_hash,
                "phone_number": phone_number,
                "auth_method": config.auth_method,
                "session_string": session_string,
            }))
            .unwrap_or_else(|_| "{}".to_owned());
            let mut req = self
                .http
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(payload_str);
            if let Some(tok) = bridge_token.as_deref().filter(|s| !s.is_empty()) {
                req = req.bearer_auth(tok);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(body_text) = resp.text().await
                        && let Ok(val) = serde_json::from_str::<Value>(&body_text)
                    {
                        let status = val["status"]
                            .as_str()
                            .unwrap_or("pairing")
                            .to_owned();
                        let qr = val["qr"].as_str().map(str::to_owned);
                        let qr_expires_ms = val["qr_expires_ms"].as_i64();
                        let username = val["username"].as_str().map(str::to_owned);
                        let user_id = val["user_id"].as_i64();
                        let last_error = val["error"].as_str().map(str::to_owned);
                        MtprotoStartOutcome {
                            status,
                            qr,
                            qr_expires_ms,
                            username,
                            user_id,
                            last_error,
                        }
                    } else {
                        MtprotoStartOutcome {
                            status: "error".into(),
                            qr: None,
                            qr_expires_ms: None,
                            username: None,
                            user_id: None,
                            last_error: Some("MTProto bridge returned unreadable JSON.".into()),
                        }
                    }
                }
                Ok(resp) => MtprotoStartOutcome {
                    status: "error".into(),
                    qr: None,
                    qr_expires_ms: None,
                    username: None,
                    user_id: None,
                    last_error: Some(format!("MTProto bridge returned HTTP {}.", resp.status())),
                },
                Err(err) => MtprotoStartOutcome {
                    status: "disconnected".into(),
                    qr: None,
                    qr_expires_ms: None,
                    username: None,
                    user_id: None,
                    last_error: Some(format!("Could not reach MTProto bridge: {err}")),
                },
            }
        } else {
            let status = if config.has_session {
                "disconnected"
            } else {
                "pairing"
            };
            MtprotoStartOutcome {
                status: status.into(),
                qr: None,
                qr_expires_ms: None,
                username: None,
                user_id: None,
                last_error: Some(MTPROTO_BRIDGE_HINT.to_owned()),
            }
        };
        self.set_live_state(
            account_id,
            LiveState {
                status: outcome.status.clone(),
                last_error: outcome.last_error.clone(),
                qr: outcome.qr.clone(),
                qr_expires_ms: outcome.qr_expires_ms,
            },
        );
        outcome
    }

    pub(crate) async fn mtproto_send_message(
        &self,
        account_id: &str,
        config: &MtprotoConfig,
        bridge_token: Option<&str>,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, SendError> {
        let Some(bridge_url) = config
            .bridge_url
            .clone()
            .or_else(Self::default_mtproto_bridge_url)
        else {
            return Err(SendError::NotSent(MTPROTO_BRIDGE_HINT.to_owned()));
        };
        let url = format!("{}/sessions/{account_id}/send", bridge_url.trim_end_matches('/'));
        let payload_str = serde_json::to_string(&json!({
            "chat_id": chat_id,
            "text": text,
            "reply_to": reply_to,
        }))
        .map_err(|_| SendError::NotSent("Could not serialize MTProto send payload.".to_owned()))?;
        let mut req = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload_str);
        if let Some(tok) = bridge_token.filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) if err.is_connect() => {
                return Err(SendError::NotSent(format!(
                    "Could not connect to MTProto bridge: {err}"
                )));
            }
            Err(err) => {
                return Err(SendError::Unconfirmed(format!(
                    "MTProto bridge send interrupted: {err}"
                )));
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status.is_client_error()
                && status != reqwest::StatusCode::REQUEST_TIMEOUT
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                return Err(SendError::NotSent(format!(
                    "MTProto bridge rejected send (HTTP {status}): {text}"
                )));
            }
            return Err(SendError::Unconfirmed(format!(
                "MTProto bridge returned ambiguous status (HTTP {status}): {text}"
            )));
        }
        let body_text = resp.text().await.map_err(|_| {
            SendError::Unconfirmed("MTProto bridge returned unreadable send receipt.".to_owned())
        })?;
        let val: Value = serde_json::from_str(&body_text).map_err(|_| {
            SendError::Unconfirmed("MTProto bridge returned unreadable send receipt.".to_owned())
        })?;
        val["message_id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| val["message_id"].as_i64().map(|n| n.to_string()))
            .ok_or_else(|| {
                SendError::Unconfirmed("MTProto bridge response missing message_id.".to_owned())
            })
    }

    pub(crate) async fn mtproto_logout_remote(
        &self,
        account_id: &str,
        config: &MtprotoConfig,
        bridge_token: Option<&str>,
    ) {
        let Some(bridge_url) = config
            .bridge_url
            .clone()
            .or_else(Self::default_mtproto_bridge_url)
        else {
            return;
        };
        let url = format!("{}/sessions/{account_id}/logout", bridge_url.trim_end_matches('/'));
        let mut req = self.http.post(&url);
        if let Some(tok) = bridge_token.filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let _ = req.send().await;
    }

    pub(crate) async fn send_message_for_account(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, SendError> {
        let (mode, vault_key, mtproto_json) = {
            let db = self.history.db().map_err(|_| {
                SendError::NotSent("Could not open workspace history.".to_owned())
            })?;
            let row: Option<(String, Option<String>, Option<String>, bool, String)> = db
                .query_row(
                    "SELECT mode, vault_token_key, mtproto_config_json, enabled, status
                     FROM telegram_accounts WHERE id = ?1",
                    [account_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(|_| SendError::NotSent("Could not read Telegram account.".to_owned()))?;
            let Some((mode, key, mtproto_json, enabled, status)) = row else {
                return Err(SendError::NotSent("Telegram account not found.".to_owned()));
            };
            if !enabled || status != "connected" {
                return Err(SendError::NotSent(
                    "Telegram account must be enabled and connected before sending.".to_owned(),
                ));
            }
            let key = key.ok_or_else(|| {
                SendError::NotSent("Telegram account has no stored credentials.".to_owned())
            })?;
            (mode, key, mtproto_json)
        };

        let secret = load_account_secret(&self.history, vault, &vault_key)
            .map_err(SendError::NotSent)?
            .ok_or_else(|| {
                SendError::NotSent("Telegram credentials not found in secure storage.".to_owned())
            })?;

        match (mode.as_str(), secret) {
            ("bot_api", AccountSecret::BotApi { token }) => {
                self.bot_api_send_message(&token, chat_id, text, reply_to)
                    .await
            }
            ("mtproto", AccountSecret::Mtproto { bridge_token, .. }) => {
                let config: MtprotoConfig = mtproto_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str(raw).ok())
                    .unwrap_or_default();
                self.mtproto_send_message(
                    account_id,
                    &config,
                    bridge_token.as_deref(),
                    chat_id,
                    text,
                    reply_to,
                )
                .await
            }
            _ => Err(SendError::NotSent(
                "Telegram credential type does not match account mode.".to_owned(),
            )),
        }
    }

    pub(crate) fn start_poller(self: &Arc<Self>, account_id: &str, vault: Option<Vault>) {
        self.stop_poller(account_id);
        let (tx, mut rx) = watch::channel(false);
        self.pollers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account_id.to_owned(), tx);
        let mgr = Arc::clone(self);
        let id = account_id.to_owned();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut backoff_secs = 2u64;
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    let poll_fut = mgr.sync_bot_api_once(&id, vault.as_ref(), LONG_POLL_TIMEOUT_SECS);
                    let res = tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() || *rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        res = poll_fut => res,
                    };
                    match res {
                        Ok(_) => {
                            backoff_secs = 2;
                        }
                        Err(err) => {
                            let changed = if let Ok(db) = mgr.history.db() {
                                db.execute(
                                    "UPDATE telegram_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1 AND enabled = 1",
                                    params![id, err, now()],
                                )
                                .unwrap_or(0)
                            } else {
                                0
                            };
                            if changed == 1 {
                                mgr.set_live_state(
                                    &id,
                                    LiveState {
                                        status: "error".into(),
                                        last_error: Some(err),
                                        qr: None,
                                        qr_expires_ms: None,
                                    },
                                );
                            }
                            let sleep = tokio::time::sleep(Duration::from_secs(backoff_secs));
                            tokio::select! {
                                _ = rx.changed() => {
                                    if *rx.borrow() { break; }
                                }
                                _ = sleep => {}
                            }
                            backoff_secs = (backoff_secs * 2).min(60);
                        }
                    }
                }
            });
        }
    }

    pub(crate) fn stop_poller(&self, account_id: &str) {
        if let Some(tx) = self
            .pollers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id)
        {
            let _ = tx.send(true);
        }
    }

    pub(crate) fn start_enabled_accounts(self: &Arc<Self>, vault: Option<Vault>) {
        let Ok(db) = self.history.db() else {
            return;
        };
        let Ok(mut stmt) = db.prepare(
            "SELECT id FROM telegram_accounts
             WHERE mode = 'bot_api' AND enabled = 1 AND status != 'disconnected'",
        ) else {
            return;
        };
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        for id in ids {
            self.start_poller(&id, vault.clone());
        }
    }
}
