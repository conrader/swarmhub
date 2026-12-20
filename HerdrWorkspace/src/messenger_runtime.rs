//! Native Facebook Messenger runtime:
//! - Encrypted credential storage (SwarmHub Vault when configured, or workspace-private
//!   AES-256-GCM keyfile fallback in `messenger-secrets/` with atomic 0o600 publish via hard_link;
//!   plaintext secrets are never stored in SQLite or logs).
//! - Personal Facebook Messenger Browser Box CDP bridge client (`mode = 'browser_bridge'`)
//!   managing `https://www.facebook.com/messages/` via the built-in loopback bridge (or an
//!   optional custom Bridge URL / `SWARMHUB_MESSENGER_BRIDGE_URL`) with gentle 15–30s polling,
//!   serialized sync, clean `needs_login`/`needs_pin`/`connected` detection, and outbound sending.
//! - Optional Meta Page Messaging API support (`mode = 'page_api'`) for Facebook Pages.
//! - Inbound trigger emission (`triggers::fire_event` with `source = "messenger"`,
//!   dedupe `"messenger:<account_id>:<msg_id>"`) for enabled webhook triggers whose owning bot
//!   holds a read-capable Messenger grant.

use crate::{
    bots, browser_box,
    history::{History, now},
    messenger_bridge::{BuiltInMessengerBridge, MessengerBridgeConfig, delete_persisted_session},
    triggers,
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
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{OnceCell, watch};

pub(crate) const DEFAULT_GRAPH_API_BASE: &str = "https://graph.facebook.com/v21.0";
const SECRETS_DIR_NAME: &str = "messenger-secrets";
const MASTER_KEY_FILE: &str = ".master.key";
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 25;
pub(crate) const MIN_BRIDGE_POLL_INTERVAL_SECS: u64 = 15;
pub(crate) const DEFAULT_BRIDGE_POLL_INTERVAL_SECS: u64 = 20;
pub(crate) const MAX_BRIDGE_POLL_INTERVAL_SECS: u64 = 30;
const BRIDGE_AUTH_WAIT_POLL_INTERVAL_SECS: u64 = 5;

pub(crate) const BROWSER_BRIDGE_HINT: &str =
    "Personal Facebook Messenger connects through the built-in local Browser Box CDP bridge (or an optional custom Bridge URL / SWARMHUB_MESSENGER_BRIDGE_URL). Sign in to Facebook and enter your Secure Storage PIN once via Browser Box 'Take Control' — SwarmHub never stores your Facebook password.";

static MANAGERS: OnceLock<Mutex<HashMap<PathBuf, Arc<MessengerManager>>>> = OnceLock::new();

pub(crate) fn manager_for(history: &History) -> Arc<MessengerManager> {
    let key = history.file().to_path_buf();
    let registry = MANAGERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| {
            let graph_base = std::env::var("SWARMHUB_MESSENGER_GRAPH_API_BASE")
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_GRAPH_API_BASE.to_owned());
            MessengerManager::new(history.clone(), graph_base)
        })
        .clone()
}

pub(crate) fn random_hex_id() -> String {
    let mut bytes = [0u8; 12];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return format!("fb{nanos:024x}");
    }
    let mut out = String::with_capacity(24);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn vault_key_for_account(account_id: &str) -> String {
    format!("messenger_account_{account_id}")
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    diff == 0
}

/// Encrypted secret payload stored in Vault or workspace-local AES-256-GCM file.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum AccountSecret {
    BrowserBridge {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bridge_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token: Option<String>,
    },
    PageApi {
        page_access_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_secret: Option<String>,
    },
}

/// Non-secret Browser Box bridge configuration persisted in `messenger_accounts.bridge_config_json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BridgeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_bot_id: Option<String>,
    #[serde(default = "default_session_mode")]
    pub session_mode: String,
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    #[serde(default)]
    pub has_session: bool,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            bridge_url: None,
            cdp_url: None,
            browser_bot_id: None,
            session_mode: default_session_mode(),
            poll_interval_secs: default_poll_interval_secs(),
            has_session: false,
        }
    }
}

impl BridgeConfig {
    pub(crate) fn effective_poll_interval_secs(&self) -> u64 {
        self.poll_interval_secs
            .clamp(MIN_BRIDGE_POLL_INTERVAL_SECS, MAX_BRIDGE_POLL_INTERVAL_SECS)
    }
}

fn default_session_mode() -> String {
    "browser_box".to_owned()
}

