//! Native LINE runtime:
//! - Encrypted credential storage (SwarmHub Vault when configured, or workspace-private
//!   AES-256-GCM keyfile fallback with atomic 0o600 publish; plaintext secrets are never stored in SQLite or logs).
//! - Official LINE Messaging API HTTP client (`GET /v2/bot/info`, `POST /v2/bot/message/push`,
//!   `POST /v2/bot/message/reply`) and constant-time HMAC-SHA256 `X-Line-Signature` webhook verification.
//! - Personal LINE Browser Box bridge client (`mode = 'browser_bridge'`) supporting QR/session pairing,
//!   status polling, serialized message sync, and outbound send dispatch.
//! - Inbound trigger emission (`triggers::fire_event` with `source = "line"`,
//!   dedupe `"line:<account_id>:<msg_id>"`) for enabled webhook triggers whose owning bot holds a
//!   read-capable LINE grant.

use crate::{
    bots,
    history::{History, now},
    triggers,
    vault::Vault,
};
use base64::Engine as _;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    hmac,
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

pub(crate) const DEFAULT_LINE_API_BASE: &str = "https://api.line.me";
const SECRETS_DIR_NAME: &str = "line-secrets";
const MASTER_KEY_FILE: &str = ".master.key";
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 20;
const BRIDGE_POLL_INTERVAL_SECS: u64 = 15;
const REPLY_TOKEN_PREFIX: &str = "reply_token:";

pub(crate) const BROWSER_BRIDGE_HINT: &str =
    "Official LINE Messaging API works natively with a channel access token and channel secret. Personal LINE accounts use the Browser Box bridge (configure a bridge URL or SWARMHUB_LINE_BRIDGE_URL) for live sync and sending.";

static MANAGERS: OnceLock<Mutex<HashMap<PathBuf, Arc<LineManager>>>> = OnceLock::new();

pub(crate) fn manager_for(history: &History) -> Arc<LineManager> {
    let key = history.file().to_path_buf();
    let registry = MANAGERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| {
            let base = std::env::var("SWARMHUB_LINE_API_BASE")
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_LINE_API_BASE.to_owned());
            LineManager::new(history.clone(), base)
        })
        .clone()
}

#[cfg(test)]
pub(crate) fn register_manager_for_test(history: &History, mgr: Arc<LineManager>) {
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
        return format!("ln{nanos:024x}");
    }
    let mut out = String::with_capacity(24);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn vault_key_for_account(account_id: &str) -> String {
    format!("line_account_{account_id}")
}

/// Encrypted secret payload stored in Vault or workspace-local AES-256-GCM file.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum AccountSecret {
    MessagingApi {
        channel_access_token: String,
        channel_secret: String,
    },
    BrowserBridge {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bridge_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token: Option<String>,
    },
}

/// Non-secret Browser Box bridge configuration persisted in `line_accounts.bridge_config_json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BridgeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_url: Option<String>,
    #[serde(default = "default_session_mode")]
    pub session_mode: String,
    #[serde(default)]
    pub has_session: bool,
}

fn default_session_mode() -> String {
    "browser_box".to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BotInfo {
    pub user_id: String,
    pub basic_id: Option<String>,
    pub display_name: String,
    pub chat_mode: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IngestMessage {
    pub id: String,
    pub chat_id: String,
    pub chat_type: String,
    pub chat_title: String,
    pub is_group: bool,
    pub sender_id: String,
    pub sender_name: String,
    pub from_me: bool,
    pub body: String,
    pub media_type: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub reply_token: Option<String>,
    pub timestamp_ms: i64,
    pub raw_json: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UpsertOutcome {
    pub stored: bool,
    pub inserted: bool,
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
    pub triggered_events: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BridgeStartOutcome {
    pub status: String,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
    pub display_name: Option<String>,
    pub bot_user_id: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WebhookBatch {
    pub destination: Option<String>,
    pub messages: Vec<IngestMessage>,
}

// ---------------------------------------------------------------------------
// Constant-time HMAC-SHA256 signature verification for LINE webhooks
// ---------------------------------------------------------------------------

/// Verifies LINE Messaging API `X-Line-Signature` header (`base64(HMAC-SHA256(channel_secret, body))`)
/// using `ring::hmac::verify` (constant-time).
pub(crate) fn verify_webhook_signature(
    channel_secret: &str,
    raw_body: &[u8],
    signature_header: &str,
) -> bool {
    let trimmed = signature_header.trim();
    if channel_secret.is_empty() || trimmed.is_empty() {
        return false;
    }
    let Ok(expected_tag) = base64::engine::general_purpose::STANDARD.decode(trimmed) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, channel_secret.as_bytes());
    hmac::verify(&key, raw_body, &expected_tag).is_ok()
}

/// Computes `X-Line-Signature` (base64 HMAC-SHA256) for tests and webhook verification fixtures.
#[cfg(test)]
pub(crate) fn compute_webhook_signature(channel_secret: &str, raw_body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, channel_secret.as_bytes());
    let tag = hmac::sign(&key, raw_body);
    base64::engine::general_purpose::STANDARD.encode(tag.as_ref())
}

// ---------------------------------------------------------------------------
// LINE Messaging API webhook event parser
// ---------------------------------------------------------------------------

pub(crate) fn parse_webhook_events(raw_body: &[u8]) -> Result<WebhookBatch, String> {
    let payload: Value = serde_json::from_slice(raw_body)
        .map_err(|_| "LINE webhook body must be valid JSON.".to_owned())?;
    let Some(obj) = payload.as_object() else {
        return Err("LINE webhook payload must be a JSON object.".to_owned());
    };
    let destination = obj
        .get("destination")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let events = obj
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| "LINE webhook payload missing 'events' array.".to_owned())?;

    let mut messages = Vec::new();
    for event in events {
        if let Some(msg) = parse_single_webhook_event(event) {
            messages.push(msg);
        }
    }
    Ok(WebhookBatch {
        destination,
        messages,
    })
}

fn parse_single_webhook_event(event: &Value) -> Option<IngestMessage> {
    if event.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let source = event.get("source")?;
    let source_type = source.get("type").and_then(Value::as_str).unwrap_or("user");
    let user_id = source
        .get("userId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (chat_id, chat_type, is_group) = match source_type {
        "group" => {
            let gid = source
                .get("groupId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            (gid.to_owned(), "group".to_owned(), true)
        }
        "room" => {
            let rid = source
                .get("roomId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            (rid.to_owned(), "room".to_owned(), true)
        }
        _ => {
            let uid = user_id?;
            (uid.to_owned(), "user".to_owned(), false)
        }
    };

    let msg = event.get("message")?;
    let msg_id = msg
        .get("id")
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .filter(|s| !s.trim().is_empty())?;
    let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("text");
    let (body, media_type) = match msg_type {
        "text" => (
            msg.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            None,
        ),
        "location" => {
            let title = msg
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| msg.get("address").and_then(Value::as_str))
                .unwrap_or("[location]");
            (title.to_owned(), Some("location".to_owned()))
        }
        "file" => {
            let fname = msg
                .get("fileName")
                .and_then(Value::as_str)
                .unwrap_or("[file]");
            (fname.to_owned(), Some("file".to_owned()))
        }
        other => (format!("[{other}]"), Some(other.to_owned())),
    };

    let reply_to_message_id = msg
        .get("quotedMessageId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let reply_token = event
        .get("replyToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let timestamp_ms = event
        .get("timestamp")
        .and_then(Value::as_i64)
        .filter(|t| *t > 0)
        .unwrap_or_else(now);
    let sender_id = user_id.unwrap_or(&chat_id).to_owned();
    let sender_name = source
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&sender_id)
        .to_owned();
    let chat_title = source
        .get("groupName")
        .or_else(|| source.get("title"))
        .or_else(|| source.get("displayName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&chat_id)
        .to_owned();

    Some(IngestMessage {
        id: msg_id,
        chat_id,
        chat_type,
        chat_title,
        is_group,
        sender_id,
        sender_name,
        from_me: false,
        body,
        media_type,
        reply_to_message_id,
        reply_token,
        timestamp_ms,
        raw_json: serde_json::to_string(event).ok(),
    })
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
        .map_err(|_| "Could not create private LINE secrets directory.".to_owned())?;
    let mode = fs::symlink_metadata(dir)
        .map_err(|_| "Could not inspect LINE secrets directory.".to_owned())?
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
                return Err("LINE local encryption key is corrupted.".to_owned());
            }
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            out
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut raw = [0u8; 32];
            SystemRandom::new()
                .fill(&mut raw)
                .map_err(|_| "Could not generate LINE encryption key.".to_owned())?;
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
                return Err("Could not create LINE local encryption key.".to_owned());
            }
            let link_res = fs::hard_link(&tmp, &key_path);
            let _ = fs::remove_file(&tmp);
            match link_res {
                Ok(()) => raw,
                Err(link_err) if link_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let bytes = fs::read(&key_path)
                        .map_err(|_| "Could not read LINE local encryption key.".to_owned())?;
                    if bytes.len() != 32 {
                        return Err("LINE local encryption key is corrupted.".to_owned());
                    }
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&bytes);
                    out
                }
                Err(_) => {
                    return Err("Could not publish LINE local encryption key.".to_owned());
                }
            }
        }
        Err(_) => {
            return Err("Could not read LINE local encryption key.".to_owned());
        }
    };
    let unbound = UnboundKey::new(&AES_256_GCM, &raw)
        .map_err(|_| "Could not initialize LINE AES-256-GCM key.".to_owned())?;
    Ok(LessSafeKey::new(unbound))
}