fn default_poll_interval_secs() -> u64 {
    DEFAULT_BRIDGE_POLL_INTERVAL_SECS
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IngestChat {
    pub chat_id: String,
    pub chat_type: String,
    pub title: String,
    pub is_group: bool,
    pub unread_count: i64,
    pub timestamp_ms: i64,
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
    pub needs_take_control: bool,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyncOutcome {
    pub synced_chats: usize,
    pub synced_messages: usize,
    pub triggered_events: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BridgeStatusOutcome {
    pub status: String,
    pub display_name: Option<String>,
    pub account_handle: Option<String>,
    pub needs_take_control: bool,
    pub message: Option<String>,
    pub last_error: Option<String>,
}

// ---------------------------------------------------------------------------
// Encrypted local secret store (Vault primary, AES-256-GCM keyfile fallback)
// ---------------------------------------------------------------------------

pub(crate) fn secrets_dir(history: &History) -> PathBuf {
    history
        .file()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(SECRETS_DIR_NAME)
}

fn workspace_data_dir(history: &History) -> PathBuf {
    history
        .file()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn ensure_secrets_dir(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|_| "Could not create Messenger secrets directory.".to_owned())?;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

pub(crate) fn load_or_create_local_key(dir: &Path) -> Result<LessSafeKey, String> {
    ensure_secrets_dir(dir)?;
    let key_path = dir.join(MASTER_KEY_FILE);
    let raw: [u8; 32] = match fs::read(&key_path) {
        Ok(bytes) => {
            if bytes.len() != 32 {
                return Err("Messenger local encryption key is corrupted.".to_owned());
            }
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            out
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut raw = [0u8; 32];
            SystemRandom::new()
                .fill(&mut raw)
                .map_err(|_| "Could not generate Messenger encryption key.".to_owned())?;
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
                return Err("Could not create Messenger local encryption key.".to_owned());
            }
            let link_res = fs::hard_link(&tmp, &key_path);
            let _ = fs::remove_file(&tmp);
            match link_res {
                Ok(()) => raw,
                Err(link_err) if link_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let bytes = fs::read(&key_path)
                        .map_err(|_| "Could not read Messenger local encryption key.".to_owned())?;
                    if bytes.len() != 32 {
                        return Err("Messenger local encryption key is corrupted.".to_owned());
                    }
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&bytes);
                    out
                }
                Err(_) => {
                    return Err("Could not publish Messenger local encryption key.".to_owned());
                }
            }
        }
        Err(_) => {
            return Err("Could not read Messenger local encryption key.".to_owned());
        }
    };
    let unbound = UnboundKey::new(&AES_256_GCM, &raw)
        .map_err(|_| "Could not initialize Messenger AES-256-GCM key.".to_owned())?;
    Ok(LessSafeKey::new(unbound))
}

fn secret_file_path(history: &History, vault_key: &str) -> Result<PathBuf, String> {
    if vault_key.is_empty()
        || !vault_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("Invalid Messenger secret key name.".to_owned());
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
        .map_err(|_| "Could not serialize Messenger credentials.".to_owned())?;
    if let Some(vault) = vault {
        vault
            .put_connector(history, vault_key, serialized)
            .map_err(|_| "Could not save Messenger credentials in Vault.".to_owned())?;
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
    .map_err(|_| "Could not encrypt Messenger credentials.".to_owned())?;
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
            .map_err(|_| "Could not create Messenger encrypted credential file.".to_owned())?;
        file.write_all(&out)
            .map_err(|_| "Could not write Messenger encrypted credential file.".to_owned())?;
        let _ = file.sync_all();
    }
    fs::rename(&tmp, &path).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "Could not persist Messenger encrypted credential file.".to_owned()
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
            .map_err(|_| "Could not read Messenger credentials from Vault.".to_owned())?
    {
        let parsed: AccountSecret = serde_json::from_str(&raw)
            .map_err(|_| "Stored Messenger Vault credentials are invalid.".to_owned())?;
        return Ok(Some(parsed));
    }
    let path = secret_file_path(history, vault_key)?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path)
        .map_err(|_| "Could not read Messenger encrypted credential file.".to_owned())?;
    if bytes.len() <= NONCE_LEN {
        return Err("Stored Messenger credential file is truncated.".to_owned());
    }
    let dir = secrets_dir(history);
    let key = load_or_create_local_key(&dir)?;
    let nonce = Nonce::try_assume_unique_for_key(&bytes[..NONCE_LEN])
        .map_err(|_| "Invalid Messenger encryption nonce.".to_owned())?;
    let mut ciphertext = bytes[NONCE_LEN..].to_vec();
    let plaintext = key
        .open_in_place(nonce, Aad::from(vault_key.as_bytes()), &mut ciphertext)
        .map_err(|_| "Could not decrypt Messenger credentials.".to_owned())?;
    let parsed: AccountSecret = serde_json::from_slice(plaintext)
        .map_err(|_| "Decrypted Messenger credentials are invalid JSON.".to_owned())?;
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
            .map_err(|_| "Could not delete Messenger credentials from Vault.".to_owned())?;
    }
    if let Ok(path) = secret_file_path(history, vault_key)
        && path.exists()
    {
        fs::remove_file(&path)
            .map_err(|_| "Could not delete local Messenger encrypted credentials.".to_owned())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SQLite ingestion & inbound trigger dispatch
// ---------------------------------------------------------------------------

pub(crate) fn upsert_chat_row(
    db: &Connection,
    account_id: &str,
    chat: &IngestChat,
    ingest_groups: bool,
) -> rusqlite::Result<bool> {
    if chat.is_group && !ingest_groups {
        return Ok(false);
    }
    db.execute(
        "INSERT INTO messenger_chats
            (account_id, chat_id, chat_type, title, is_group, last_message_ms, unread_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(account_id, chat_id) DO UPDATE SET
            chat_type = CASE WHEN excluded.chat_type != '' THEN excluded.chat_type ELSE messenger_chats.chat_type END,
            title = CASE
                WHEN excluded.title != '' AND excluded.title != excluded.chat_id THEN excluded.title
                WHEN messenger_chats.title = '' THEN excluded.title
                ELSE messenger_chats.title
            END,
            is_group = MAX(messenger_chats.is_group, excluded.is_group),
            last_message_ms = MAX(COALESCE(messenger_chats.last_message_ms, 0), excluded.last_message_ms),
            unread_count = MAX(messenger_chats.unread_count, excluded.unread_count)",
        params![
            account_id,
            chat.chat_id,
            chat.chat_type,
            chat.title,
            if chat.is_group { 1 } else { 0 },
            chat.timestamp_ms,
            chat.unread_count.max(0),
        ],
    )?;
    Ok(true)
}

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
            "SELECT 1 FROM messenger_messages WHERE account_id = ?1 AND chat_id = ?2 AND id = ?3",
            params![account_id, msg.chat_id, msg.id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let unread_delta: i64 = if !msg.from_me && !already_exists { 1 } else { 0 };
    let inbound_ts: Option<i64> = if !msg.from_me {
        Some(msg.timestamp_ms)
    } else {
        None
    };
    db.execute(
        "INSERT INTO messenger_chats
            (account_id, chat_id, chat_type, title, is_group, last_message_ms, last_inbound_ms, unread_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(account_id, chat_id) DO UPDATE SET
            chat_type = CASE WHEN excluded.chat_type != '' THEN excluded.chat_type ELSE messenger_chats.chat_type END,
            title = CASE
                WHEN excluded.title != '' AND excluded.title != excluded.chat_id THEN excluded.title
                WHEN messenger_chats.title = '' THEN excluded.title
                ELSE messenger_chats.title
            END,
            is_group = MAX(messenger_chats.is_group, excluded.is_group),
            last_message_ms = MAX(COALESCE(messenger_chats.last_message_ms, 0), excluded.last_message_ms),
            last_inbound_ms = CASE
                WHEN excluded.last_inbound_ms IS NOT NULL
                    THEN MAX(COALESCE(messenger_chats.last_inbound_ms, 0), excluded.last_inbound_ms)
                ELSE messenger_chats.last_inbound_ms
            END,
            unread_count = messenger_chats.unread_count + ?8",
        params![
            account_id,
            msg.chat_id,
            msg.chat_type,
            msg.chat_title,
            if msg.is_group { 1 } else { 0 },
            msg.timestamp_ms,
            inbound_ts,
            unread_delta,
        ],
    )?;
    db.execute(
        "INSERT INTO messenger_messages
            (id, account_id, chat_id, sender_id, sender_name, from_me,
             body, media_type, reply_to_message_id, timestamp_ms, raw_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(account_id, chat_id, id) DO UPDATE SET
            body = excluded.body,
            sender_name = CASE WHEN excluded.sender_name != '' THEN excluded.sender_name ELSE messenger_messages.sender_name END,
            media_type = COALESCE(excluded.media_type, messenger_messages.media_type),
            raw_json = COALESCE(excluded.raw_json, messenger_messages.raw_json)",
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

/// Emits inbound Messenger trigger events to enabled webhook triggers configured for `"messenger"`
/// (`accept_sources: ["messenger"]` or filter `source == "messenger"`) whose owning bot holds a
/// read-capable grant in `messenger_bot_grants` (respecting `allow_groups` and `chat_allowlist`).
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
                "SELECT title FROM messenger_chats WHERE account_id = ?1 AND chat_id = ?2",
                params![account_id, msg.chat_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| msg.chat_id.clone())
    };

    let payload = json!({
        "source": "messenger",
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
        format!(
            "Messenger group \"{chat_title}\" — {}: {snippet}",
            msg.sender_name
        )
    } else {
        format!("Messenger from {}: {snippet}", msg.sender_name)
    };
    let dedupe_key = format!("messenger:{account_id}:{}", msg.id);

    let mut fired = 0usize;
    let mut woke = false;
    for trigger in all_triggers {
        if !trigger.enabled || trigger.circuit_open || trigger.source_kind != "webhook" {
            continue;
        }
        let cfg = parse_webhook_config(&trigger.config);
        let explicitly_messenger = cfg
            .accept_sources
            .iter()
            .any(|s| s.trim().eq_ignore_ascii_case("messenger"))
            || cfg.filters.iter().any(|f| {
                f.field == "source" && f.equals.trim().eq_ignore_ascii_case("messenger")
            });
        if !explicitly_messenger || !triggers::webhooks::filters_match(&cfg.filters, &payload) {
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
        if let Some((_, kept)) =
            triggers::fire_event(ctx, trigger.id, &dedupe_key, "normal", &summary, &payload)?
            && kept
        {
            fired += 1;
            woke = true;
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
            "SELECT access, allow_groups, chat_allowlist FROM messenger_bot_grants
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

pub(crate) fn sanitize_api_error(raw: &str, secrets: &[&str]) -> String {
    let mut cleaned = raw.trim().to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret, "[redacted]");
        }
    }
    if cleaned.chars().count() > 400 {
        cleaned = cleaned.chars().take(400).collect();
        cleaned.push_str("...");
    }
    cleaned
}

// ---------------------------------------------------------------------------
// MessengerManager: Browser Box CDP Bridge + Optional Page API + Poller
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct BridgeSyncChat {
    chat_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    is_group: bool,
    #[serde(default)]
    unread_count: i64,
    #[serde(default)]
    timestamp_ms: Option<i64>,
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

pub(crate) struct MessengerManager {
    history: History,
    graph_api_base: String,
    http: reqwest::Client,
    pollers: Mutex<HashMap<String, watch::Sender<bool>>>,
    sync_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    live: Mutex<HashMap<String, LiveState>>,
    builtin_bridge_enabled: AtomicBool,
    builtin_bridge: OnceCell<Arc<BuiltInMessengerBridge>>,
    builtin_config: MessengerBridgeConfig,
}

impl MessengerManager {
    pub(crate) fn new(history: History, graph_api_base: impl Into<String>) -> Arc<Self> {
        let data_dir = workspace_data_dir(&history);
        Self::with_bridge_config(
            history,
            graph_api_base,
            MessengerBridgeConfig::production(data_dir),
        )
    }

    pub(crate) fn with_bridge_config(
        history: History,
        graph_api_base: impl Into<String>,
        builtin_config: MessengerBridgeConfig,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("reqwest client builds");
        Arc::new(Self {
            history,
            graph_api_base: graph_api_base.into().trim_end_matches('/').to_owned(),
            http,
            pollers: Mutex::new(HashMap::new()),
            sync_locks: Mutex::new(HashMap::new()),
            live: Mutex::new(HashMap::new()),
            builtin_bridge_enabled: AtomicBool::new(true),
            builtin_bridge: OnceCell::new(),
            builtin_config,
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
        std::env::var("SWARMHUB_MESSENGER_BRIDGE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn bridge_ready(&self) -> bool {
        Self::default_bridge_url().is_some()
            || self.builtin_bridge_enabled.load(Ordering::Relaxed)
    }

    async fn ensure_builtin_bridge(&self) -> Result<Arc<BuiltInMessengerBridge>, String> {
        self.builtin_bridge
            .get_or_try_init(|| async {
                BuiltInMessengerBridge::start(
                    secrets_dir(&self.history),
                    self.builtin_config.clone(),
                )
                .await
            })
            .await
            .map(Arc::clone)
    }

    async fn resolve_bridge_target(
        &self,
        config: &BridgeConfig,
        account_bridge_token: Option<&str>,
    ) -> Result<(String, Option<String>), String> {
        if let Some(url) = config.bridge_url.clone().or_else(Self::default_bridge_url) {
            return Ok((url, account_bridge_token.map(str::to_owned)));
        }
        if self.builtin_bridge_enabled.load(Ordering::Relaxed) {
            let bridge = self.ensure_builtin_bridge().await?;
            return Ok((bridge.base_url(), Some(bridge.bearer_token().to_owned())));
        }
        Err(BROWSER_BRIDGE_HINT.to_owned())
    }

    /// Resolves the Browser Box holder bot id for an account: explicit account `browser_bot_id`
    /// first, otherwise the workspace's active Browser Box holder.
    pub(crate) fn resolve_browser_bot_id(&self, explicit: Option<&str>) -> Option<String> {
        if let Some(bot) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(bot.to_owned());
        }
        let db = self.history.db().ok()?;
        let data = workspace_data_dir(&self.history);
        browser_box::holder(&db, &data)
            .ok()
            .flatten()
            .map(|b| b.id)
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

    pub(crate) async fn bridge_start(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
    ) -> Result<BridgeStatusOutcome, String> {
        let (bridge_url, resolved_token) = self
            .resolve_bridge_target(config, bridge_token)
            .await?;
        let resolved_bot = self.resolve_browser_bot_id(config.browser_bot_id.as_deref());
        let url = format!(
            "{}/sessions/{account_id}/start",
            bridge_url.trim_end_matches('/')
        );
        let payload = serde_json::to_string(&json!({
            "browser_bot_id": resolved_bot,
            "cdp_url": config.cdp_url,
            "session_mode": config.session_mode,
        }))
        .map_err(|_| "Could not serialize Messenger bridge start payload.".to_owned())?;
        let mut req = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload);
        if let Some(tok) = resolved_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("Could not reach Messenger bridge: {err}"))?;
        let status_code = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("Could not read Messenger bridge response: {err}"))?;
        if !status_code.is_success() {
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("Messenger bridge returned HTTP {status_code}."));
            return Err(detail);
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|_| "Messenger bridge returned unreadable JSON.".to_owned())?;
        let outcome = parse_bridge_status_json(&val);
        self.set_live_state(
            account_id,
            LiveState {
                status: outcome.status.clone(),
                last_error: outcome.last_error.clone(),
                needs_take_control: outcome.needs_take_control,
                message: outcome.message.clone(),
            },
        );
        Ok(outcome)
    }

    pub(crate) async fn bridge_status(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
    ) -> Result<BridgeStatusOutcome, String> {
        let (bridge_url, resolved_token) = self
            .resolve_bridge_target(config, bridge_token)
            .await?;
        let url = format!(
            "{}/sessions/{account_id}/status",
            bridge_url.trim_end_matches('/')
        );
        let mut req = self.http.get(&url);
        if let Some(tok) = resolved_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("Could not reach Messenger bridge for status: {err}"))?;
        let status_code = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("Could not read Messenger bridge status: {err}"))?;
        if !status_code.is_success() {
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("Messenger bridge status returned HTTP {status_code}."));
            return Err(detail);
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|_| "Messenger bridge status returned unreadable JSON.".to_owned())?;
        let outcome = parse_bridge_status_json(&val);
        self.set_live_state(
            account_id,
            LiveState {
                status: outcome.status.clone(),
                last_error: outcome.last_error.clone(),
                needs_take_control: outcome.needs_take_control,
                message: outcome.message.clone(),
            },
        );
        Ok(outcome)
    }

    pub(crate) async fn sync_bridge_once(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
    ) -> Result<SyncOutcome, String> {
        let lock = self.sync_lock_for(account_id);
        let _guard = lock.lock().await;

        let (vault_key, bridge_url_col, browser_bot_col, bridge_json, ingest_groups) = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let row: Option<(
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                bool,
                bool,
            )> = db
                .query_row(
                    "SELECT mode, vault_token_key, bridge_url, browser_bot_id, bridge_config_json,
                            ingest_groups, enabled
                     FROM messenger_accounts WHERE id = ?1",
                    [account_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get::<_, i64>(5)? != 0,
                            r.get::<_, i64>(6)? != 0,
                        ))
                    },
                )
                .optional()
                .map_err(|_| "Could not load Messenger account.".to_owned())?;
            let Some((mode, key, burl, bbot, bjson, ingest_groups, enabled)) = row else {
                return Err("Messenger account not found.".to_owned());
            };
            if mode != "browser_bridge" {
                return Err(
                    "Bridge sync is only available for Browser Box bridge accounts.".to_owned(),
                );
            }
            if !enabled {
                return Err(
                    "Messenger account is disconnected. Connect it before syncing.".to_owned(),
                );
            }
            (key, burl, bbot, bjson, ingest_groups)
        };

        let mut config: BridgeConfig = bridge_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        if config.bridge_url.is_none() {
            config.bridge_url = bridge_url_col;
        }
        if config.browser_bot_id.is_none() {
            config.browser_bot_id = browser_bot_col;
        }

        let account_bridge_token = if let Some(ref key) = vault_key {
            load_account_secret(&self.history, vault, key)?
                .and_then(|sec| match sec {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    AccountSecret::PageApi { .. } => None,
                })
        } else {
            None
        };
        let (bridge_url, bridge_token) = self
            .resolve_bridge_target(&config, account_bridge_token.as_deref())
            .await?;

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
            .map_err(|err| format!("Could not reach Messenger bridge for sync: {err}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("Could not read Messenger bridge sync response: {err}"))?;

        if !status.is_success() {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                let code = val["code"].as_str().unwrap_or("");
                let detail = val["error"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Messenger bridge sync returned HTTP {status}."));
                if matches!(code, "needs_login" | "needs_pin") {
                    let ts = now();
                    if let Ok(db) = self.history.db() {
                        let _ = db.execute(
                            "UPDATE messenger_accounts
                             SET status = ?2, last_error = ?3, updated_ms = ?4
                             WHERE id = ?1 AND enabled = 1",
                            params![account_id, code, detail, ts],
                        );
                    }
                    self.set_live_state(
                        account_id,
                        LiveState {
                            status: code.to_owned(),
                            last_error: Some(detail.clone()),
                            needs_take_control: true,
                            message: Some(detail.clone()),
                        },
                    );
                    self.history.notify_changed();
                    return Err(detail);
                }
                return Err(detail);
            }
            return Err(format!("Messenger bridge sync returned HTTP {status}."));
        }

        let val: Value = serde_json::from_str(&text)
            .map_err(|_| "Messenger bridge sync returned unreadable JSON.".to_owned())?;
        let ts = now();
        let display_name = val["display_name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let raw_chats = val
            .get("chats")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut parsed_chats = Vec::with_capacity(raw_chats.len());
        for item in raw_chats {
            let Ok(c) = serde_json::from_value::<BridgeSyncChat>(item) else {
                continue;
            };
            if c.chat_id.trim().is_empty() {
                continue;
            }
            parsed_chats.push(IngestChat {
                chat_id: c.chat_id.clone(),
                chat_type: if c.is_group {
                    "group".to_owned()
                } else {
                    "user".to_owned()
                },
                title: if c.title.trim().is_empty() {
                    c.chat_id
                } else {
                    c.title
                },
                is_group: c.is_group,
                unread_count: c.unread_count,
                timestamp_ms: c.timestamp_ms.unwrap_or(ts),
            });
        }

        let raw_messages = val
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut parsed_messages = Vec::with_capacity(raw_messages.len());
        for item in raw_messages {
            let Ok(m) = serde_json::from_value::<BridgeSyncMessage>(item.clone()) else {
                continue;
            };
            if m.id.trim().is_empty() || m.chat_id.trim().is_empty() {
                continue;
            }
            let trimmed_chat_type = m.chat_type.trim();
            let is_group = m.is_group
                || (!trimmed_chat_type.is_empty()
                    && !trimmed_chat_type.eq_ignore_ascii_case("user"));
            parsed_messages.push(IngestMessage {
                id: m.id,
                chat_id: m.chat_id.clone(),
                chat_type: if is_group {
                    "group".to_owned()
                } else {
                    "user".to_owned()
                },
                chat_title: if m.chat_title.trim().is_empty() {
                    m.chat_id.clone()
                } else {
                    m.chat_title
                },
                is_group,
                sender_id: if m.sender_id.trim().is_empty() {
                    if m.from_me {
                        "me".to_owned()
                    } else {
                        m.chat_id
                    }
                } else {
                    m.sender_id
                },
                sender_name: m.sender_name,
                from_me: m.from_me,
                body: m.body,
                media_type: m.media_type,
                reply_to_message_id: m.reply_to_message_id,
                timestamp_ms: m.timestamp_ms.unwrap_or(ts),
                raw_json: serde_json::to_string(&item).ok(),
            });
        }

        let mut synced_chats = 0usize;
        let mut synced_messages = 0usize;
        let mut newly_inserted = Vec::new();
        let changed = {
            let mut db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let tx = db
                .transaction()
                .map_err(|_| "Could not start Messenger sync transaction.".to_owned())?;
            let still_enabled: bool = tx
                .query_row(
                    "SELECT enabled FROM messenger_accounts WHERE id = ?1",
                    [account_id],
                    |r| Ok(r.get::<_, i64>(0)? != 0),
                )
                .optional()
                .map_err(|_| "Could not verify Messenger account state.".to_owned())?
                .unwrap_or(false);
            if !still_enabled {
                return Ok(SyncOutcome {
                    synced_chats: 0,
                    synced_messages: 0,
                    triggered_events: 0,
                });
            }
            for chat in &parsed_chats {
                if upsert_chat_row(&tx, account_id, chat, ingest_groups)
                    .map_err(|_| "Could not persist Messenger chat.".to_owned())?
                {
                    synced_chats += 1;
                }
            }
            for msg in parsed_messages {
                let outcome = upsert_message_row(&tx, account_id, &msg, ingest_groups)
                    .map_err(|_| "Could not persist Messenger message.".to_owned())?;
                if outcome.stored {
                    synced_messages += 1;
                }
                if outcome.inserted && !msg.from_me {
                    newly_inserted.push(msg);
                }
            }
            let changed = tx
                .execute(
                    "UPDATE messenger_accounts
                     SET last_sync_ms = ?2, last_connected_ms = ?2,
                         display_name = COALESCE(?3, display_name),
                         status = 'connected', last_error = NULL, updated_ms = ?2
                     WHERE id = ?1 AND enabled = 1",
                    params![account_id, ts, display_name],
                )
                .map_err(|_| "Could not update Messenger sync timestamp.".to_owned())?;
            if changed == 1 {
                tx.commit()
                    .map_err(|_| "Could not commit Messenger sync transaction.".to_owned())?;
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
                    needs_take_control: false,
                    message: Some("Connected to Facebook Messenger.".into()),
                },
            );
            if synced_chats > 0 || synced_messages > 0 {
                self.history.notify_changed();
            }
            if !newly_inserted.is_empty() {
                triggered_events =
                    fire_inbound_triggers(&self.history, account_id, &newly_inserted);
            }
        }
        Ok(SyncOutcome {
            synced_chats: if changed == 1 { synced_chats } else { 0 },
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
        let (bridge_url, resolved_token) = self
            .resolve_bridge_target(config, bridge_token)
            .await
            .map_err(SendError::NotSent)?;
        let url = format!(
            "{}/sessions/{account_id}/send",
            bridge_url.trim_end_matches('/')
        );
        let payload_str = serde_json::to_string(&json!({
            "chat_id": chat_id,
            "text": text,
            "reply_to": reply_to,
        }))
        .map_err(|_| {
            SendError::NotSent("Could not serialize Messenger bridge send payload.".to_owned())
        })?;
        let mut req = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload_str);
        if let Some(tok) = resolved_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) if err.is_connect() => {
                return Err(SendError::NotSent(format!(
                    "Could not connect to Messenger bridge: {err}"
                )));
            }
            Err(err) => {
                return Err(SendError::Unconfirmed(format!(
                    "Messenger bridge send interrupted: {err}"
                )));
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            let parsed_detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned));
            if status.is_client_error()
                && status != reqwest::StatusCode::REQUEST_TIMEOUT
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                let msg = parsed_detail.unwrap_or_else(|| {
                    format!("Messenger bridge rejected send (HTTP {status}): {text}")
                });
                return Err(SendError::NotSent(msg));
            }
            let msg = parsed_detail.unwrap_or_else(|| {
                format!("Messenger bridge returned ambiguous status (HTTP {status}): {text}")
            });
            return Err(SendError::Unconfirmed(msg));
        }
        let body_text = resp.text().await.map_err(|_| {
            SendError::Unconfirmed("Messenger bridge returned unreadable send receipt.".to_owned())
        })?;
        let val: Value = serde_json::from_str(&body_text).map_err(|_| {
            SendError::Unconfirmed("Messenger bridge returned unreadable send receipt.".to_owned())
        })?;
        val["message_id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| val["message_id"].as_i64().map(|n| n.to_string()))
            .ok_or_else(|| {
                SendError::Unconfirmed("Messenger bridge response missing message_id.".to_owned())
            })
    }

    pub(crate) async fn page_api_send_message(
        &self,
        page_access_token: &str,
        recipient_id: &str,
        text: &str,
    ) -> Result<String, SendError> {
        let url = format!("{}/me/messages", self.graph_api_base);
        let payload = serde_json::to_string(&json!({
            "messaging_type": "RESPONSE",
            "recipient": { "id": recipient_id },
            "message": { "text": text },
        }))
        .map_err(|_| SendError::NotSent("Could not serialize Messenger Page API payload.".to_owned()))?;
        let resp = match self
            .http
            .post(&url)
            .bearer_auth(page_access_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) if err.is_connect() => {
                return Err(SendError::NotSent(sanitize_api_error(
                    &format!("Could not connect to Meta Graph API: {err}"),
                    &[page_access_token],
                )));
            }
            Err(err) => {
                return Err(SendError::Unconfirmed(sanitize_api_error(
                    &format!("Meta Graph API send interrupted: {err}"),
                    &[page_access_token],
                )));
            }
        };
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let safe = sanitize_api_error(&body, &[page_access_token]);
            if status.is_client_error()
                && status != reqwest::StatusCode::REQUEST_TIMEOUT
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                return Err(SendError::NotSent(format!(
                    "Meta Graph API rejected message (HTTP {status}): {safe}"
                )));
            }
            return Err(SendError::Unconfirmed(format!(
                "Meta Graph API returned HTTP {status}: {safe}"
            )));
        }
        let val: Value = serde_json::from_str(&body).map_err(|_| {
            SendError::Unconfirmed("Meta Graph API returned unreadable send receipt.".to_owned())
        })?;
        val["message_id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| {
                SendError::Unconfirmed("Meta Graph API response missing message_id.".to_owned())
            })
    }

    pub(crate) async fn bridge_logout_remote(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
    ) {
        let target = if let Some(url) = config.bridge_url.clone().or_else(Self::default_bridge_url)
        {
            Some((url, bridge_token.map(str::to_owned)))
        } else if let Some(bridge) = self.builtin_bridge.get() {
            Some((bridge.base_url(), Some(bridge.bearer_token().to_owned())))
        } else {
            delete_persisted_session(&secrets_dir(&self.history), account_id);
            None
        };
        let Some((bridge_url, resolved_token)) = target else {
            return;
        };
        let url = format!(
            "{}/sessions/{account_id}/logout",
            bridge_url.trim_end_matches('/')
        );
        let mut req = self.http.post(&url);
        if let Some(tok) = resolved_token.as_deref().filter(|s| !s.is_empty()) {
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
        let (mode, vault_key, bridge_url_col, browser_bot_col, bridge_json) = {
            let db = self.history.db().map_err(|_| {
                SendError::NotSent("Could not open workspace history.".to_owned())
            })?;
            let row: Option<(
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                bool,
                String,
            )> = db
                .query_row(
                    "SELECT mode, vault_token_key, bridge_url, browser_bot_id, bridge_config_json,
                            enabled, status
                     FROM messenger_accounts WHERE id = ?1",
                    [account_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get::<_, i64>(5)? != 0,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(|_| SendError::NotSent("Could not read Messenger account.".to_owned()))?;
            let Some((mode, key, burl, bbot, bjson, enabled, status)) = row else {
                return Err(SendError::NotSent("Messenger account not found.".to_owned()));
            };
            if !enabled || status != "connected" {
                let reason = match status.as_str() {
                    "needs_login" => "Messenger account needs Facebook sign-in in Browser Box before sending.",
                    "needs_pin" => "Messenger account needs your Secure Storage PIN in Browser Box before sending.",
                    _ => "Messenger account must be enabled and connected before sending.",
                };
                return Err(SendError::NotSent(reason.to_owned()));
            }
            (mode, key, burl, bbot, bjson)
        };

        let secret = if let Some(ref key) = vault_key {
            load_account_secret(&self.history, vault, key).map_err(SendError::NotSent)?
        } else {
            None
        };

        match mode.as_str() {
            "browser_bridge" => {
                let mut config: BridgeConfig = bridge_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str(raw).ok())
                    .unwrap_or_default();
                if config.bridge_url.is_none() {
                    config.bridge_url = bridge_url_col;
                }
                if config.browser_bot_id.is_none() {
                    config.browser_bot_id = browser_bot_col;
                }
                let bridge_token = match secret {
                    Some(AccountSecret::BrowserBridge { bridge_token, .. }) => bridge_token,
                    _ => None,
                };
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
            "page_api" => {
                let Some(AccountSecret::PageApi {
                    page_access_token, ..
                }) = secret
                else {
                    return Err(SendError::NotSent(
                        "Messenger Page API access token not found in secure storage.".to_owned(),
                    ));
                };
                self.page_api_send_message(&page_access_token, chat_id, text)
                    .await
            }
            _ => Err(SendError::NotSent(
                "Unsupported Messenger account mode.".to_owned(),
            )),
        }
    }

    pub(crate) async fn poll_bridge_once(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
    ) -> Result<bool, String> {
        let row: Option<(
            String,
            String,
            bool,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            db.query_row(
                "SELECT mode, status, enabled, vault_token_key, bridge_url, browser_bot_id, bridge_config_json
                 FROM messenger_accounts WHERE id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get::<_, i64>(2)? != 0,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| "Could not load Messenger account.".to_owned())?
        };
        let Some((mode, db_status, enabled, vault_key, burl, bbot, bjson)) = row else {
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
        let waiting_for_auth = matches!(
            db_status.as_str(),
            "needs_login" | "needs_pin" | "connecting"
        ) || matches!(live_status, "needs_login" | "needs_pin" | "connecting");

        if !waiting_for_auth && db_status == "connected" && live_status == "connected" {
            match self.sync_bridge_once(account_id, vault).await {
                Ok(_) => return Ok(true),
                Err(err) => {
                    let current = self.live_state(account_id);
                    if current
                        .as_ref()
                        .is_some_and(|s| matches!(s.status.as_str(), "needs_login" | "needs_pin"))
                    {
                        return Ok(true);
                    }
                    let changed = if let Ok(db) = self.history.db() {
                        db.execute(
                            "UPDATE messenger_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1 AND enabled = 1",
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
                                needs_take_control: false,
                                message: Some(err.clone()),
                            },
                        );
                    }
                    return Err(err);
                }
            }
        }

        let mut config: BridgeConfig = bjson
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        if config.bridge_url.is_none() {
            config.bridge_url = burl;
        }
        if config.browser_bot_id.is_none() {
            config.browser_bot_id = bbot;
        }
        let bridge_token = if let Some(ref key) = vault_key {
            load_account_secret(&self.history, vault, key)?
                .and_then(|sec| match sec {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    AccountSecret::PageApi { .. } => None,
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
                        "UPDATE messenger_accounts
                         SET status = ?2,
                             display_name = COALESCE(?3, display_name),
                             account_handle = COALESCE(?4, account_handle),
                             last_connected_ms = CASE WHEN ?2 = 'connected' THEN ?5 ELSE last_connected_ms END,
                             last_error = ?6,
                             updated_ms = ?5
                         WHERE id = ?1 AND enabled = 1",
                        params![
                            account_id,
                            outcome.status,
                            outcome.display_name,
                            outcome.account_handle,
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
                        "UPDATE messenger_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1 AND enabled = 1",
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
                            status: if waiting_for_auth {
                                live_status.to_owned()
                            } else {
                                "error".into()
                            },
                            last_error: Some(err.clone()),
                            needs_take_control: waiting_for_auth,
                            message: Some(err.clone()),
                        },
                    );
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
                let mut backoff_secs = DEFAULT_BRIDGE_POLL_INTERVAL_SECS;
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    let poll_fut = mgr.poll_bridge_once(&id, vault.as_ref());
                    let res = tokio::select! {
                        r = poll_fut => r,
                        _ = rx.changed() => break,
                    };
                    let configured_interval = mgr
                        .history
                        .db()
                        .ok()
                        .and_then(|db| {
                            db.query_row(
                                "SELECT bridge_config_json FROM messenger_accounts WHERE id = ?1",
                                [&id],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .optional()
                            .ok()
                            .flatten()
                            .flatten()
                        })
                        .and_then(|raw| serde_json::from_str::<BridgeConfig>(&raw).ok())
                        .map(|c| c.effective_poll_interval_secs())
                        .unwrap_or(DEFAULT_BRIDGE_POLL_INTERVAL_SECS);
                    let wait_secs = match res {
                        Ok(false) => break,
                        Ok(true) => {
                            backoff_secs = configured_interval;
                            let waiting_auth = mgr.live_state(&id).is_some_and(|s| {
                                matches!(s.status.as_str(), "needs_login" | "needs_pin" | "connecting")
                            });
                            if waiting_auth {
                                BRIDGE_AUTH_WAIT_POLL_INTERVAL_SECS
                            } else {
                                configured_interval
                            }
                        }
                        Err(_) => {
                            let cur = backoff_secs;
                            backoff_secs = (backoff_secs * 2).min(120);
                            cur
                        }
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(wait_secs)) => {}
                        _ = rx.changed() => break,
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

    pub(crate) fn has_poller(&self, account_id: &str) -> bool {
        self.pollers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(account_id)
    }

    pub(crate) fn start_enabled_accounts(self: &Arc<Self>, vault: Option<Vault>) {
        let accounts: Vec<String> = match self.history.db() {
            Ok(db) => db
                .prepare(
                    "SELECT id FROM messenger_accounts
                     WHERE enabled = 1 AND mode = 'browser_bridge' AND status != 'disconnected'",
                )
                .and_then(|mut stmt| {
                    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        for id in accounts {
            self.start_poller(&id, vault.clone());
        }
    }
}

fn parse_bridge_status_json(val: &Value) -> BridgeStatusOutcome {
    let status = val["status"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("disconnected")
        .to_owned();
    let display_name = val["display_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let account_handle = val["account_handle"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let needs_take_control = val["needs_take_control"]
        .as_bool()
        .unwrap_or_else(|| matches!(status.as_str(), "needs_login" | "needs_pin"));
    let message = val["message"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let last_error = val["last_error"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    BridgeStatusOutcome {
        status,
        display_name,
        account_handle,
        needs_take_control,
        message,
        last_error,
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;

    #[test]
    fn local_encrypted_secret_round_trip_and_delete() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let key = vault_key_for_account("fb_test_1");
        let secret = AccountSecret::BrowserBridge {
            bridge_token: Some("tok-super-secret".into()),
            session_token: Some("sess-123".into()),
        };
        save_account_secret(&history, None, &key, &secret).unwrap();

        let enc_path = secret_file_path(&history, &key).unwrap();
        let raw_bytes = fs::read(&enc_path).unwrap();
        assert!(
            !String::from_utf8_lossy(&raw_bytes).contains("tok-super-secret"),
            "plaintext token must never appear in encrypted credential file"
        );

        let loaded = load_account_secret(&history, None, &key).unwrap().unwrap();
        match loaded {
            AccountSecret::BrowserBridge {
                bridge_token,
                session_token,
            } => {
                assert_eq!(bridge_token.as_deref(), Some("tok-super-secret"));
                assert_eq!(session_token.as_deref(), Some("sess-123"));
            }
            _ => panic!("expected BrowserBridge secret"),
        }

        delete_account_secret(&history, None, &key).unwrap();
        assert!(load_account_secret(&history, None, &key).unwrap().is_none());
    }

    #[test]
    fn upsert_message_tracks_last_inbound_ms_groups_and_fts5() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO messenger_accounts(id,mode,label,status,enabled,ingest_groups,created_ms,updated_ms)
             VALUES('fb1','browser_bridge','Personal FB','connected',1,1,100,100)",
            [],
        )
        .unwrap();

        let inbound = IngestMessage {
            id: "m1".into(),
            chat_id: "10001".into(),
            chat_type: "user".into(),
            chat_title: "Alice Mercer".into(),
            is_group: false,
            sender_id: "10001".into(),
            sender_name: "Alice Mercer".into(),
            from_me: false,
            body: "Quarterly invoice attached for review".into(),
            media_type: None,
            reply_to_message_id: None,
            timestamp_ms: 1_700_000_001_000,
            raw_json: None,
        };
        let r1 = upsert_message_row(&db, "fb1", &inbound, true).unwrap();
        assert_eq!(r1, UpsertOutcome { stored: true, inserted: true });

        // Outbound message updates last_message_ms but keeps last_inbound_ms intact.
        let outbound = IngestMessage {
            id: "m2".into(),
            from_me: true,
            sender_id: "me".into(),
            sender_name: "You".into(),
            body: "Got it, reviewing now".into(),
            timestamp_ms: 1_700_000_005_000,
            ..inbound.clone()
        };
        upsert_message_row(&db, "fb1", &outbound, true).unwrap();

        let (last_msg, last_in, unread): (i64, i64, i64) = db
            .query_row(
                "SELECT last_message_ms, last_inbound_ms, unread_count
                 FROM messenger_chats WHERE account_id='fb1' AND chat_id='10001'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(last_msg, 1_700_000_005_000);
        assert_eq!(last_in, 1_700_000_001_000);
        assert_eq!(unread, 1);

        // Group message skipped when ingest_groups == false.
        let grp = IngestMessage {
            id: "m3".into(),
            chat_id: "grp99".into(),
            chat_type: "group".into(),
            chat_title: "Weekend Crew".into(),
            is_group: true,
            ..inbound.clone()
        };
        assert_eq!(
            upsert_message_row(&db, "fb1", &grp, false).unwrap(),
            UpsertOutcome { stored: false, inserted: false }
        );

        // FTS5 search matches the indexed message body.
        let hit: String = db
            .query_row(
                "SELECT m.id FROM messenger_messages_fts f
                 JOIN messenger_messages m ON m.rowid = f.rowid
                 WHERE messenger_messages_fts MATCH '\"invoice\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hit, "m1");
    }

    #[test]
    fn inbound_triggers_respect_messenger_grants_allow_groups_and_dedupe() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Ops", "NoRead"]);
        let ops = testing::bot(&history, "Ops");
        let noread = testing::bot(&history, "NoRead");
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO messenger_accounts(id,mode,label,status,enabled,ingest_groups,created_ms,updated_ms)
                 VALUES('fb1','browser_bridge','Personal FB','connected',1,1,100,100)",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO messenger_bot_grants(account_id,bot_name,access,allow_groups,chat_allowlist,updated_ms)
                 VALUES('fb1','Ops','read_draft',0,'[\"10001\"]',100),
                       ('fb1','NoRead','send_only',1,NULL,100)",
                [],
            )
            .unwrap();
        }
        bots::write(&history, |ctx| {
            let cfg_json = json!({ "accept_sources": ["messenger"] }).to_string();
            for (name, owner) in [
                ("Messenger DM watch", ops.id.clone()),
                ("Messenger NoRead watch", noread.id.clone()),
            ] {
                let req = triggers::CreateTrigger {
                    name: name.into(),
                    owner_bot: owner,
                    source_kind: "webhook".into(),
                    config_json: cfg_json.clone(),
                    remediation_scope: None,
                    poll_interval_secs: None,
                    cooldown_secs: None,
                    max_consecutive_failures: None,
                    daily_action_cap: None,
                    webhook_secret: None,
                };
                triggers::create(ctx.db, &req, ctx.now)?.unwrap();
            }
            Ok(())
        })
        .unwrap();

        let dm_allowed = IngestMessage {
            id: "m_dm_1".into(),
            chat_id: "10001".into(),
            chat_type: "user".into(),
            chat_title: "Alice".into(),
            is_group: false,
            sender_id: "10001".into(),
            sender_name: "Alice".into(),
            from_me: false,
            body: "Ping!".into(),
            media_type: None,
            reply_to_message_id: None,
            timestamp_ms: 1_700_000_010_000,
            raw_json: None,
        };
        let dm_not_in_allowlist = IngestMessage {
            id: "m_dm_2".into(),
            chat_id: "20002".into(),
            ..dm_allowed.clone()
        };
        let grp_blocked = IngestMessage {
            id: "m_grp_1".into(),
            chat_id: "10001".into(),
            chat_type: "group".into(),
            is_group: true,
            ..dm_allowed.clone()
        };

        // First fire: only dm_allowed fires for Ops (NoRead has send_only -> blocked).
        let fired1 = fire_inbound_triggers(
            &history,
            "fb1",
            &[dm_allowed.clone(), dm_not_in_allowlist, grp_blocked],
        );
        assert_eq!(fired1, 1);

        // Duplicate message ID is deduped by "messenger:fb1:m_dm_1".
        let fired2 = fire_inbound_triggers(&history, "fb1", &[dm_allowed]);
        assert_eq!(fired2, 0);
    }

    #[test]
    fn sanitize_api_error_handles_multibyte_utf8_and_emoji_across_byte_400() {
        // 399 ASCII bytes + 4-byte emoji spans byte 400 (bytes 399..403); previously panicked!
        let boundary_input = format!("{}🚀extra-secret-tok🎉tail", "a".repeat(399));
        let sanitized = sanitize_api_error(&boundary_input, &["extra-secret-tok"]);
        assert!(!sanitized.contains("extra-secret-tok"));
        assert!(sanitized.ends_with("..."));
        assert_eq!(sanitized.chars().count(), 403); // 400 chars + "..."
        assert_eq!(sanitized.chars().nth(399), Some('🚀'));

        // Pure multi-byte string > 400 bytes but <= 400 chars should not truncate or panic.
        let emoji_short = "🔥".repeat(150); // 600 bytes, 150 chars
        assert_eq!(sanitize_api_error(&emoji_short, &[]), emoji_short);

        // Pure multi-byte string > 400 chars truncates cleanly at char 400.
        let emoji_long = "🚀".repeat(420);
        let truncated = sanitize_api_error(&emoji_long, &[]);
        assert_eq!(truncated.chars().count(), 403);
        assert!(truncated.ends_with("..."));
    }
}