fn secret_file_path(history: &History, vault_key: &str) -> Result<PathBuf, String> {
    if vault_key.is_empty()
        || !vault_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("Invalid LINE secret key name.".to_owned());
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
        .map_err(|_| "Could not serialize LINE credentials.".to_owned())?;
    if let Some(vault) = vault {
        vault
            .put_connector(history, vault_key, serialized)
            .map_err(|_| "Could not save LINE credentials in Vault.".to_owned())?;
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
    .map_err(|_| "Could not encrypt LINE credentials.".to_owned())?;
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
            .map_err(|_| "Could not create LINE encrypted credential file.".to_owned())?;
        file.write_all(&out)
            .map_err(|_| "Could not write LINE encrypted credential file.".to_owned())?;
        let _ = file.sync_all();
    }
    fs::rename(&tmp, &path).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "Could not persist LINE encrypted credential file.".to_owned()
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
            .map_err(|_| "Could not read LINE credentials from Vault.".to_owned())?
    {
        let parsed: AccountSecret = serde_json::from_str(&raw)
            .map_err(|_| "Stored LINE Vault credentials are invalid.".to_owned())?;
        return Ok(Some(parsed));
    }
    let path = secret_file_path(history, vault_key)?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes =
        fs::read(&path).map_err(|_| "Could not read LINE encrypted credential file.".to_owned())?;
    if bytes.len() <= NONCE_LEN {
        return Err("Stored LINE credential file is truncated.".to_owned());
    }
    let dir = secrets_dir(history);
    let key = load_or_create_local_key(&dir)?;
    let nonce = Nonce::try_assume_unique_for_key(&bytes[..NONCE_LEN])
        .map_err(|_| "Invalid LINE encryption nonce.".to_owned())?;
    let mut ciphertext = bytes[NONCE_LEN..].to_vec();
    let plaintext = key
        .open_in_place(nonce, Aad::from(vault_key.as_bytes()), &mut ciphertext)
        .map_err(|_| "Could not decrypt LINE credentials.".to_owned())?;
    let parsed: AccountSecret = serde_json::from_slice(plaintext)
        .map_err(|_| "Decrypted LINE credentials are invalid JSON.".to_owned())?;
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
            .map_err(|_| "Could not delete LINE credentials from Vault.".to_owned())?;
    }
    if let Ok(path) = secret_file_path(history, vault_key)
        && path.exists()
    {
        fs::remove_file(&path)
            .map_err(|_| "Could not delete local LINE encrypted credentials.".to_owned())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SQLite ingestion & inbound trigger dispatch
// ---------------------------------------------------------------------------

pub(crate) fn upsert_message_row(
    db: &Connection,
    account_id: &str,
    msg: &IngestMessage,
    ingest_groups: bool,
) -> rusqlite::Result<UpsertOutcome> {
    if msg.is_group && !ingest_groups {
        return Ok(UpsertOutcome {
            stored: false,
            inserted: false,
        });
    }
    let already_exists: bool = db
        .query_row(
            "SELECT 1 FROM line_messages WHERE account_id = ?1 AND chat_id = ?2 AND id = ?3",
            params![account_id, msg.chat_id, msg.id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let unread_delta: i64 = if !msg.from_me && !already_exists { 1 } else { 0 };
    let reply_token_ms = msg.reply_token.as_ref().map(|_| msg.timestamp_ms);
    db.execute(
        "INSERT INTO line_chats
            (account_id, chat_id, chat_type, title, is_group, last_reply_token, last_reply_token_ms,
             last_message_ms, unread_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(account_id, chat_id) DO UPDATE SET
            chat_type = CASE WHEN excluded.chat_type != '' THEN excluded.chat_type ELSE line_chats.chat_type END,
            title = CASE
                WHEN excluded.title != '' AND excluded.title != excluded.chat_id THEN excluded.title
                WHEN line_chats.title = '' THEN excluded.title
                ELSE line_chats.title
            END,
            is_group = MAX(line_chats.is_group, excluded.is_group),
            last_reply_token = COALESCE(excluded.last_reply_token, line_chats.last_reply_token),
            last_reply_token_ms = COALESCE(excluded.last_reply_token_ms, line_chats.last_reply_token_ms),
            last_message_ms = MAX(COALESCE(line_chats.last_message_ms, 0), excluded.last_message_ms),
            unread_count = line_chats.unread_count + ?9",
        params![
            account_id,
            msg.chat_id,
            msg.chat_type,
            msg.chat_title,
            if msg.is_group { 1 } else { 0 },
            msg.reply_token,
            reply_token_ms,
            msg.timestamp_ms,
            unread_delta,
        ],
    )?;
    db.execute(
        "INSERT INTO line_messages
            (id, account_id, chat_id, sender_id, sender_name, from_me,
             body, media_type, reply_to_message_id, timestamp_ms, raw_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(account_id, chat_id, id) DO UPDATE SET
            body = excluded.body,
            sender_name = CASE WHEN excluded.sender_name != '' THEN excluded.sender_name ELSE line_messages.sender_name END,
            media_type = COALESCE(excluded.media_type, line_messages.media_type),
            raw_json = COALESCE(excluded.raw_json, line_messages.raw_json)",
        params![
            msg.id,
            account_id,
            msg.chat_id,
            msg.sender_id,
            msg.sender_name,
            if msg.from_me { 1 } else { 0 },
            msg.body,
            msg.media_type,
            msg.reply_to_message_id,
            msg.timestamp_ms,
            msg.raw_json,
        ],
    )?;
    Ok(UpsertOutcome {
        stored: true,
        inserted: !already_exists,
    })
}

/// Emits inbound LINE trigger events to enabled webhook triggers configured for `"line"`
/// (`accept_sources: ["line"]` or filter `source == "line"`) whose owning bot holds a
/// read-capable grant in `line_bot_grants` (respecting `allow_groups` and `chat_allowlist`).
pub(crate) fn fire_inbound_triggers(
    history: &History,
    account_id: &str,
    messages: &[IngestMessage],
) -> usize {
    if messages.is_empty() {
        return 0;
    }
    let mut fired = 0usize;
    let mut woke = false;
    let _ = bots::write(history, |ctx| {
        for msg in messages {
            if msg.from_me {
                continue;
            }
            let (count, did_wake) = forward_message_to_triggers(ctx, account_id, msg)?;
            fired += count;
            if did_wake {
                woke = true;
            }
        }
        Ok(())
    });
    if woke {
        bots::desk::kick();
    }
    fired
}

fn forward_message_to_triggers(
    ctx: &bots::Ctx<'_>,
    account_id: &str,
    msg: &IngestMessage,
) -> rusqlite::Result<(usize, bool)> {
    let all_triggers = triggers::list(ctx.db)?;
    if all_triggers.is_empty() {
        return Ok((0, false));
    }

    let chat_title: String = if !msg.chat_title.trim().is_empty() && msg.chat_title != msg.chat_id {
        msg.chat_title.clone()
    } else {
        ctx.db
            .query_row(
                "SELECT title FROM line_chats WHERE account_id = ?1 AND chat_id = ?2",
                params![account_id, msg.chat_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| msg.chat_id.clone())
    };

    let payload = json!({
        "source": "line",
        "quiet": true,
        "account_id": account_id,
        "message_id": msg.id,
        "chat_id": msg.chat_id,
        "chat_type": msg.chat_type,
        "chat_title": chat_title,
        "is_group": msg.is_group,
        "sender_id": msg.sender_id,
        "sender_name": msg.sender_name,
        "media_type": msg.media_type,
        "body": msg.body,
        "timestamp_ms": msg.timestamp_ms,
    });
    let preview: String = msg.body.chars().take(180).collect();
    let snippet = if preview.is_empty() {
        msg.media_type.as_deref().unwrap_or("[media]")
    } else {
        &preview
    };
    let summary = if msg.is_group {
        format!("LINE group \"{chat_title}\" — {}: {snippet}", msg.sender_name)
    } else {
        format!("LINE from {}: {snippet}", msg.sender_name)
    };
    let dedupe_key = format!("line:{account_id}:{}", msg.id);

    let mut fired = 0usize;
    let mut woke = false;
    for trigger in all_triggers {
        if !trigger.enabled || trigger.circuit_open || trigger.source_kind != "webhook" {
            continue;
        }
        let cfg = parse_webhook_config(&trigger.config);
        let explicitly_line = cfg
            .accept_sources
            .iter()
            .any(|s| s.trim().eq_ignore_ascii_case("line"))
            || cfg
                .filters
                .iter()
                .any(|f| f.field == "source" && f.equals.trim().eq_ignore_ascii_case("line"));
        if !explicitly_line || !triggers::webhooks::filters_match(&cfg.filters, &payload) {
            continue;
        }
        if !bot_may_read_trigger(
            ctx.db,
            account_id,
            &trigger.owner_bot,
            &trigger.owner_name,
            &msg.chat_id,
            msg.is_group,
        )? {
            continue;
        }
        if let Some((_, did_wake)) =
            triggers::fire_event(ctx, trigger.id, &dedupe_key, "normal", &summary, &payload)?
        {
            fired += 1;
            if did_wake {
                woke = true;
            }
        }
    }
    Ok((fired, woke))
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
    chat_id: &str,
    is_group: bool,
) -> rusqlite::Result<bool> {
    let grant: Option<(String, i64, Option<String>)> = db
        .query_row(
            "SELECT access, allow_groups, chat_allowlist FROM line_bot_grants
             WHERE account_id = ?1
               AND (lower(bot_name) = lower(?2) OR lower(bot_name) = lower(?3))
             ORDER BY (lower(bot_name) = lower(?2)) DESC, updated_ms DESC
             LIMIT 1",
            params![account_id, owner_bot_name, owner_bot_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((access, allow_groups, allowlist_raw)) = grant else {
        return Ok(false);
    };
    let can_read = matches!(
        access.as_str(),
        "read" | "read_only" | "read_draft" | "read_send"
    );
    if !can_read {
        return Ok(false);
    }
    if is_group && allow_groups == 0 {
        return Ok(false);
    }
    if let Some(raw) = allowlist_raw
        && let Ok(list) = serde_json::from_str::<Vec<String>>(&raw)
        && !list.is_empty()
        && !list.iter().any(|entry| entry.eq_ignore_ascii_case(chat_id))
    {
        return Ok(false);
    }
    Ok(true)
}

fn sanitize_api_error(raw: &str, secret: &str) -> String {
    if secret.is_empty() {
        return raw.to_owned();
    }
    raw.replace(secret, "[redacted]")
}

// ---------------------------------------------------------------------------
// LineManager: Messaging API client + Browser Box bridge client & poller
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct LineBotInfoResponse {
    #[serde(rename = "userId")]
    user_id: String,
    #[serde(rename = "basicId", default)]
    basic_id: Option<String>,
    #[serde(rename = "displayName", default)]
    display_name: String,
    #[serde(rename = "chatMode", default)]
    chat_mode: Option<String>,
}

#[derive(Deserialize)]
struct BridgeSyncMessage {
    id: String,
    chat_id: String,
    #[serde(default = "default_chat_type")]
    chat_type: String,
    #[serde(default)]
    chat_title: String,
    #[serde(default)]
    is_group: bool,
    #[serde(default)]
    sender_id: String,
    #[serde(default)]
    sender_name: String,
    #[serde(default)]
    from_me: bool,
    #[serde(default)]
    body: String,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    reply_to_message_id: Option<String>,
    #[serde(default)]
    timestamp_ms: Option<i64>,
}

fn default_chat_type() -> String {
    "user".to_owned()
}

pub(crate) struct LineManager {
    history: History,
    api_base: String,
    http: reqwest::Client,
    pollers: Mutex<HashMap<String, watch::Sender<bool>>>,
    sync_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    live: Mutex<HashMap<String, LiveState>>,
}

impl LineManager {
    pub(crate) fn new(history: History, api_base: impl Into<String>) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("reqwest client builds");
        Arc::new(Self {
            history,
            api_base: api_base.into().trim_end_matches('/').to_owned(),
            http,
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

    pub(crate) fn default_bridge_url() -> Option<String> {
        std::env::var("SWARMHUB_LINE_BRIDGE_URL")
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

    pub(crate) fn set_live_state(&self, account_id: &str, state: LiveState) {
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

    pub(crate) async fn messaging_api_bot_info(
        &self,
        channel_access_token: &str,
    ) -> Result<BotInfo, String> {
        let url = format!("{}/v2/bot/info", self.api_base);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(channel_access_token)
            .send()
            .await
            .map_err(|err| {
                format!(
                    "Could not reach LINE Messaging API: {}",
                    sanitize_api_error(&err.to_string(), channel_access_token)
                )
            })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|err| {
            format!(
                "Could not read LINE bot info response: {}",
                sanitize_api_error(&err.to_string(), channel_access_token)
            )
        })?;
        if !status.is_success() {
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["message"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(format!(
                "LINE Messaging API rejected channel access token: {}",
                sanitize_api_error(&detail, channel_access_token)
            ));
        }
        let parsed: LineBotInfoResponse = serde_json::from_str(&text)
            .map_err(|_| format!("LINE Messaging API returned unexpected response (HTTP {status})."))?;
        if parsed.user_id.trim().is_empty() {
            return Err("LINE bot info response missed userId.".to_owned());
        }
        Ok(BotInfo {
            user_id: parsed.user_id,
            basic_id: parsed.basic_id,
            display_name: parsed.display_name,
            chat_mode: parsed.chat_mode,
        })
    }

    pub(crate) async fn messaging_api_send_message(
        &self,
        channel_access_token: &str,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, SendError> {
        let explicit_reply_token = reply_to
            .and_then(|r| r.strip_prefix(REPLY_TOKEN_PREFIX))
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (url, payload) = if let Some(reply_token) = explicit_reply_token {
            (
                format!("{}/v2/bot/message/reply", self.api_base),
                json!({
                    "replyToken": reply_token,
                    "messages": [{ "type": "text", "text": text }],
                }),
            )
        } else {
            let mut msg = json!({
                "type": "text",
                "text": text,
            });
            if let Some(quote) = reply_to.map(str::trim).filter(|s| !s.is_empty()) {
                msg["quoteToken"] = Value::String(quote.to_owned());
            }
            (
                format!("{}/v2/bot/message/push", self.api_base),
                json!({
                    "to": chat_id,
                    "messages": [msg],
                }),
            )
        };

        let payload_str = serde_json::to_string(&payload).map_err(|_| {
            SendError::NotSent("Could not serialize LINE Messaging API payload.".to_owned())
        })?;
        let resp = match self
            .http
            .post(&url)
            .bearer_auth(channel_access_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload_str)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let msg = sanitize_api_error(&err.to_string(), channel_access_token);
                if err.is_connect() {
                    return Err(SendError::NotSent(format!(
                        "Could not connect to LINE Messaging API: {msg}"
                    )));
                }
                return Err(SendError::Unconfirmed(format!(
                    "LINE Messaging API send interrupted: {msg}"
                )));
            }
        };
        let status = resp.status();
        let request_id = resp
            .headers()
            .get("x-line-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let body = match resp.text().await {
            Ok(b) => b,
            Err(err) => {
                return Err(SendError::Unconfirmed(format!(
                    "Could not read LINE Messaging API response: {}",
                    sanitize_api_error(&err.to_string(), channel_access_token)
                )));
            }
        };
        if !status.is_success() {
            let detail = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["message"].as_str().map(str::to_owned))
                .unwrap_or_else(|| body.clone());
            let clean = sanitize_api_error(&detail, channel_access_token);
            if status.is_client_error()
                && status != reqwest::StatusCode::REQUEST_TIMEOUT
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                return Err(SendError::NotSent(format!(
                    "LINE Messaging API rejected send (HTTP {status}): {clean}"
                )));
            }
            return Err(SendError::Unconfirmed(format!(
                "LINE Messaging API returned ambiguous status (HTTP {status}): {clean}"
            )));
        }
        if let Ok(val) = serde_json::from_str::<Value>(&body)
            && let Some(id) = val
                .get("sentMessages")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            return Ok(id.to_owned());
        }
        if let Some(req_id) = request_id {
            return Ok(req_id);
        }
        Ok(format!("line_{}", random_hex_id()))
    }

    pub(crate) async fn bridge_start_session(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        secret: &AccountSecret,
    ) -> BridgeStartOutcome {
        let bridge_url = config
            .bridge_url
            .clone()
            .or_else(Self::default_bridge_url);
        let outcome = if let Some(bridge_url) = bridge_url {
            let (bridge_token, session_token) = match secret {
                AccountSecret::BrowserBridge {
                    bridge_token,
                    session_token,
                } => (bridge_token.clone(), session_token.clone()),
                AccountSecret::MessagingApi { .. } => (None, None),
            };
            let url = format!(
                "{}/sessions/{account_id}/start",
                bridge_url.trim_end_matches('/')
            );
            let payload_str = serde_json::to_string(&json!({
                "session_mode": config.session_mode,
                "session_token": session_token,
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
                        BridgeStartOutcome {
                            status: val["status"].as_str().unwrap_or("pairing").to_owned(),
                            qr: val["qr"].as_str().map(str::to_owned),
                            qr_expires_ms: val["qr_expires_ms"].as_i64(),
                            display_name: val["display_name"].as_str().map(str::to_owned),
                            bot_user_id: val["user_id"]
                                .as_str()
                                .or_else(|| val["bot_user_id"].as_str())
                                .map(str::to_owned),
                            last_error: val["error"].as_str().map(str::to_owned),
                        }
                    } else {
                        BridgeStartOutcome {
                            status: "error".into(),
                            qr: None,
                            qr_expires_ms: None,
                            display_name: None,
                            bot_user_id: None,
                            last_error: Some("LINE bridge returned unreadable JSON.".into()),
                        }
                    }
                }
                Ok(resp) => BridgeStartOutcome {
                    status: "error".into(),
                    qr: None,
                    qr_expires_ms: None,
                    display_name: None,
                    bot_user_id: None,
                    last_error: Some(format!("LINE bridge returned HTTP {}.", resp.status())),
                },
                Err(err) => BridgeStartOutcome {
                    status: "disconnected".into(),
                    qr: None,
                    qr_expires_ms: None,
                    display_name: None,
                    bot_user_id: None,
                    last_error: Some(format!("Could not reach LINE bridge: {err}")),
                },
            }
        } else {
            BridgeStartOutcome {
                status: if config.has_session {
                    "disconnected".into()
                } else {
                    "pairing".into()
                },
                qr: None,
                qr_expires_ms: None,
                display_name: None,
                bot_user_id: None,
                last_error: Some(BROWSER_BRIDGE_HINT.to_owned()),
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

    pub(crate) async fn bridge_status(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
    ) -> Result<BridgeStartOutcome, String> {
        let Some(bridge_url) = config
            .bridge_url
            .clone()
            .or_else(Self::default_bridge_url)
        else {
            return Err(BROWSER_BRIDGE_HINT.to_owned());
        };
        let url = format!(
            "{}/sessions/{account_id}/status",
            bridge_url.trim_end_matches('/')
        );
        let mut req = self.http.get(&url);
        if let Some(tok) = bridge_token.filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("Could not reach LINE bridge: {err}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("Could not read LINE bridge status: {err}"))?;
        if !status.is_success() {
            return Err(format!("LINE bridge status returned HTTP {status}."));
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|_| "LINE bridge status returned unreadable JSON.".to_owned())?;
        let mut outcome = BridgeStartOutcome {
            status: val["status"].as_str().unwrap_or("disconnected").to_owned(),
            qr: val["qr"].as_str().map(str::to_owned),
            qr_expires_ms: val["qr_expires_ms"].as_i64(),
            display_name: val["display_name"].as_str().map(str::to_owned),
            bot_user_id: val["user_id"]
                .as_str()
                .or_else(|| val["bot_user_id"].as_str())
                .map(str::to_owned),
            last_error: val["error"].as_str().map(str::to_owned),
        };
        if outcome.status == "pairing" {
            if let Some(prev) = self.live_state(account_id).filter(|p| p.status == "pairing") {
                if outcome.qr.is_none() {
                    outcome.qr = prev.qr;
                }
                if outcome.qr_expires_ms.is_none() {
                    outcome.qr_expires_ms = prev.qr_expires_ms;
                }
            }
        } else {
            outcome.qr = None;
            outcome.qr_expires_ms = None;
        }
        self.set_live_state(
            account_id,
            LiveState {
                status: outcome.status.clone(),
                last_error: outcome.last_error.clone(),
                qr: outcome.qr.clone(),
                qr_expires_ms: outcome.qr_expires_ms,
            },
        );
        Ok(outcome)
    }

    pub(crate) async fn sync_bridge_once(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
    ) -> Result<SyncOutcome, String> {
        let sync_lock = self.sync_lock_for(account_id);
        let _sync_guard = sync_lock.lock().await;

        let (vault_key, bridge_json, ingest_groups) = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let row: Option<(String, Option<String>, Option<String>, bool, bool)> = db
                .query_row(
                    "SELECT mode, vault_token_key, bridge_config_json, ingest_groups, enabled
                     FROM line_accounts WHERE id = ?1",
                    [account_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get::<_, i64>(4)? != 0,
                        ))
                    },
                )
                .optional()
                .map_err(|_| "Could not load LINE account.".to_owned())?;
            let Some((mode, key, bridge_json, ingest_groups, enabled)) = row else {
                return Err("LINE account not found.".to_owned());
            };
            if mode != "browser_bridge" {
                return Err("Bridge sync is only available for Browser Box bridge accounts.".to_owned());
            }
            if !enabled {
                return Err("LINE account is disconnected. Connect it before syncing.".to_owned());
            }
            (key, bridge_json, ingest_groups)
        };

        let config: BridgeConfig = bridge_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let Some(bridge_url) = config
            .bridge_url
            .clone()
            .or_else(Self::default_bridge_url)
        else {
            return Err(BROWSER_BRIDGE_HINT.to_owned());
        };
        let bridge_token = if let Some(ref key) = vault_key {
            load_account_secret(&self.history, vault, key)?
                .and_then(|sec| match sec {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    AccountSecret::MessagingApi { .. } => None,
                })
        } else {
            None
        };

        let url = format!(
            "{}/sessions/{account_id}/sync",
            bridge_url.trim_end_matches('/')
        );
        let mut req = self.http.post(&url);
        if let Some(tok) = bridge_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("Could not reach LINE bridge for sync: {err}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("Could not read LINE bridge sync response: {err}"))?;
        if !status.is_success() {
            return Err(format!("LINE bridge sync returned HTTP {status}."));
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|_| "LINE bridge sync returned unreadable JSON.".to_owned())?;
        let raw_messages = val
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut parsed_messages = Vec::with_capacity(raw_messages.len());
        let ts = now();
        for item in raw_messages {
            let Ok(m) = serde_json::from_value::<BridgeSyncMessage>(item.clone()) else {
                continue;
            };
            if m.id.trim().is_empty() || m.chat_id.trim().is_empty() {
                continue;
            }
            let is_group = m.is_group || matches!(m.chat_type.as_str(), "group" | "room");
            parsed_messages.push(IngestMessage {
                id: m.id,
                chat_id: m.chat_id.clone(),
                chat_type: m.chat_type,
                chat_title: if m.chat_title.trim().is_empty() {
                    m.chat_id.clone()
                } else {
                    m.chat_title
                },
                is_group,
                sender_id: if m.sender_id.trim().is_empty() {
                    m.chat_id
                } else {
                    m.sender_id
                },
                sender_name: m.sender_name,
                from_me: m.from_me,
                body: m.body,
                media_type: m.media_type,
                reply_to_message_id: m.reply_to_message_id,
                reply_token: None,
                timestamp_ms: m.timestamp_ms.unwrap_or(ts),
                raw_json: serde_json::to_string(&item).ok(),
            });
        }

        let mut synced_messages = 0usize;
        let mut newly_inserted = Vec::new();
        let changed = {
            let mut db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let tx = db
                .transaction()
                .map_err(|_| "Could not start LINE sync transaction.".to_owned())?;
            let still_enabled: bool = tx
                .query_row(
                    "SELECT enabled FROM line_accounts WHERE id = ?1",
                    [account_id],
                    |r| Ok(r.get::<_, i64>(0)? != 0),
                )
                .optional()
                .map_err(|_| "Could not verify LINE account state.".to_owned())?
                .unwrap_or(false);
            if !still_enabled {
                return Ok(SyncOutcome {
                    synced_messages: 0,
                    triggered_events: 0,
                });
            }
            for msg in parsed_messages {
                let outcome = upsert_message_row(&tx, account_id, &msg, ingest_groups)
                    .map_err(|_| "Could not persist LINE message.".to_owned())?;
                if outcome.stored {
                    synced_messages += 1;
                }
                if outcome.inserted && !msg.from_me {
                    newly_inserted.push(msg);
                }
            }
            let changed = tx
                .execute(
                    "UPDATE line_accounts
                     SET last_sync_ms = ?2, last_connected_ms = ?2,
                         status = 'connected', last_error = NULL, updated_ms = ?2
                     WHERE id = ?1 AND enabled = 1",
                    params![account_id, ts],
                )
                .map_err(|_| "Could not update LINE sync timestamp.".to_owned())?;
            if changed == 1 {
                tx.commit()
                    .map_err(|_| "Could not commit LINE sync transaction.".to_owned())?;
            }
            changed
        };

        let mut triggered_events = 0usize;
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
            if !newly_inserted.is_empty() {
                triggered_events =
                    fire_inbound_triggers(&self.history, account_id, &newly_inserted);
            }
        }
        Ok(SyncOutcome {
            synced_messages: if changed == 1 { synced_messages } else { 0 },
            triggered_events,
        })
    }

    pub(crate) async fn bridge_send_message(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, SendError> {
        let Some(bridge_url) = config
            .bridge_url
            .clone()
            .or_else(Self::default_bridge_url)
        else {
            return Err(SendError::NotSent(BROWSER_BRIDGE_HINT.to_owned()));
        };
        let url = format!(
            "{}/sessions/{account_id}/send",
            bridge_url.trim_end_matches('/')
        );
        let payload_str = serde_json::to_string(&json!({
            "chat_id": chat_id,
            "text": text,
            "reply_to": reply_to,
        }))
        .map_err(|_| SendError::NotSent("Could not serialize LINE bridge send payload.".to_owned()))?;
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
                    "Could not connect to LINE bridge: {err}"
                )));
            }
            Err(err) => {
                return Err(SendError::Unconfirmed(format!(
                    "LINE bridge send interrupted: {err}"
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
                    "LINE bridge rejected send (HTTP {status}): {text}"
                )));
            }
            return Err(SendError::Unconfirmed(format!(
                "LINE bridge returned ambiguous status (HTTP {status}): {text}"
            )));
        }
        let body_text = resp.text().await.map_err(|_| {
            SendError::Unconfirmed("LINE bridge returned unreadable send receipt.".to_owned())
        })?;
        let val: Value = serde_json::from_str(&body_text).map_err(|_| {
            SendError::Unconfirmed("LINE bridge returned unreadable send receipt.".to_owned())
        })?;
        val["message_id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| val["message_id"].as_i64().map(|n| n.to_string()))
            .ok_or_else(|| {
                SendError::Unconfirmed("LINE bridge response missing message_id.".to_owned())
            })
    }

    pub(crate) async fn bridge_logout_remote(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
    ) {
        let Some(bridge_url) = config
            .bridge_url
            .clone()
            .or_else(Self::default_bridge_url)
        else {
            return;
        };
        let url = format!(
            "{}/sessions/{account_id}/logout",
            bridge_url.trim_end_matches('/')
        );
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
        let (mode, vault_key, bridge_json) = {
            let db = self.history.db().map_err(|_| {
                SendError::NotSent("Could not open workspace history.".to_owned())
            })?;
            let row: Option<(String, Option<String>, Option<String>, bool, String)> = db
                .query_row(
                    "SELECT mode, vault_token_key, bridge_config_json, enabled, status
                     FROM line_accounts WHERE id = ?1",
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
                .map_err(|_| SendError::NotSent("Could not read LINE account.".to_owned()))?;
            let Some((mode, key, bridge_json, enabled, status)) = row else {
                return Err(SendError::NotSent("LINE account not found.".to_owned()));
            };
            if !enabled || status != "connected" {
                return Err(SendError::NotSent(
                    "LINE account must be enabled and connected before sending.".to_owned(),
                ));
            }
            let key = key.ok_or_else(|| {
                SendError::NotSent("LINE account has no stored credentials.".to_owned())
            })?;
            (mode, key, bridge_json)
        };

        let secret = load_account_secret(&self.history, vault, &vault_key)
            .map_err(SendError::NotSent)?
            .ok_or_else(|| {
                SendError::NotSent("LINE credentials not found in secure storage.".to_owned())
            })?;

        match (mode.as_str(), secret) {
            (
                "messaging_api",
                AccountSecret::MessagingApi {
                    channel_access_token,
                    ..
                },
            ) => {
                self.messaging_api_send_message(&channel_access_token, chat_id, text, reply_to)
                    .await
            }
            (
                "browser_bridge",
                AccountSecret::BrowserBridge { bridge_token, .. },
            ) => {
                let config: BridgeConfig = bridge_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str(raw).ok())
                    .unwrap_or_default();
                self.bridge_send_message(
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
                "LINE credential type does not match account mode.".to_owned(),
            )),
        }
    }

    pub(crate) async fn poll_bridge_once(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
    ) -> Result<bool, String> {
        let row: Option<(String, String, bool, Option<String>, Option<String>)> = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            db.query_row(
                "SELECT mode, status, enabled, vault_token_key, bridge_config_json
                 FROM line_accounts WHERE id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get::<_, i64>(2)? != 0,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| "Could not load LINE account.".to_owned())?
        };
        let Some((mode, db_status, enabled, vault_key, bridge_json)) = row else {
            return Ok(false);
        };
        if !enabled || mode != "browser_bridge" {
            return Ok(false);
        }

        let prev_live = self.live_state(account_id);
        let live_status = prev_live
            .as_ref()
            .map(|s| s.status.as_str())
            .unwrap_or(db_status.as_str());
        let is_pairing = db_status == "pairing" || live_status == "pairing";

        if !is_pairing && db_status == "connected" && live_status == "connected" {
            match self.sync_bridge_once(account_id, vault).await {
                Ok(_) => return Ok(true),
                Err(err) => {
                    let changed = if let Ok(db) = self.history.db() {
                        db.execute(
                            "UPDATE line_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1 AND enabled = 1",
                            params![account_id, err, now()],
                        )
                        .unwrap_or(0)
                    } else {
                        0
                    };
                    if changed == 1 {
                        self.set_live_state(
                            account_id,
                            LiveState {
                                status: "error".into(),
                                last_error: Some(err.clone()),
                                qr: None,
                                qr_expires_ms: None,
                            },
                        );
                    }
                    return Err(err);
                }
            }
        }

        let config: BridgeConfig = bridge_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let bridge_token = if let Some(ref key) = vault_key {
            load_account_secret(&self.history, vault, key)?
                .and_then(|sec| match sec {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    AccountSecret::MessagingApi { .. } => None,
                })
        } else {
            None
        };

        match self
            .bridge_status(account_id, &config, bridge_token.as_deref())
            .await
        {
            Ok(outcome) => {
                let ts = now();
                let changed = if let Ok(db) = self.history.db() {
                    db.execute(
                        "UPDATE line_accounts
                         SET status = ?2,
                             display_name = COALESCE(?3, display_name),
                             bot_user_id = COALESCE(?4, bot_user_id),
                             last_connected_ms = CASE WHEN ?2 = 'connected' THEN ?5 ELSE last_connected_ms END,
                             last_error = ?6,
                             updated_ms = ?5
                         WHERE id = ?1 AND enabled = 1",
                        params![
                            account_id,
                            outcome.status,
                            outcome.display_name,
                            outcome.bot_user_id,
                            ts,
                            outcome.last_error,
                        ],
                    )
                    .unwrap_or(0)
                } else {
                    0
                };
                if changed == 0 {
                    self.clear_live_state(account_id);
                    return Ok(false);
                }
                self.history.notify_changed();
                Ok(true)
            }
            Err(err) => {
                let changed = if let Ok(db) = self.history.db() {
                    db.execute(
                        "UPDATE line_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1 AND enabled = 1",
                        params![account_id, err, now()],
                    )
                    .unwrap_or(0)
                } else {
                    0
                };
                if changed == 1 {
                    if is_pairing {
                        let (qr, qr_expires_ms) = prev_live
                            .as_ref()
                            .map(|p| (p.qr.clone(), p.qr_expires_ms))
                            .unwrap_or((None, None));
                        self.set_live_state(
                            account_id,
                            LiveState {
                                status: "pairing".into(),
                                last_error: Some(err.clone()),
                                qr,
                                qr_expires_ms,
                            },
                        );
                    } else {
                        self.set_live_state(
                            account_id,
                            LiveState {
                                status: "error".into(),
                                last_error: Some(err.clone()),
                                qr: None,
                                qr_expires_ms: None,
                            },
                        );
                    }
                }
                Err(err)
            }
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
                let mut backoff_secs = BRIDGE_POLL_INTERVAL_SECS;
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    let poll_fut = mgr.poll_bridge_once(&id, vault.as_ref());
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
                        Ok(false) => break,
                        Ok(true) => {
                            backoff_secs = BRIDGE_POLL_INTERVAL_SECS;
                        }
                        Err(_) => {
                            backoff_secs = (backoff_secs * 2).min(120);
                        }
                    }
                    let sleep = tokio::time::sleep(Duration::from_secs(backoff_secs));
                    tokio::select! {
                        _ = rx.changed() => {
                            if *rx.borrow() { break; }
                        }
                        _ = sleep => {}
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
            "SELECT id, bridge_config_json FROM line_accounts
             WHERE mode = 'browser_bridge' AND enabled = 1 AND status != 'disconnected'",
        ) else {
            return;
        };
        let rows: Vec<(String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        for (id, bridge_json) in rows {
            let cfg: BridgeConfig = bridge_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            if cfg.bridge_url.is_some() || Self::default_bridge_url().is_some() {
                self.start_poller(&id, vault.clone());
            }
        }
    }
}
