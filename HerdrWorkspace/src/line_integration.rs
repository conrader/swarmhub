//! Native LINE Integration: operator REST API, Official LINE Messaging API & Personal Browser Box
//! bridge account management, HMAC-SHA256 signed inbound webhook ingestion + trigger emission,
//! bot-callable MCP tools & CLI (`line_chats`, `line_search`, `line_read`, `line_draft`, `line_send`),
//! per-bot grant enforcement (with SQL-pushed chat allowlists & fail-closed group checks),
//! FTS5 message search, signed draft review cards, and direct send for `read_send`/`send_only` grants.

use crate::{
    Workspace, bots,
    helpers::{Action, cli as road},
    history::{History, now},
    line_runtime::{
        AccountSecret, BROWSER_BRIDGE_HINT, BridgeConfig, IngestMessage, LineManager, SendError,
        delete_account_secret, fire_inbound_triggers, load_account_secret, manager_for,
        parse_webhook_events, random_hex_id, save_account_secret, upsert_message_row,
        vault_key_for_account, verify_webhook_signature,
    },
    vault::Vault,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock},
};

const MAX_CHATS_LIMIT: usize = 50;
const DEFAULT_CHATS_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 30;
const DEFAULT_SEARCH_LIMIT: usize = 15;
const MAX_READ_LIMIT: usize = 50;
const DEFAULT_READ_LIMIT: usize = 25;
const MAX_DRAFT_BODY_CHARS: usize = 5000;
const MAX_DRAFT_BODY_BYTES: usize = 20 * 1024;
const MAX_LABEL_CHARS: usize = 80;
const MAX_CHAT_ALLOWLIST_LEN: usize = 200;
const MAX_WEBHOOK_BODY_BYTES: usize = 256 * 1024;
const DEDUP_WINDOW_MS: i64 = 10 * 60 * 1_000;
const RATE_LIMIT_WINDOW_MS: i64 = 60 * 60 * 1_000;
const RATE_LIMIT_TOTAL_PER_HOUR: i64 = 10;
const RATE_LIMIT_PER_CHAT_PER_HOUR: i64 = 3;
const BOT_NOTICE_TTL_MS: i64 = 6 * 60 * 60 * 1_000;
const UNCONFIRMED_ERROR: &str = "Delivery unconfirmed. Check LINE before resending.";
const IN_FLIGHT_ERROR: &str = "Delivery in flight; verify LINE before retrying.";

static DISPATCHING_DRAFTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

struct DraftDispatchGuard(String);

impl DraftDispatchGuard {
    fn acquire(draft_id: &str) -> Option<Self> {
        let set = DISPATCHING_DRAFTS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .insert(draft_id.to_owned())
            .then(|| Self(draft_id.to_owned()))
    }
}

impl Drop for DraftDispatchGuard {
    fn drop(&mut self) {
        if let Some(set) = DISPATCHING_DRAFTS.get() {
            set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
        }
    }
}

pub(crate) const CLI_USAGE: &str = "LINE:
  swarmhub-herdr line chats [--account ID] [--limit N]
  swarmhub-herdr line search QUERY [--account ID] [--chat CHAT_ID] [--limit N]
  swarmhub-herdr line read CHAT_ID [--account ID] [--limit N]
  swarmhub-herdr line draft CHAT_ID BODY [--account ID] [--recipient NAME] [--reply-to QUOTE_OR_REPLY_TOKEN]
  swarmhub-herdr line send CHAT_ID BODY [--account ID] [--recipient NAME] [--reply-to QUOTE_OR_REPLY_TOKEN]";

/// Bot-callable LINE operations. Account management & operator draft approval are strictly excluded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Command {
    Chats {
        #[serde(default)]
        account_id: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Search {
        #[serde(default)]
        account_id: Option<String>,
        query: String,
        #[serde(default)]
        chat_id: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Read {
        #[serde(default)]
        account_id: Option<String>,
        chat_id: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    Draft {
        #[serde(default)]
        account_id: Option<String>,
        chat_id: String,
        #[serde(default)]
        recipient_name: Option<String>,
        body: String,
        #[serde(default)]
        reply_to: Option<String>,
    },
    Send {
        #[serde(default)]
        account_id: Option<String>,
        chat_id: String,
        #[serde(default)]
        recipient_name: Option<String>,
        body: String,
        #[serde(default)]
        reply_to: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BotGrant {
    pub bot_name: String,
    pub access: String,
    pub allow_groups: bool,
    pub chat_allowlist: Vec<String>,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OutboundDraft {
    pub id: String,
    pub account_id: String,
    pub bot_name: String,
    pub chat_id: String,
    pub recipient_name: String,
    pub body: String,
    pub reply_to: Option<String>,
    pub status: String,
    pub card_id: Option<String>,
    pub provider_msg_id: Option<String>,
    pub decided_by: Option<String>,
    pub sent_ms: Option<i64>,
    pub error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AccountSummary {
    pub id: String,
    pub mode: String,
    pub label: String,
    pub bot_user_id: Option<String>,
    pub basic_id: Option<String>,
    pub display_name: Option<String>,
    pub channel_id: Option<String>,
    pub webhook_url: Option<String>,
    pub webhook_path: String,
    pub status: String,
    pub enabled: bool,
    pub ingest_groups: bool,
    pub last_connected_ms: Option<i64>,
    pub last_sync_ms: Option<i64>,
    pub last_webhook_ms: Option<i64>,
    pub last_error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub chat_count: i64,
    pub message_count: i64,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
    pub bridge_url: Option<String>,
    pub session_mode: Option<String>,
    pub bridge_has_session: bool,
    pub grants: Vec<BotGrant>,
    pub pending_drafts: Vec<OutboundDraft>,
}

#[derive(Clone, Debug, Serialize)]
struct AccountsResponse {
    accounts: Vec<AccountSummary>,
    bots: Vec<String>,
    vault_configured: bool,
    messaging_api_ready: bool,
    bridge_ready: bool,
    bridge_hint: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAccountBody {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    channel_access_token: Option<String>,
    #[serde(default)]
    channel_secret: Option<String>,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    webhook_url: Option<String>,
    #[serde(default)]
    bridge_url: Option<String>,
    #[serde(default)]
    bridge_token: Option<String>,
    #[serde(default)]
    session_mode: Option<String>,
    #[serde(default)]
    session_token: Option<String>,
    #[serde(default)]
    ingest_groups: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchAccountBody {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    ingest_groups: Option<bool>,
    #[serde(default)]
    channel_access_token: Option<String>,
    #[serde(default)]
    channel_secret: Option<String>,
    #[serde(default)]
    webhook_url: Option<String>,
    #[serde(default)]
    bridge_url: Option<String>,
    #[serde(default)]
    bridge_token: Option<String>,
    #[serde(default)]
    session_mode: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantEntryInput {
    bot_name: String,
    access: String,
    #[serde(default)]
    allow_groups: bool,
    #[serde(default)]
    chat_allowlist: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PutGrantsBody {
    Batch { grants: Vec<GrantEntryInput> },
    Single(GrantEntryInput),
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectDraftBody {
    #[serde(default)]
    dismiss_approved: bool,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct ChatsQuery {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Default, Deserialize)]
struct MessagesQuery {
    chat_id: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Default, Deserialize)]
struct DraftsQuery {
    #[serde(default)]
    account_id: Option<String>,
}

/// Identifies the signed LINE inbound webhook paths so `local_browser` middleware can allow
/// webhook delivery (without an Origin header) while the handler strictly enforces HMAC-SHA256.
pub(crate) fn is_webhook_path(path: &str) -> bool {
    let valid_id = |id: &str| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if let Some(rest) = path.strip_prefix("/api/integrations/line/accounts/")
        && let Some(id) = rest.strip_suffix("/webhook")
    {
        return valid_id(id);
    }
    if let Some(id) = path.strip_prefix("/hooks/line/") {
        return valid_id(id);
    }
    false
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/api/integrations/line/accounts",
            get(list_accounts_http).post(create_account_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}",
            patch(patch_account_http).delete(delete_account_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}/test",
            post(test_account_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}/sync",
            post(sync_account_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}/connect",
            post(connect_account_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}/disconnect",
            post(disconnect_account_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}/grants",
            get(get_grants_http).put(put_grants_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}/chats",
            get(list_chats_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}/messages",
            get(list_messages_http),
        )
        .route(
            "/api/integrations/line/accounts/{id}/webhook",
            post(webhook_http).layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
        )
        .route(
            "/hooks/line/{id}",
            post(webhook_http).layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
        )
        .route("/api/integrations/line/drafts", get(list_drafts_http))
        .route(
            "/api/integrations/line/drafts/{id}/approve",
            post(approve_draft_http),
        )
        .route(
            "/api/integrations/line/drafts/{id}/reject",
            post(reject_draft_http),
        )
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

// ---------------------------------------------------------------------------
// Input validation helpers
// ---------------------------------------------------------------------------

pub(crate) fn validate_label(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_LABEL_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!(
            "Account label must be 1 to {MAX_LABEL_CHARS} plain characters."
        ));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_mode(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "messaging_api" | "official" | "bot" | "channel" => Ok("messaging_api"),
        "browser_bridge" | "browser_box" | "personal" | "bridge" => Ok("browser_bridge"),
        _ => Err("mode must be 'messaging_api' or 'browser_bridge'.".into()),
    }
}

pub(crate) fn validate_access(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok("none"),
        "read" | "read_only" => Ok("read"),
        "read_draft" => Ok("read_draft"),
        "read_send" => Ok("read_send"),
        "send_only" => Ok("send_only"),
        _ => Err(
            "access must be 'none', 'read' (or 'read_only'), 'read_draft', 'read_send', or 'send_only'."
                .into(),
        ),
    }
}

fn access_allows_read(access: &str) -> bool {
    matches!(access, "read" | "read_only" | "read_draft" | "read_send")
}

fn access_allows_draft(access: &str) -> bool {
    matches!(access, "read_draft" | "read_send" | "send_only")
}

fn access_allows_direct_send(access: &str) -> bool {
    matches!(access, "read_send" | "send_only")
}

pub(crate) fn validate_channel_access_token(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 16
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "channel_access_token must be a valid LINE Messaging API channel access token (16-512 non-whitespace chars)."
                .into(),
        );
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_channel_secret(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 16
        || trimmed.len() > 256
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "channel_secret must be a valid LINE channel secret (16-256 non-whitespace chars)."
                .into(),
        );
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_chat_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if raw != trimmed
        || trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return Err(
            "chat_id must be a LINE user/group/room ID (e.g. U..., C..., R...) or bridge chat ID."
                .into(),
        );
    }
    Ok(trimmed.to_owned())
}

fn validate_chat_allowlist(raw: Option<Vec<String>>) -> Result<Vec<String>, String> {
    let Some(items) = raw else {
        return Ok(Vec::new());
    };
    if items.len() > MAX_CHAT_ALLOWLIST_LEN {
        return Err(format!(
            "chat_allowlist supports at most {MAX_CHAT_ALLOWLIST_LEN} entries."
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let clean = validate_chat_id(item.trim())?;
        if seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean);
        }
    }
    Ok(out)
}

pub(crate) fn validate_bridge_url(raw: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err("LINE bridge_url must be a clean URL.".into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_whitespace) {
        return Err("LINE bridge_url must be a clean URL.".into());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "LINE bridge_url must be a valid https:// or loopback http:// URL.".to_owned())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("LINE bridge_url must not contain credentials (userinfo).".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("LINE bridge_url must not contain query parameters or fragments.".into());
    }
    let host = parsed.host_str().unwrap_or("");
    let allowed = match parsed.scheme() {
        "https" => !host.is_empty(),
        "http" => matches!(host, "localhost" | "127.0.0.1" | "[::1]"),
        _ => false,
    };
    if !allowed {
        return Err(
            "LINE bridge_url must use https:// or loopback http://127.0.0.1 / http://localhost / http://[::1]."
                .into(),
        );
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

fn validate_webhook_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("webhook_url must be a valid https:// URL.".into());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "webhook_url must be a valid https:// URL.".to_owned())?;
    if parsed.scheme() != "https" || parsed.host_str().unwrap_or("").is_empty() {
        return Err("webhook_url must use https://.".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("webhook_url must not contain credentials.".into());
    }
    Ok(parsed.as_str().to_owned())
}

fn validate_session_mode(raw: &str) -> Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" | "browser_box" => Ok("browser_box".to_owned()),
        "qr" | "cookie" | "auto" => Ok(lower),
        _ => Err("session_mode must be 'browser_box', 'qr', 'cookie', or 'auto'.".into()),
    }
}

fn validate_draft_body(raw: &str) -> Result<String, String> {
    let normalized = raw.replace("\r\n", "\n");
    if normalized.trim().is_empty() {
        return Err("Message body must not be empty.".into());
    }
    if normalized.chars().count() > MAX_DRAFT_BODY_CHARS || normalized.len() > MAX_DRAFT_BODY_BYTES {
        return Err(format!(
            "Message body must be at most {MAX_DRAFT_BODY_CHARS} characters."
        ));
    }
    if normalized
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err("Message body contains invalid control characters.".into());
    }
    Ok(normalized)
}

fn validate_reply_to(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if raw != trimmed
        || trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("reply_to must be a valid LINE quoteToken, message ID, or reply_token:<token>.".into());
    }
    Ok(trimmed.to_owned())
}

fn normalize_dedup_body(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_allowlist_json(raw: Option<String>) -> Vec<String> {
    raw.as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
}

fn serialize_allowlist_json(items: &[String]) -> Option<String> {
    if items.is_empty() {
        None
    } else {
        serde_json::to_string(items).ok()
    }
}

fn is_canonical_line_user_id(chat_id: &str) -> bool {
    let Some(hex) = chat_id.strip_prefix('U') else {
        return false;
    };
    hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_canonical_line_group_or_room_id(chat_id: &str) -> bool {
    let Some(hex) = chat_id.strip_prefix('C').or_else(|| chat_id.strip_prefix('R')) else {
        return false;
    };
    hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

// ---------------------------------------------------------------------------
// Account summary & DB loading helpers
// ---------------------------------------------------------------------------

fn load_account_grants(db: &Connection, account_id: &str) -> rusqlite::Result<Vec<BotGrant>> {
    let mut stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, chat_allowlist, updated_ms
         FROM line_bot_grants
         WHERE account_id = ?1
         ORDER BY lower(bot_name) ASC",
    )?;
    let rows = stmt.query_map([account_id], |row| {
        Ok(BotGrant {
            bot_name: row.get(0)?,
            access: row.get(1)?,
            allow_groups: row.get::<_, i64>(2)? != 0,
            chat_allowlist: parse_allowlist_json(row.get(3)?),
            updated_ms: row.get(4)?,
        })
    })?;
    rows.collect()
}

fn load_draft_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboundDraft> {
    Ok(OutboundDraft {
        id: row.get(0)?,
        account_id: row.get(1)?,
        bot_name: row.get(2)?,
        chat_id: row.get(3)?,
        recipient_name: row.get(4)?,
        body: row.get(5)?,
        reply_to: row.get(6)?,
        status: row.get(7)?,
        card_id: row.get(8)?,
        provider_msg_id: row.get(9)?,
        decided_by: row.get(10)?,
        sent_ms: row.get(11)?,
        error: row.get(12)?,
        created_ms: row.get(13)?,
        updated_ms: row.get(14)?,
    })
}

fn load_pending_drafts(db: &Connection, account_id: &str) -> rusqlite::Result<Vec<OutboundDraft>> {
    let mut stmt = db.prepare(
        "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
         FROM line_drafts
         WHERE account_id = ?1 AND status IN ('pending', 'approved')
         ORDER BY created_ms DESC
         LIMIT 50",
    )?;
    let rows = stmt.query_map([account_id], load_draft_row)?;
    rows.collect()
}

fn load_account_summary(
    db: &Connection,
    mgr: &LineManager,
    account_id: &str,
) -> rusqlite::Result<Option<AccountSummary>> {
    let row = db
        .query_row(
            "SELECT id, mode, label, bot_user_id, basic_id, display_name, channel_id, webhook_url,
                    bridge_config_json, status, enabled, ingest_groups, last_connected_ms,
                    last_sync_ms, last_webhook_ms, last_error, created_ms, updated_ms
             FROM line_accounts WHERE id = ?1",
            [account_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, i64>(10)? != 0,
                    r.get::<_, i64>(11)? != 0,
                    r.get::<_, Option<i64>>(12)?,
                    r.get::<_, Option<i64>>(13)?,
                    r.get::<_, Option<i64>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                    r.get::<_, i64>(16)?,
                    r.get::<_, i64>(17)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        mode,
        label,
        bot_user_id,
        basic_id,
        display_name,
        channel_id,
        webhook_url,
        bridge_json,
        mut status,
        enabled,
        ingest_groups,
        last_connected_ms,
        last_sync_ms,
        last_webhook_ms,
        mut last_error,
        created_ms,
        updated_ms,
    )) = row
    else {
        return Ok(None);
    };

    let chat_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM line_chats WHERE account_id = ?1",
        [&id],
        |r| r.get(0),
    )?;
    let message_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM line_messages WHERE account_id = ?1",
        [&id],
        |r| r.get(0),
    )?;
    let grants = load_account_grants(db, &id)?;
    let pending_drafts = load_pending_drafts(db, &id)?;
    let bridge_cfg: Option<BridgeConfig> = bridge_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    let live = mgr.live_state(&id);
    let mut qr = None;
    let mut qr_expires_ms = None;
    if let Some(live_state) = live {
        if !live_state.status.is_empty() && enabled {
            status = live_state.status;
        }
        if live_state.last_error.is_some() {
            last_error = live_state.last_error;
        }
        qr = live_state.qr;
        qr_expires_ms = live_state.qr_expires_ms;
    }

    Ok(Some(AccountSummary {
        webhook_path: format!("/api/integrations/line/accounts/{id}/webhook"),
        id,
        mode,
        label,
        bot_user_id,
        basic_id,
        display_name,
        channel_id,
        webhook_url,
        status,
        enabled,
        ingest_groups,
        last_connected_ms,
        last_sync_ms,
        last_webhook_ms,
        last_error,
        created_ms,
        updated_ms,
        chat_count,
        message_count,
        qr,
        qr_expires_ms,
        bridge_url: bridge_cfg.as_ref().and_then(|c| c.bridge_url.clone()),
        session_mode: bridge_cfg.as_ref().map(|c| c.session_mode.clone()),
        bridge_has_session: bridge_cfg.as_ref().is_some_and(|c| c.has_session),
        grants,
        pending_drafts,
    }))
}

fn list_all_accounts(
    db: &Connection,
    mgr: &LineManager,
) -> rusqlite::Result<Vec<AccountSummary>> {
    let mut stmt = db.prepare("SELECT id FROM line_accounts ORDER BY created_ms ASC, id ASC")?;
    let ids: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(summary) = load_account_summary(db, mgr, &id)? {
            out.push(summary);
        }
    }
    Ok(out)
}

fn list_workspace_bots(db: &Connection) -> Vec<String> {
    let Ok(mut stmt) = db.prepare("SELECT name FROM bots ORDER BY main DESC, lower(name) ASC") else {
        return Vec::new();
    };
    stmt.query_map([], |r| r.get::<_, String>(0))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect()
}

// ---------------------------------------------------------------------------
// Account lifecycle (connect, patch, disconnect, delete, test, sync)
// ---------------------------------------------------------------------------

pub(crate) async fn connect_messaging_api_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<LineManager>,
    channel_access_token: &str,
    channel_secret: &str,
    label: Option<&str>,
    channel_id: Option<&str>,
    webhook_url: Option<&str>,
    ingest_groups: bool,
) -> Result<AccountSummary, (StatusCode, String)> {
    let token = validate_channel_access_token(channel_access_token)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let secret = validate_channel_secret(channel_secret)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let validated_webhook = match webhook_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_webhook_url(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
        None => None,
    };
    let clean_channel_id = channel_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64 && !s.chars().any(char::is_control))
        .map(str::to_owned);

    let info = mgr
        .messaging_api_bot_info(&token)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let final_label = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_label(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => {
            if !info.display_name.trim().is_empty() {
                info.display_name.trim().to_owned()
            } else if let Some(ref bid) = info.basic_id {
                bid.clone()
            } else {
                "LINE Official Account".to_owned()
            }
        }
    };

    let account_id = format!("ln_{}", random_hex_id());
    let vault_key = vault_key_for_account(&account_id);
    save_account_secret(
        history,
        vault,
        &vault_key,
        &AccountSecret::MessagingApi {
            channel_access_token: token,
            channel_secret: secret,
        },
    )
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let ts = now();
    let db = history.db().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.".to_owned(),
        )
    })?;
    if let Err(err) = db.execute(
        "INSERT INTO line_accounts
            (id, mode, label, bot_user_id, basic_id, display_name, channel_id, webhook_url,
             vault_token_key, status, enabled, ingest_groups, last_connected_ms, created_ms, updated_ms)
         VALUES (?1, 'messaging_api', ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'connected', 1, ?9, ?10, ?10, ?10)",
        params![
            account_id,
            final_label,
            info.user_id,
            info.basic_id,
            if info.display_name.trim().is_empty() {
                None
            } else {
                Some(info.display_name.as_str())
            },
            clean_channel_id,
            validated_webhook,
            vault_key,
            if ingest_groups { 1 } else { 0 },
            ts,
        ],
    ) {
        let _ = delete_account_secret(history, vault, &vault_key);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not save LINE account: {err}"),
        ));
    }
    history.notify_changed();
    load_account_summary(&db, mgr, &account_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reload LINE account.".to_owned(),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Saved LINE account disappeared.".to_owned(),
            )
        })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn connect_browser_bridge_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<LineManager>,
    label: Option<&str>,
    bridge_url: Option<&str>,
    bridge_token: Option<&str>,
    session_mode: Option<&str>,
    session_token: Option<&str>,
    ingest_groups: bool,
) -> Result<AccountSummary, (StatusCode, String)> {
    let validated_bridge = match bridge_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_bridge_url(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
        None => None,
    };
    if validated_bridge.is_none()
        && let Some(env_url) = LineManager::default_bridge_url()
    {
        validate_bridge_url(&env_url).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    }
    let clean_session_mode = validate_session_mode(session_mode.unwrap_or("browser_box"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let final_label = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_label(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => "LINE Personal".to_owned(),
    };
    let clean_bridge_token = bridge_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let clean_session_token = session_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let config = BridgeConfig {
        bridge_url: validated_bridge,
        session_mode: clean_session_mode,
        has_session: clean_session_token.is_some(),
    };
    let config_json = serde_json::to_string(&config).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not serialize LINE bridge configuration.".to_owned(),
        )
    })?;

    let account_id = format!("ln_{}", random_hex_id());
    let vault_key = vault_key_for_account(&account_id);
    let secret = AccountSecret::BrowserBridge {
        bridge_token: clean_bridge_token,
        session_token: clean_session_token,
    };
    save_account_secret(history, vault, &vault_key, &secret)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let start_outcome = mgr.bridge_start_session(&account_id, &config, &secret).await;
    let ts = now();
    let connected_ms = if start_outcome.status == "connected" {
        Some(ts)
    } else {
        None
    };

    let db = history.db().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.".to_owned(),
        )
    })?;
    if let Err(err) = db.execute(
        "INSERT INTO line_accounts
            (id, mode, label, bot_user_id, display_name, vault_token_key, bridge_config_json,
             status, enabled, ingest_groups, last_connected_ms, last_error, created_ms, updated_ms)
         VALUES (?1, 'browser_bridge', ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10, ?11, ?11)",
        params![
            account_id,
            final_label,
            start_outcome.bot_user_id,
            start_outcome.display_name,
            vault_key,
            config_json,
            start_outcome.status,
            if ingest_groups { 1 } else { 0 },
            connected_ms,
            start_outcome.last_error,
            ts,
        ],
    ) {
        let _ = delete_account_secret(history, vault, &vault_key);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not save LINE bridge account: {err}"),
        ));
    }

    if config.bridge_url.is_some() || LineManager::default_bridge_url().is_some() {
        mgr.start_poller(&account_id, vault.cloned());
    }
    history.notify_changed();
    load_account_summary(&db, mgr, &account_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reload LINE account.".to_owned(),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Saved LINE account disappeared.".to_owned(),
            )
        })
}

pub(crate) async fn delete_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<LineManager>,
    account_id: &str,
) -> Result<bool, (StatusCode, String)> {
    let existing: Option<(String, Option<String>, Option<String>)> = {
        let db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.".to_owned(),
            )
        })?;
        db.query_row(
            "SELECT mode, vault_token_key, bridge_config_json FROM line_accounts WHERE id = ?1",
            [account_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not inspect LINE account.".to_owned(),
            )
        })?
    };
    let Some((mode, vault_key, bridge_json)) = existing else {
        return Err((StatusCode::NOT_FOUND, "LINE account not found.".to_owned()));
    };

    mgr.stop_poller(account_id);
    mgr.clear_live_state(account_id);

    if mode == "browser_bridge"
        && let Some(ref key) = vault_key
    {
        let bridge_token = load_account_secret(history, vault, key)
            .ok()
            .flatten()
            .and_then(|sec| match sec {
                AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                AccountSecret::MessagingApi { .. } => None,
            });
        let config: BridgeConfig = bridge_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        mgr.bridge_logout_remote(account_id, &config, bridge_token.as_deref())
            .await;
    }

    // Strict Vault error propagation: if credential removal fails, abort before dropping the row.
    if let Some(ref key) = vault_key {
        delete_account_secret(history, vault, key)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }

    let deleted = {
        let db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.".to_owned(),
            )
        })?;
        db.execute("DELETE FROM line_accounts WHERE id = ?1", [account_id])
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not delete LINE account.".to_owned(),
                )
            })?
            > 0
    };
    if deleted {
        history.notify_changed();
    }
    Ok(deleted)
}

// ---------------------------------------------------------------------------
// Inbound webhook ingestion (HMAC-SHA256 verified)
// ---------------------------------------------------------------------------

pub(crate) fn ingest_webhook_payload(
    history: &History,
    vault: Option<&Vault>,
    account_id: &str,
    signature_header: Option<&str>,
    raw_body: &[u8],
) -> Result<(usize, usize), (StatusCode, String)> {
    let Some(sig) = signature_header.filter(|s| !s.trim().is_empty()) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Missing X-Line-Signature header.".to_owned(),
        ));
    };

    let (mode, vault_key, enabled, ingest_groups) = {
        let db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.".to_owned(),
            )
        })?;
        let row: Option<(String, Option<String>, bool, bool)> = db
            .query_row(
                "SELECT mode, vault_token_key, enabled, ingest_groups FROM line_accounts WHERE id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get::<_, i64>(2)? != 0,
                        r.get::<_, i64>(3)? != 0,
                    ))
                },
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not load LINE account.".to_owned(),
                )
            })?;
        let Some(found) = row else {
            return Err((StatusCode::NOT_FOUND, "LINE account not found.".to_owned()));
        };
        found
    };

    if mode != "messaging_api" {
        return Err((
            StatusCode::BAD_REQUEST,
            "LINE webhooks are only supported for Official Messaging API accounts.".to_owned(),
        ));
    }
    if !enabled {
        return Err((
            StatusCode::FORBIDDEN,
            "LINE account is disabled.".to_owned(),
        ));
    }
    let vault_key = vault_key.ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            "LINE account has no stored channel secret.".to_owned(),
        )
    })?;
    let secret = load_account_secret(history, vault, &vault_key)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                "LINE channel secret not found in secure storage.".to_owned(),
            )
        })?;
    let channel_secret = match secret {
        AccountSecret::MessagingApi { channel_secret, .. } => channel_secret,
        AccountSecret::BrowserBridge { .. } => {
            return Err((
                StatusCode::BAD_REQUEST,
                "LINE account credentials do not match Messaging API mode.".to_owned(),
            ));
        }
    };

    if !verify_webhook_signature(&channel_secret, raw_body, sig) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Invalid X-Line-Signature.".to_owned(),
        ));
    }

    let batch = parse_webhook_events(raw_body).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let ts = now();
    let mut stored_count = 0usize;
    let mut newly_inserted = Vec::new();
    {
        let mut db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.".to_owned(),
            )
        })?;
        let tx = db.transaction().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not start LINE webhook transaction.".to_owned(),
            )
        })?;
        let still_enabled: bool = tx
            .query_row(
                "SELECT enabled FROM line_accounts WHERE id = ?1",
                [account_id],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not verify LINE account state.".to_owned(),
                )
            })?
            .unwrap_or(false);
        if !still_enabled {
            return Err((
                StatusCode::FORBIDDEN,
                "LINE account is disabled.".to_owned(),
            ));
        }
        for msg in batch.messages {
            let outcome = upsert_message_row(&tx, account_id, &msg, ingest_groups).map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not store LINE webhook message.".to_owned(),
                )
            })?;
            if outcome.stored {
                stored_count += 1;
            }
            if outcome.inserted && !msg.from_me {
                newly_inserted.push(msg);
            }
        }
        tx.execute(
            "UPDATE line_accounts
             SET bot_user_id = COALESCE(bot_user_id, ?2),
                 last_webhook_ms = ?3,
                 last_connected_ms = COALESCE(last_connected_ms, ?3),
                 status = 'connected',
                 last_error = NULL,
                 updated_ms = ?3
             WHERE id = ?1 AND enabled = 1",
            params![account_id, batch.destination, ts],
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update LINE webhook timestamp.".to_owned(),
            )
        })?;
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit LINE webhook transaction.".to_owned(),
            )
        })?;
    }

    if stored_count > 0 {
        history.notify_changed();
    }
    let triggered = fire_inbound_triggers(history, account_id, &newly_inserted);
    Ok((stored_count, triggered))
}

// ---------------------------------------------------------------------------
// HTTP handlers
// ---------------------------------------------------------------------------

async fn list_accounts_http(State(w): State<Workspace>) -> Response {
    let mgr = manager_for(&w.history);
    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let accounts = match list_all_accounts(&db, &mgr) {
        Ok(list) => list,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load LINE accounts.",
            );
        }
    };
    let bots = list_workspace_bots(&db);
    let bridge_ready = LineManager::default_bridge_url().is_some()
        || accounts.iter().any(|a| a.bridge_url.is_some());
    Json(AccountsResponse {
        accounts,
        bots,
        vault_configured: w.vault.is_some(),
        messaging_api_ready: true,
        bridge_ready,
        bridge_hint: (!bridge_ready).then(|| BROWSER_BRIDGE_HINT.to_owned()),
    })
    .into_response()
}

async fn create_account_http(
    State(w): State<Workspace>,
    Json(body): Json<CreateAccountBody>,
) -> Response {
    let mgr = manager_for(&w.history);
    let mode = match validate_mode(body.mode.as_deref().unwrap_or("messaging_api")) {
        Ok(m) => m,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };
    let ingest_groups = body.ingest_groups.unwrap_or(true);
    let result = match mode {
        "messaging_api" => {
            let Some(token) = body.channel_access_token.as_deref() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "channel_access_token is required for Official LINE Messaging API accounts.",
                );
            };
            let Some(secret) = body.channel_secret.as_deref() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "channel_secret is required for Official LINE Messaging API accounts.",
                );
            };
            connect_messaging_api_account(
                &w.history,
                w.vault.as_ref(),
                &mgr,
                token,
                secret,
                body.label.as_deref(),
                body.channel_id.as_deref(),
                body.webhook_url.as_deref(),
                ingest_groups,
            )
            .await
        }
        "browser_bridge" => {
            connect_browser_bridge_account(
                &w.history,
                w.vault.as_ref(),
                &mgr,
                body.label.as_deref(),
                body.bridge_url.as_deref(),
                body.bridge_token.as_deref(),
                body.session_mode.as_deref(),
                body.session_token.as_deref(),
                ingest_groups,
            )
            .await
        }
        _ => unreachable!(),
    };
    match result {
        Ok(account) => (StatusCode::CREATED, Json(account)).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn patch_account_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<PatchAccountBody>,
) -> Response {
    let mgr = manager_for(&w.history);
    let existing: Option<(String, Option<String>, Option<String>, bool)> = {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        match db
            .query_row(
                "SELECT mode, vault_token_key, bridge_config_json, enabled FROM line_accounts WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)),
            )
            .optional()
        {
            Ok(row) => row,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read LINE account.",
                );
            }
        }
    };
    let Some((mode, vault_key, bridge_json, current_enabled)) = existing else {
        return json_error(StatusCode::NOT_FOUND, "LINE account not found.");
    };

    let new_label = match body.label {
        Some(ref raw) => match validate_label(raw) {
            Ok(v) => Some(v),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };
    let new_webhook = match body.webhook_url {
        Some(ref raw) if raw.trim().is_empty() => Some(None),
        Some(ref raw) => match validate_webhook_url(raw) {
            Ok(v) => Some(Some(v)),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };

    let mut updated_bot_info: Option<crate::line_runtime::BotInfo> = None;
    let mut updated_bridge_json: Option<String> = None;
    let mut saved_secret = false;
    let key_name = vault_key.unwrap_or_else(|| vault_key_for_account(&id));
    let mut effective_bridge_cfg: BridgeConfig = bridge_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let mut effective_bridge_token: Option<Option<String>> = None;

    if mode == "messaging_api"
        && (body.channel_access_token.is_some() || body.channel_secret.is_some())
    {
        let current = match load_account_secret(&w.history, w.vault.as_ref(), &key_name) {
            Ok(sec) => sec,
            Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
        };
        let (old_token, old_secret) = match current {
            Some(AccountSecret::MessagingApi {
                channel_access_token,
                channel_secret,
            }) => (Some(channel_access_token), Some(channel_secret)),
            _ => (None, None),
        };
        let next_token = match body.channel_access_token {
            Some(ref raw) => match validate_channel_access_token(raw) {
                Ok(t) => t,
                Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
            },
            None => match old_token {
                Some(t) => t,
                None => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "channel_access_token is missing from stored credentials.",
                    );
                }
            },
        };
        let next_secret = match body.channel_secret {
            Some(ref raw) => match validate_channel_secret(raw) {
                Ok(s) => s,
                Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
            },
            None => match old_secret {
                Some(s) => s,
                None => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "channel_secret is missing from stored credentials.",
                    );
                }
            },
        };
        if body.channel_access_token.is_some() {
            match mgr.messaging_api_bot_info(&next_token).await {
                Ok(info) => updated_bot_info = Some(info),
                Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
            }
        }
        if let Err(err) = save_account_secret(
            &w.history,
            w.vault.as_ref(),
            &key_name,
            &AccountSecret::MessagingApi {
                channel_access_token: next_token,
                channel_secret: next_secret,
            },
        ) {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
        }
        saved_secret = true;
    } else if mode == "browser_bridge" {
        if body.bridge_url.is_some() || body.session_mode.is_some() {
            if let Some(ref raw_url) = body.bridge_url {
                if raw_url.trim().is_empty() {
                    effective_bridge_cfg.bridge_url = None;
                } else {
                    match validate_bridge_url(raw_url) {
                        Ok(valid) => effective_bridge_cfg.bridge_url = Some(valid),
                        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                    }
                }
            }
            if let Some(ref raw_mode) = body.session_mode {
                match validate_session_mode(raw_mode) {
                    Ok(m) => effective_bridge_cfg.session_mode = m,
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                }
            }
            match serde_json::to_string(&effective_bridge_cfg) {
                Ok(serialized) => updated_bridge_json = Some(serialized),
                Err(_) => {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not serialize LINE bridge configuration.",
                    );
                }
            }
        }
        if let Some(ref raw_tok) = body.bridge_token {
            let existing_session =
                match load_account_secret(&w.history, w.vault.as_ref(), &key_name) {
                    Ok(sec) => sec.and_then(|sec| match sec {
                        AccountSecret::BrowserBridge { session_token, .. } => session_token,
                        AccountSecret::MessagingApi { .. } => None,
                    }),
                    Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
                };
            let next_tok = (!raw_tok.trim().is_empty()).then(|| raw_tok.trim().to_owned());
            if let Err(err) = save_account_secret(
                &w.history,
                w.vault.as_ref(),
                &key_name,
                &AccountSecret::BrowserBridge {
                    bridge_token: next_tok.clone(),
                    session_token: existing_session,
                },
            ) {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
            }
            saved_secret = true;
            effective_bridge_token = Some(next_tok);
        }
    }

    let mut bridge_enable_outcome: Option<Result<crate::line_runtime::BridgeStartOutcome, String>> =
        None;
    if mode == "browser_bridge" && body.enabled == Some(true) {
        if effective_bridge_cfg.bridge_url.is_none() && LineManager::default_bridge_url().is_none()
        {
            return json_error(StatusCode::BAD_REQUEST, BROWSER_BRIDGE_HINT);
        }
        let bridge_token = match effective_bridge_token {
            Some(tok) => tok,
            None => match load_account_secret(&w.history, w.vault.as_ref(), &key_name) {
                Ok(sec) => sec.and_then(|s| match s {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    AccountSecret::MessagingApi { .. } => None,
                }),
                Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
            },
        };
        bridge_enable_outcome = Some(
            mgr.bridge_status(&id, &effective_bridge_cfg, bridge_token.as_deref())
                .await,
        );
    }

    let next_enabled = body.enabled.unwrap_or(current_enabled);
    let ts = now();
    let Ok(mut db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let Ok(tx) = db.transaction() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not start LINE account update transaction.",
        );
    };
    if let Some(ref lbl) = new_label {
        if tx
            .execute(
                "UPDATE line_accounts SET label = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, lbl, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update LINE account label.",
            );
        }
    }
    if let Some(ingest) = body.ingest_groups {
        if tx
            .execute(
                "UPDATE line_accounts SET ingest_groups = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, if ingest { 1 } else { 0 }, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update LINE group ingestion setting.",
            );
        }
    }
    if let Some(wh) = new_webhook {
        if tx
            .execute(
                "UPDATE line_accounts SET webhook_url = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, wh, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update LINE webhook URL.",
            );
        }
    }
    if saved_secret {
        if tx
            .execute(
                "UPDATE line_accounts
                 SET vault_token_key = COALESCE(?2, vault_token_key), updated_ms = ?3
                 WHERE id = ?1",
                params![id, key_name, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not persist LINE credential key.",
            );
        }
    }
    if let Some(ref info) = updated_bot_info {
        let res = if next_enabled {
            tx.execute(
                "UPDATE line_accounts
                 SET bot_user_id = ?2, basic_id = ?3, display_name = ?4,
                     vault_token_key = COALESCE(?5, vault_token_key),
                     status = 'connected', last_error = NULL, last_connected_ms = ?6, updated_ms = ?6
                 WHERE id = ?1",
                params![id, info.user_id, info.basic_id, info.display_name, key_name, ts],
            )
        } else {
            tx.execute(
                "UPDATE line_accounts
                 SET bot_user_id = ?2, basic_id = ?3, display_name = ?4,
                     vault_token_key = COALESCE(?5, vault_token_key),
                     updated_ms = ?6
                 WHERE id = ?1",
                params![id, info.user_id, info.basic_id, info.display_name, key_name, ts],
            )
        };
        if res.is_err() {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update LINE bot details.",
            );
        }
    }
    if let Some(ref cfg_json) = updated_bridge_json {
        if tx
            .execute(
                "UPDATE line_accounts SET bridge_config_json = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, cfg_json, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update LINE bridge configuration.",
            );
        }
    }
    if let Some(en) = body.enabled {
        let res = if !en {
            tx.execute(
                "UPDATE line_accounts SET enabled = 0, status = 'disconnected', updated_ms = ?2 WHERE id = ?1",
                params![id, ts],
            )
        } else if mode == "browser_bridge" {
            match bridge_enable_outcome.as_ref() {
                Some(Ok(out)) => {
                    let connected_ms = (out.status == "connected").then_some(ts);
                    tx.execute(
                        "UPDATE line_accounts
                         SET enabled = 1,
                             status = ?2,
                             display_name = COALESCE(?3, display_name),
                             bot_user_id = COALESCE(?4, bot_user_id),
                             last_connected_ms = COALESCE(?5, last_connected_ms),
                             last_error = ?6,
                             updated_ms = ?7
                         WHERE id = ?1",
                        params![
                            id,
                            out.status,
                            out.display_name,
                            out.bot_user_id,
                            connected_ms,
                            out.last_error,
                            ts
                        ],
                    )
                }
                Some(Err(err)) => tx.execute(
                    "UPDATE line_accounts
                     SET enabled = 1, status = 'error', last_error = ?2, updated_ms = ?3
                     WHERE id = ?1",
                    params![id, err, ts],
                ),
                None => tx.execute(
                    "UPDATE line_accounts
                     SET enabled = 1, status = 'disconnected', updated_ms = ?2
                     WHERE id = ?1",
                    params![id, ts],
                ),
            }
        } else {
            tx.execute(
                "UPDATE line_accounts SET enabled = 1, status = 'connected', updated_ms = ?2 WHERE id = ?1",
                params![id, ts],
            )
        };
        if res.is_err() {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update LINE account status.",
            );
        }
    }
    if tx.commit().is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit LINE account changes.",
        );
    }
    if let Some(en) = body.enabled {
        if !en {
            mgr.stop_poller(&id);
            mgr.clear_live_state(&id);
        } else if mode == "browser_bridge" {
            if let Some(Err(ref err)) = bridge_enable_outcome {
                mgr.set_live_state(
                    &id,
                    crate::line_runtime::LiveState {
                        status: "error".into(),
                        last_error: Some(err.clone()),
                        qr: None,
                        qr_expires_ms: None,
                    },
                );
            }
            mgr.start_poller(&id, w.vault.clone());
        }
    }
    w.history.notify_changed();
    match load_account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "LINE account not found."),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload LINE account.",
        ),
    }
}

async fn delete_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    match delete_account(&w.history, w.vault.as_ref(), &mgr, &id).await {
        Ok(deleted) => Json(json!({ "id": id, "deleted": deleted })).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn test_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    let row: Option<(String, Option<String>, Option<String>)> = {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        db.query_row(
            "SELECT mode, vault_token_key, bridge_config_json FROM line_accounts WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    };
    let Some((mode, vault_key, bridge_json)) = row else {
        return json_error(StatusCode::NOT_FOUND, "LINE account not found.");
    };
    let Some(key) = vault_key else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "LINE account has no stored credentials.",
        );
    };
    let secret = match load_account_secret(&w.history, w.vault.as_ref(), &key) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "LINE credentials not found in secure storage.",
            );
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let ts = now();
    match (mode.as_str(), secret) {
        (
            "messaging_api",
            AccountSecret::MessagingApi {
                channel_access_token,
                ..
            },
        ) => match mgr.messaging_api_bot_info(&channel_access_token).await {
            Ok(info) => {
                if let Ok(db) = w.history.db() {
                    let _ = db.execute(
                        "UPDATE line_accounts
                         SET bot_user_id = ?2, basic_id = ?3, display_name = ?4,
                             status = CASE WHEN enabled = 1 THEN 'connected' ELSE status END,
                             last_connected_ms = ?5, last_error = NULL, updated_ms = ?5
                         WHERE id = ?1",
                        params![id, info.user_id, info.basic_id, info.display_name, ts],
                    );
                    w.history.notify_changed();
                }
                Json(json!({
                    "ok": true,
                    "mode": "messaging_api",
                    "bot_user_id": info.user_id,
                    "basic_id": info.basic_id,
                    "display_name": info.display_name,
                    "status": "connected",
                }))
                .into_response()
            }
            Err(err) => {
                if let Ok(db) = w.history.db() {
                    let _ = db.execute(
                        "UPDATE line_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1",
                        params![id, err, ts],
                    );
                }
                Json(json!({
                    "ok": false,
                    "mode": "messaging_api",
                    "status": "error",
                    "error": err,
                }))
                .into_response()
            }
        },
        (
            "browser_bridge",
            AccountSecret::BrowserBridge { bridge_token, .. },
        ) => {
            let cfg: BridgeConfig = bridge_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            match mgr
                .bridge_status(&id, &cfg, bridge_token.as_deref())
                .await
            {
                Ok(out) => {
                    if let Ok(db) = w.history.db() {
                        let _ = db.execute(
                            "UPDATE line_accounts
                             SET status = CASE WHEN enabled = 1 THEN ?2 ELSE status END,
                                 display_name = COALESCE(?3, display_name),
                                 bot_user_id = COALESCE(?4, bot_user_id),
                                 last_error = ?5, updated_ms = ?6
                             WHERE id = ?1",
                            params![
                                id,
                                out.status,
                                out.display_name,
                                out.bot_user_id,
                                out.last_error,
                                ts
                            ],
                        );
                        w.history.notify_changed();
                    }
                    Json(json!({
                        "ok": out.status == "connected" || out.status == "pairing",
                        "mode": "browser_bridge",
                        "bot_user_id": out.bot_user_id,
                        "display_name": out.display_name,
                        "status": out.status,
                        "error": out.last_error,
                    }))
                    .into_response()
                }
                Err(err) => Json(json!({
                    "ok": false,
                    "mode": "browser_bridge",
                    "status": "error",
                    "error": err,
                }))
                .into_response(),
            }
        }
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "LINE credential type does not match account mode.",
        ),
    }
}

async fn sync_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    let mode_and_enabled: Option<(String, bool, Option<String>)> = {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        db.query_row(
            "SELECT mode, enabled, vault_token_key FROM line_accounts WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    };
    let Some((mode, enabled, vault_key)) = mode_and_enabled else {
        return json_error(StatusCode::NOT_FOUND, "LINE account not found.");
    };
    if !enabled {
        return json_error(
            StatusCode::CONFLICT,
            "LINE account is disconnected. Connect it before syncing.",
        );
    }

    match mode.as_str() {
        "messaging_api" => {
            // Messaging API receives inbound events via webhook; sync verifies channel health.
            let Some(key) = vault_key else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "LINE account has no stored credentials.",
                );
            };
            let secret = match load_account_secret(&w.history, w.vault.as_ref(), &key) {
                Ok(Some(AccountSecret::MessagingApi {
                    channel_access_token,
                    ..
                })) => channel_access_token,
                _ => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "LINE Messaging API credentials not found.",
                    );
                }
            };
            match mgr.messaging_api_bot_info(&secret).await {
                Ok(info) => {
                    let ts = now();
                    if let Ok(db) = w.history.db() {
                        let _ = db.execute(
                            "UPDATE line_accounts
                             SET bot_user_id = ?2, basic_id = ?3, display_name = ?4,
                                 last_sync_ms = ?5, last_connected_ms = ?5,
                                 status = 'connected', last_error = NULL, updated_ms = ?5
                             WHERE id = ?1 AND enabled = 1",
                            params![id, info.user_id, info.basic_id, info.display_name, ts],
                        );
                        w.history.notify_changed();
                    }
                    Json(json!({
                        "ok": true,
                        "account_id": id,
                        "synced_messages": 0,
                        "triggered_events": 0,
                        "note": "Official LINE Messaging API verified; inbound messages arrive via webhook.",
                    }))
                    .into_response()
                }
                Err(err) => json_error(StatusCode::BAD_GATEWAY, err),
            }
        }
        "browser_bridge" => match mgr.sync_bridge_once(&id, w.vault.as_ref()).await {
            Ok(outcome) => Json(json!({
                "ok": true,
                "account_id": id,
                "synced_messages": outcome.synced_messages,
                "triggered_events": outcome.triggered_events,
            }))
            .into_response(),
            Err(err) => json_error(StatusCode::BAD_GATEWAY, err),
        },
        _ => json_error(StatusCode::BAD_REQUEST, "Unsupported LINE account mode."),
    }
}

async fn connect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    let row: Option<(String, Option<String>, Option<String>)> = {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        db.query_row(
            "SELECT mode, vault_token_key, bridge_config_json FROM line_accounts WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    };
    let Some((mode, vault_key, bridge_json)) = row else {
        return json_error(StatusCode::NOT_FOUND, "LINE account not found.");
    };
    let Some(key) = vault_key else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "LINE account has no stored credentials.",
        );
    };
    let secret = match load_account_secret(&w.history, w.vault.as_ref(), &key) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "LINE credentials not found in secure storage.",
            );
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let ts = now();
    match (mode.as_str(), secret) {
        (
            "messaging_api",
            AccountSecret::MessagingApi {
                channel_access_token,
                ..
            },
        ) => {
            let info = match mgr.messaging_api_bot_info(&channel_access_token).await {
                Ok(info) => info,
                Err(err) => return json_error(StatusCode::BAD_GATEWAY, err),
            };
            let Ok(db) = w.history.db() else {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            };
            let _ = db.execute(
                "UPDATE line_accounts
                 SET enabled = 1, status = 'connected', bot_user_id = ?2, basic_id = ?3,
                     display_name = ?4, last_connected_ms = ?5, last_error = NULL, updated_ms = ?5
                 WHERE id = ?1",
                params![id, info.user_id, info.basic_id, info.display_name, ts],
            );
            w.history.notify_changed();
            match load_account_summary(&db, &mgr, &id) {
                Ok(Some(summary)) => Json(summary).into_response(),
                _ => json_error(StatusCode::NOT_FOUND, "LINE account not found."),
            }
        }
        ("browser_bridge", sec @ AccountSecret::BrowserBridge { .. }) => {
            let cfg: BridgeConfig = bridge_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            let outcome = mgr.bridge_start_session(&id, &cfg, &sec).await;
            let Ok(db) = w.history.db() else {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            };
            let connected_ms = (outcome.status == "connected").then_some(ts);
            let _ = db.execute(
                "UPDATE line_accounts
                 SET enabled = 1, status = ?2, display_name = COALESCE(?3, display_name),
                     bot_user_id = COALESCE(?4, bot_user_id),
                     last_connected_ms = COALESCE(?5, last_connected_ms),
                     last_error = ?6, updated_ms = ?7
                 WHERE id = ?1",
                params![
                    id,
                    outcome.status,
                    outcome.display_name,
                    outcome.bot_user_id,
                    connected_ms,
                    outcome.last_error,
                    ts
                ],
            );
            if cfg.bridge_url.is_some() || LineManager::default_bridge_url().is_some() {
                mgr.start_poller(&id, w.vault.clone());
            }
            w.history.notify_changed();
            match load_account_summary(&db, &mgr, &id) {
                Ok(Some(summary)) => Json(summary).into_response(),
                _ => json_error(StatusCode::NOT_FOUND, "LINE account not found."),
            }
        }
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "LINE credential type does not match account mode.",
        ),
    }
}

async fn disconnect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    let existing: Option<(String, Option<String>, Option<String>)> = {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        db.query_row(
            "SELECT mode, vault_token_key, bridge_config_json FROM line_accounts WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    };
    let Some((mode, vault_key, bridge_json)) = existing else {
        return json_error(StatusCode::NOT_FOUND, "LINE account not found.");
    };

    mgr.stop_poller(&id);
    mgr.clear_live_state(&id);
    if mode == "browser_bridge"
        && let Some(ref key) = vault_key
    {
        let bridge_token = load_account_secret(&w.history, w.vault.as_ref(), key)
            .ok()
            .flatten()
            .and_then(|sec| match sec {
                AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                AccountSecret::MessagingApi { .. } => None,
            });
        let cfg: BridgeConfig = bridge_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        mgr.bridge_logout_remote(&id, &cfg, bridge_token.as_deref())
            .await;
    }

    let ts = now();
    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let _ = db.execute(
        "UPDATE line_accounts SET enabled = 0, status = 'disconnected', last_error = NULL, updated_ms = ?2 WHERE id = ?1",
        params![id, ts],
    );
    w.history.notify_changed();
    match load_account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "LINE account not found."),
    }
}

async fn webhook_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let signature = headers
        .get("x-line-signature")
        .and_then(|v| v.to_str().ok());
    match ingest_webhook_payload(&w.history, w.vault.as_ref(), &id, signature, &body) {
        Ok((stored, triggered)) => Json(json!({
            "ok": true,
            "account_id": id,
            "ingested": stored,
            "triggered": triggered,
        }))
        .into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn get_grants_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let exists: bool = db
        .query_row("SELECT 1 FROM line_accounts WHERE id = ?1", [&id], |_| Ok(()))
        .optional()
        .ok()
        .flatten()
        .is_some();
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "LINE account not found.");
    }
    match load_account_grants(&db, &id) {
        Ok(grants) => Json(json!({ "account_id": id, "grants": grants })).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not load LINE grants.",
        ),
    }
}

async fn put_grants_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<PutGrantsBody>,
) -> Response {
    let entries = match body {
        PutGrantsBody::Batch { grants } => grants,
        PutGrantsBody::Single(entry) => vec![entry],
    };
    let mut validated = Vec::with_capacity(entries.len());
    for entry in entries {
        let bot_name = entry.bot_name.trim();
        if bot_name.is_empty()
            || bot_name.chars().count() > 80
            || bot_name.chars().any(char::is_control)
        {
            return json_error(
                StatusCode::BAD_REQUEST,
                "bot_name must be 1 to 80 plain characters.",
            );
        }
        let access = match validate_access(&entry.access) {
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        };
        let allowlist = match validate_chat_allowlist(entry.chat_allowlist) {
            Ok(list) => list,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        };
        validated.push((bot_name.to_owned(), access, entry.allow_groups, allowlist));
    }

    let mgr = manager_for(&w.history);
    let ts = now();
    let Ok(mut db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let exists: bool = db
        .query_row("SELECT 1 FROM line_accounts WHERE id = ?1", [&id], |_| Ok(()))
        .optional()
        .ok()
        .flatten()
        .is_some();
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "LINE account not found.");
    }
    let Ok(tx) = db.transaction() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not start LINE grants transaction.",
        );
    };
    for (bot_name, access, allow_groups, allowlist) in validated {
        if access == "none" {
            if tx
                .execute(
                    "DELETE FROM line_bot_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                    params![id, bot_name],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not revoke LINE grant.",
                );
            }
        } else {
            let allowlist_json = serialize_allowlist_json(&allowlist);
            if tx
                .execute(
                    "DELETE FROM line_bot_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                    params![id, bot_name],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not replace LINE grant.",
                );
            }
            if tx
                .execute(
                    "INSERT INTO line_bot_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        id,
                        bot_name,
                        access,
                        if allow_groups { 1 } else { 0 },
                        allowlist_json,
                        ts,
                    ],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not save LINE grant.",
                );
            }
        }
    }
    if tx.commit().is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit LINE grants.",
        );
    }
    w.history.notify_changed();
    match load_account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "LINE account not found."),
    }
}

async fn list_chats_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(query): Query<ChatsQuery>,
) -> Response {
    let limit = query
        .limit
        .unwrap_or(DEFAULT_CHATS_LIMIT)
        .clamp(1, MAX_CHATS_LIMIT);
    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let exists: bool = db
        .query_row("SELECT 1 FROM line_accounts WHERE id = ?1", [&id], |_| Ok(()))
        .optional()
        .ok()
        .flatten()
        .is_some();
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "LINE account not found.");
    }
    let Ok(mut stmt) = db.prepare(
        "SELECT chat_id, chat_type, title, is_group, last_message_ms, unread_count
         FROM line_chats
         WHERE account_id = ?1
         ORDER BY COALESCE(last_message_ms, 0) DESC
         LIMIT ?2",
    ) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not query LINE chats.",
        );
    };
    let rows: Vec<Value> = stmt
        .query_map(params![id, limit as i64], |r| {
            Ok(json!({
                "chat_id": r.get::<_, String>(0)?,
                "chat_type": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "is_group": r.get::<_, i64>(3)? != 0,
                "last_message_ms": r.get::<_, Option<i64>>(4)?,
                "unread_count": r.get::<_, i64>(5)?,
            }))
        })
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    Json(json!({ "account_id": id, "chats": rows })).into_response()
}

async fn list_messages_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(query): Query<MessagesQuery>,
) -> Response {
    let chat_id = match validate_chat_id(&query.chat_id) {
        Ok(c) => c,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_READ_LIMIT)
        .clamp(1, MAX_READ_LIMIT);
    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let Ok(mut stmt) = db.prepare(
        "SELECT id, sender_id, sender_name, from_me, body, media_type, reply_to_message_id, timestamp_ms
         FROM line_messages
         WHERE account_id = ?1 AND chat_id = ?2
         ORDER BY timestamp_ms DESC
         LIMIT ?3",
    ) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not query LINE messages.",
        );
    };
    let mut messages: Vec<Value> = stmt
        .query_map(params![id, chat_id, limit as i64], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "sender_id": r.get::<_, String>(1)?,
                "sender_name": r.get::<_, String>(2)?,
                "from_me": r.get::<_, i64>(3)? != 0,
                "body": r.get::<_, String>(4)?,
                "media_type": r.get::<_, Option<String>>(5)?,
                "reply_to_message_id": r.get::<_, Option<String>>(6)?,
                "timestamp_ms": r.get::<_, i64>(7)?,
            }))
        })
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    messages.reverse();
    Json(json!({ "account_id": id, "chat_id": chat_id, "messages": messages })).into_response()
}

async fn list_drafts_http(
    State(w): State<Workspace>,
    Query(query): Query<DraftsQuery>,
) -> Response {
    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let drafts: Vec<OutboundDraft> = if let Some(account_id) = query.account_id {
        let Ok(mut stmt) = db.prepare(
            "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                    status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
             FROM line_drafts WHERE account_id = ?1 ORDER BY created_ms DESC LIMIT 100",
        ) else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not list LINE drafts.",
            );
        };
        stmt.query_map([account_id], load_draft_row)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect()
    } else {
        let Ok(mut stmt) = db.prepare(
            "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                    status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
             FROM line_drafts ORDER BY created_ms DESC LIMIT 100",
        ) else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not list LINE drafts.",
            );
        };
        stmt.query_map([], load_draft_row)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect()
    };
    Json(json!({ "drafts": drafts })).into_response()
}

async fn approve_draft_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    match approve_draft(&w.history, w.vault.as_ref(), &mgr, &id).await {
        Ok(draft) => Json(draft).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn reject_draft_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Option<Json<RejectDraftBody>>,
) -> Response {
    let payload = body.map(|Json(b)| b).unwrap_or_default();
    match reject_draft(
        &w.history,
        &id,
        payload.reason.as_deref(),
        payload.dismiss_approved,
    ) {
        Ok(draft) => Json(draft).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

// ---------------------------------------------------------------------------
// Outbound send guards, approval cards, and draft lifecycle
// ---------------------------------------------------------------------------

fn check_send_guards(
    tx: &Transaction<'_>,
    account_id: &str,
    chat_id: &str,
    draft_id: &str,
    body: &str,
    now_ms: i64,
) -> Result<(), (StatusCode, String)> {
    let target_norm = normalize_dedup_body(body);
    let dedup_cutoff = now_ms.saturating_sub(DEDUP_WINDOW_MS);
    {
        let mut stmt = tx
            .prepare(
                "SELECT body FROM line_drafts
                 WHERE account_id = ?1 AND chat_id = ?2 AND id != ?3
                   AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
                   AND COALESCE(sent_ms, updated_ms) >= ?4",
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not check LINE duplicate guard.".to_owned(),
                )
            })?;
        let recent = stmt
            .query_map(params![account_id, chat_id, draft_id, dedup_cutoff], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not query recent LINE sends.".to_owned(),
                )
            })?;
        for item in recent {
            let prior = item.map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not decode recent LINE sends.".to_owned(),
                )
            })?;
            if normalize_dedup_body(&prior) == target_norm {
                return Err((
                    StatusCode::CONFLICT,
                    "Duplicate LINE message blocked: identical text was sent to this chat within the last 10 minutes."
                        .to_owned(),
                ));
            }
        }
    }

    let rate_cutoff = now_ms.saturating_sub(RATE_LIMIT_WINDOW_MS);
    let total_hour: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM line_drafts
             WHERE account_id = ?1 AND id != ?2
               AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
               AND COALESCE(sent_ms, updated_ms) >= ?3",
            params![account_id, draft_id, rate_cutoff],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check LINE hourly rate limit.".to_owned(),
            )
        })?;
    if total_hour >= RATE_LIMIT_TOTAL_PER_HOUR {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "LINE hourly rate limit exceeded ({RATE_LIMIT_TOTAL_PER_HOUR} messages/hour total)."
            ),
        ));
    }

    let chat_hour: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM line_drafts
             WHERE account_id = ?1 AND chat_id = ?2 AND id != ?3
               AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
               AND COALESCE(sent_ms, updated_ms) >= ?4",
            params![account_id, chat_id, draft_id, rate_cutoff],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check LINE per-chat rate limit.".to_owned(),
            )
        })?;
    if chat_hour >= RATE_LIMIT_PER_CHAT_PER_HOUR {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "LINE per-chat rate limit exceeded ({RATE_LIMIT_PER_CHAT_PER_HOUR} messages/hour to this chat)."
            ),
        ));
    }
    Ok(())
}

fn notify_bot_draft_outcome(db: &Connection, bot_name: &str, text: &str, now_ms: i64) {
    let bot_row: Option<(String, bool)> = db
        .query_row(
            "SELECT id, sleeping FROM bots
             WHERE lower(name) = lower(?1) OR lower(id) = lower(?1) OR lower(agent_name) = lower(?1)
             LIMIT 1",
            [bot_name],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
        )
        .optional()
        .ok()
        .flatten();
    let Some((bot_id, sleeping)) = bot_row else {
        return;
    };
    let (state, detail): (&str, Option<&str>) = if sleeping {
        ("dropped", Some("Skipped while bot is sleeping."))
    } else {
        ("pending", None)
    };
    let _ = db.execute(
        "INSERT INTO bot_outbox (bot, text, cause, state, detail, created_ms, give_up_ms)
         VALUES (?1, ?2, 'notice', ?3, ?4, ?5, ?6)",
        params![bot_id, text, state, detail, now_ms, now_ms + BOT_NOTICE_TTL_MS],
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DraftClaimMode {
    Pending,
    StagedApproved,
}

pub(crate) fn stage_card_approved_draft(
    db: &Connection,
    now_ms: i64,
    approval: &bots::card_life::CardDraftApproval,
) -> rusqlite::Result<()> {
    let linked: Option<(String, String, String)> = db
        .query_row(
            "SELECT id, bot_name, chat_id FROM line_drafts
             WHERE card_id = ?1 AND status = 'pending' LIMIT 1",
            [approval.card_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((draft_id, bot_name, chat_id)) = linked else {
        return Ok(());
    };
    let validated_edit: Option<String> = if let Some(ref raw_edited) = approval.edited_body {
        let recipient_changed = match (&approval.edited_to, &approval.original_to) {
            (Some(edited_to), Some(original_to)) => edited_to.trim() != original_to.trim(),
            _ => false,
        };
        let channel_changed = match (&approval.edited_channel, &approval.original_channel) {
            (Some(edited_ch), Some(original_ch)) => {
                !edited_ch.trim().eq_ignore_ascii_case(original_ch.trim())
            }
            _ => false,
        };
        if recipient_changed || channel_changed {
            let reason = if recipient_changed {
                "Edited draft changed recipient; blocked for safety. Create a new draft for a different chat."
            } else {
                "Edited draft changed channel; blocked for safety."
            };
            db.execute(
                "UPDATE line_drafts
                 SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                 WHERE id = ?1 AND status = 'pending'",
                params![draft_id, reason, now_ms],
            )?;
            let notice = format!(
                "[From SwarmHub] LINE draft #{draft_id} to {chat_id} was NOT sent: {reason}"
            );
            notify_bot_draft_outcome(db, &bot_name, &notice, now_ms);
            return Ok(());
        }
        match validate_draft_body(raw_edited) {
            Ok(body) => Some(body),
            Err(reason) => {
                db.execute(
                    "UPDATE line_drafts
                     SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![draft_id, reason, now_ms],
                )?;
                let notice = format!(
                    "[From SwarmHub] LINE draft #{draft_id} to {chat_id} was NOT sent: {reason}"
                );
                notify_bot_draft_outcome(db, &bot_name, &notice, now_ms);
                return Ok(());
            }
        }
    } else {
        None
    };

    if let Some(final_body) = validated_edit {
        db.execute(
            "UPDATE line_drafts
             SET status = 'approved', body = ?2, decided_by = 'operator', error = NULL, updated_ms = ?3
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, final_body, now_ms],
        )?;
    } else {
        db.execute(
            "UPDATE line_drafts
             SET status = 'approved', decided_by = 'operator', error = NULL, updated_ms = ?2
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, now_ms],
        )?;
    }
    Ok(())
}

pub(crate) fn ready_approved_draft_ids(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT id FROM line_drafts
         WHERE status = 'approved' AND error IS NULL
         ORDER BY updated_ms ASC, created_ms ASC",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}

async fn execute_draft_update_with_retry<F>(
    history: &History,
    draft_id: &str,
    action: &str,
    mut f: F,
) -> Result<(), String>
where
    F: FnMut(&Connection) -> rusqlite::Result<usize>,
{
    let mut last_err = String::new();
    for attempt in 0..3 {
        let res: Result<usize, String> = match history.db() {
            Ok(db) => f(&db).map_err(|err| err.to_string()),
            Err(_) => Err("Could not open workspace history.".to_owned()),
        };
        match res {
            Ok(_) => return Ok(()),
            Err(err) => {
                last_err = err;
                eprintln!(
                    "LINE draft #{draft_id}: failed to persist {action} (attempt {}/3): {last_err}",
                    attempt + 1
                );
                if attempt < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(
                        25 * (attempt as u64 + 1),
                    ))
                    .await;
                }
            }
        }
    }
    Err(last_err)
}

#[allow(clippy::too_many_arguments)]
async fn execute_claimed_draft(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<LineManager>,
    draft_id: &str,
    decided_by: &str,
    notify_bot: bool,
    claim_mode: DraftClaimMode,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let _dispatch_guard = DraftDispatchGuard::acquire(draft_id).ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "LINE draft is already being dispatched.".to_owned(),
        )
    })?;

    let ts = now();
    let (draft, sender_id, sender_name, final_body, is_group) = {
        let mut db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.".to_owned(),
            )
        })?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not start LINE draft claim transaction.".to_owned(),
                )
            })?;
        let draft: Option<OutboundDraft> = tx
            .query_row(
                "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                        status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
                 FROM line_drafts WHERE id = ?1",
                [draft_id],
                load_draft_row,
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read LINE draft.".to_owned(),
                )
            })?;
        let Some(draft) = draft else {
            return Err((StatusCode::NOT_FOUND, "LINE draft not found.".to_owned()));
        };
        let expected_status = match claim_mode {
            DraftClaimMode::Pending => "pending",
            DraftClaimMode::StagedApproved => "approved",
        };
        if draft.status != expected_status
            || (claim_mode == DraftClaimMode::StagedApproved && draft.error.is_some())
        {
            return Err((
                StatusCode::CONFLICT,
                format!("LINE draft is already '{}'.", draft.status),
            ));
        }

        let (sender_id, sender_name): (String, String) = tx
            .query_row(
                "SELECT COALESCE(bot_user_id, id), COALESCE(display_name, label)
                 FROM line_accounts WHERE id = ?1",
                [&draft.account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read LINE account.".to_owned(),
                )
            })?
            .ok_or_else(|| (StatusCode::NOT_FOUND, "LINE account not found.".to_owned()))?;

        let final_body = validate_draft_body(&draft.body).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        if let Err((status, reason)) =
            check_send_guards(&tx, &draft.account_id, &draft.chat_id, &draft.id, &final_body, ts)
        {
            if claim_mode == DraftClaimMode::StagedApproved {
                if let Err(err) = tx.execute(
                    "UPDATE line_drafts SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![draft.id, reason, ts],
                ) {
                    eprintln!("LINE draft #{}: could not persist guard failure: {err}", draft.id);
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not persist LINE draft failure.".to_owned(),
                    ));
                }
                if notify_bot {
                    let notice = format!(
                        "[From SwarmHub] LINE draft #{} to {} was NOT sent: {reason}",
                        draft.id, draft.chat_id
                    );
                    notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, ts);
                }
                if let Err(err) = tx.commit() {
                    eprintln!("LINE draft #{}: could not commit guard failure: {err}", draft.id);
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not commit LINE draft failure.".to_owned(),
                    ));
                }
                history.notify_changed();
            }
            return Err((status, reason));
        }

        let is_group = chat_is_group(&tx, &draft.account_id, &draft.chat_id);
        let changed = match claim_mode {
            DraftClaimMode::Pending => tx.execute(
                "UPDATE line_drafts
                 SET status = 'approved', decided_by = ?2, error = ?3, updated_ms = ?4
                 WHERE id = ?1 AND status = 'pending'",
                params![draft.id, decided_by, IN_FLIGHT_ERROR, ts],
            ),
            DraftClaimMode::StagedApproved => tx.execute(
                "UPDATE line_drafts
                 SET decided_by = COALESCE(decided_by, ?2), error = ?3, updated_ms = ?4
                 WHERE id = ?1 AND status = 'approved' AND error IS NULL",
                params![draft.id, decided_by, IN_FLIGHT_ERROR, ts],
            ),
        }
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not claim LINE draft.".to_owned(),
            )
        })?;
        if changed != 1 {
            return Err((
                StatusCode::CONFLICT,
                "LINE draft was already claimed.".to_owned(),
            ));
        }
        if let Some(card_id) = draft.card_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
            let _ = bots::card_life::close_draft_card(&tx, ts, card_id, "answered", None);
        }
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit LINE draft claim.".to_owned(),
            )
        })?;
        (draft, sender_id, sender_name, final_body, is_group)
    };
    history.notify_changed();

    let send_res = mgr
        .send_message_for_account(
            &draft.account_id,
            vault,
            &draft.chat_id,
            &final_body,
            draft.reply_to.as_deref(),
        )
        .await;

    let done_ts = now();
    match send_res {
        Ok(provider_msg_id) => {
            if let Err(db_err) = execute_draft_update_with_retry(
                history,
                &draft.id,
                "sent status",
                |db| {
                    db.execute(
                        "UPDATE line_drafts
                         SET status = 'sent', provider_msg_id = ?2, sent_ms = ?3, error = NULL, updated_ms = ?3
                         WHERE id = ?1",
                        params![draft.id, provider_msg_id, done_ts],
                    )
                },
            )
            .await
            {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "LINE message sent (id {provider_msg_id}) but could not update draft state: {db_err}"
                    ),
                ));
            }
            let db = history.db().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.".to_owned(),
                )
            })?;
            let outbound_msg = IngestMessage {
                id: provider_msg_id.clone(),
                chat_id: draft.chat_id.clone(),
                chat_type: if is_group { "group".into() } else { "user".into() },
                chat_title: draft.recipient_name.clone(),
                is_group,
                sender_id,
                sender_name,
                from_me: true,
                body: final_body,
                media_type: None,
                reply_to_message_id: draft.reply_to.clone(),
                reply_token: None,
                timestamp_ms: done_ts,
                raw_json: None,
            };
            if let Err(err) = upsert_message_row(&db, &draft.account_id, &outbound_msg, true) {
                eprintln!(
                    "LINE draft #{}: sent message {provider_msg_id} but failed to log outbound message: {err}",
                    draft.id
                );
            }
            if notify_bot {
                let notice = format!(
                    "[From SwarmHub] LINE draft #{} to {} was approved and sent.",
                    draft.id, draft.recipient_name
                );
                notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ts);
            }
            history.notify_changed();
            db.query_row(
                "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                        status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
                 FROM line_drafts WHERE id = ?1",
                [&draft.id],
                load_draft_row,
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not reload sent LINE draft.".to_owned(),
                )
            })
        }
        Err(SendError::NotSent(reason)) => {
            if let Err(db_err) = execute_draft_update_with_retry(
                history,
                &draft.id,
                "failed status",
                |db| {
                    db.execute(
                        "UPDATE line_drafts SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                        params![draft.id, reason, done_ts],
                    )
                },
            )
            .await
            {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "LINE draft failed to send ({reason}) and could not persist failure status: {db_err}"
                    ),
                ));
            }
            if notify_bot {
                if let Ok(db) = history.db() {
                    let notice = format!(
                        "[From SwarmHub] LINE draft #{} to {} failed to send: {reason}",
                        draft.id, draft.recipient_name
                    );
                    notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ts);
                }
            }
            history.notify_changed();
            Err((StatusCode::BAD_GATEWAY, reason))
        }
        Err(SendError::Unconfirmed(reason)) => {
            // Keep status = 'approved' with error set so the operator must verify LINE before retrying.
            let full_err = format!("{UNCONFIRMED_ERROR} ({reason})");
            if let Err(db_err) = execute_draft_update_with_retry(
                history,
                &draft.id,
                "unconfirmed status",
                |db| {
                    db.execute(
                        "UPDATE line_drafts SET status = 'approved', error = ?2, updated_ms = ?3 WHERE id = ?1",
                        params![draft.id, full_err, done_ts],
                    )
                },
            )
            .await
            {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("{full_err} (could not persist unconfirmed status: {db_err})"),
                ));
            }
            if notify_bot {
                if let Ok(db) = history.db() {
                    let notice = format!(
                        "[From SwarmHub] LINE draft #{} to {}: {full_err}",
                        draft.id, draft.recipient_name
                    );
                    notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ts);
                }
            }
            history.notify_changed();
            Err((StatusCode::BAD_GATEWAY, full_err))
        }
    }
}

pub(crate) async fn approve_draft(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<LineManager>,
    draft_id: &str,
) -> Result<OutboundDraft, (StatusCode, String)> {
    execute_claimed_draft(
        history,
        vault,
        mgr,
        draft_id,
        "operator",
        true,
        DraftClaimMode::Pending,
    )
    .await
}

pub(crate) async fn dispatch_card_approved_drafts(
    history: &History,
    vault: Option<Vault>,
    mgr: &Arc<LineManager>,
    draft_ids: Vec<String>,
) {
    for draft_id in draft_ids {
        let _ = execute_claimed_draft(
            history,
            vault.as_ref(),
            mgr,
            &draft_id,
            "operator",
            true,
            DraftClaimMode::StagedApproved,
        )
        .await;
    }
}

pub(crate) fn reject_draft(
    history: &History,
    draft_id: &str,
    reason: Option<&str>,
    dismiss_approved: bool,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let _dispatch_guard = DraftDispatchGuard::acquire(draft_id).ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "LINE draft is already being dispatched.".to_owned(),
        )
    })?;
    let ts = now();
    let mut db = history.db().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.".to_owned(),
        )
    })?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not start LINE draft rejection transaction.".to_owned(),
            )
        })?;
    let draft: Option<OutboundDraft> = tx
        .query_row(
            "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                    status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
             FROM line_drafts WHERE id = ?1",
            [draft_id],
            load_draft_row,
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read LINE draft.".to_owned(),
            )
        })?;
    let Some(draft) = draft else {
        return Err((StatusCode::NOT_FOUND, "LINE draft not found.".to_owned()));
    };
    let has_error = draft
        .error
        .as_deref()
        .is_some_and(|e| !e.trim().is_empty());
    let can_transition = draft.status == "pending"
        || (dismiss_approved && draft.status == "approved" && has_error);
    if !can_transition {
        return Err((
            StatusCode::CONFLICT,
            format!("LINE draft is '{}' and cannot be rejected.", draft.status),
        ));
    }
    let next_status = if dismiss_approved && draft.status == "approved" {
        "cancelled"
    } else {
        "rejected"
    };
    let note = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let changed = tx
        .execute(
            "UPDATE line_drafts
             SET status = ?2, decided_by = 'operator', error = COALESCE(?3, error), updated_ms = ?4
             WHERE id = ?1 AND status = ?5",
            params![draft.id, next_status, note, ts, draft.status],
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update LINE draft.".to_owned(),
            )
        })?;
    if changed != 1 {
        return Err((
            StatusCode::CONFLICT,
            "LINE draft was already acted on.".to_owned(),
        ));
    }
    if let Some(cid) = draft.card_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
        let card_note = note.as_deref().unwrap_or(if next_status == "cancelled" {
            "Dismissed by operator"
        } else {
            "Rejected by operator"
        });
        let _ = bots::card_life::close_draft_card(&tx, ts, cid, "withdrawn", Some(card_note));
    }
    let notice = format!(
        "[From SwarmHub] LINE draft #{} to {} was {next_status}.",
        draft.id, draft.recipient_name
    );
    notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, ts);
    tx.commit().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit LINE draft rejection.".to_owned(),
        )
    })?;
    history.notify_changed();
    db.query_row(
        "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
         FROM line_drafts WHERE id = ?1",
        [&draft.id],
        load_draft_row,
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload LINE draft.".to_owned(),
        )
    })
}

// ---------------------------------------------------------------------------
// Grant resolution, fail-closed allow_groups, SQL-pushed allowlist, FTS5 search
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequiredCapability {
    Read,
    Draft,
    DirectSend,
}

struct ResolvedGrant {
    account_id: String,
    account_label: String,
    account_basic_id: Option<String>,
    account_display_name: Option<String>,
    allow_groups: bool,
    chat_allowlist: Vec<String>,
}

impl ResolvedGrant {
    fn permits_chat(&self, chat_id: &str) -> bool {
        if self.chat_allowlist.is_empty() {
            return true;
        }
        self.chat_allowlist
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(chat_id))
    }
}

fn resolve_bot_grant(
    db: &Connection,
    bot: &bots::Bot,
    requested_account: Option<&str>,
    cap: RequiredCapability,
) -> Result<ResolvedGrant, String> {
    let mut stmt = db
        .prepare(
            "SELECT a.id, a.label, a.basic_id, a.display_name, a.enabled, g.access, g.allow_groups, g.chat_allowlist
             FROM line_accounts a
             JOIN line_bot_grants g ON g.account_id = a.id
             WHERE lower(g.bot_name) = lower(?1) OR lower(g.bot_name) = lower(?2) OR lower(g.bot_name) = lower(?3)
             ORDER BY a.created_ms ASC, a.id ASC",
        )
        .map_err(|_| "Could not query LINE bot grants.".to_owned())?;

    let rows: Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
        bool,
        String,
        bool,
        Vec<String>,
    )> = stmt
        .query_map(params![bot.name, bot.id, bot.agent_name], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get::<_, i64>(4)? != 0,
                r.get(5)?,
                r.get::<_, i64>(6)? != 0,
                parse_allowlist_json(r.get(7)?),
            ))
        })
        .map_err(|_| "Could not read LINE bot grants.".to_owned())?
        .collect::<rusqlite::Result<_>>()
        .map_err(|_| "Could not decode LINE bot grants.".to_owned())?;

    let mut matching: Vec<_> = rows
        .into_iter()
        .filter(|(id, label, basic_id, display_name, _, _, _, _)| {
            let Some(req) = requested_account.map(str::trim).filter(|s| !s.is_empty()) else {
                return true;
            };
            let req_clean = req.trim_start_matches('@');
            id.eq_ignore_ascii_case(req)
                || label.eq_ignore_ascii_case(req)
                || basic_id
                    .as_deref()
                    .is_some_and(|b| b.trim_start_matches('@').eq_ignore_ascii_case(req_clean))
                || display_name
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case(req))
        })
        .collect();

    if matching.is_empty() {
        return Err("Permission denied: this bot does not have access to any matching LINE account.".into());
    }
    if matching.len() > 1 {
        let names: Vec<String> = matching
            .iter()
            .map(|(id, label, _, _, _, _, _, _)| format!("{id} ({label})"))
            .collect();
        return Err(format!(
            "Multiple LINE accounts are granted ({}). Specify account_id.",
            names.join(", ")
        ));
    }

    let (
        account_id,
        account_label,
        account_basic_id,
        account_display_name,
        enabled,
        access,
        allow_groups,
        chat_allowlist,
    ) = matching.remove(0);

    if !enabled {
        return Err(format!(
            "LINE account '{account_label}' is currently disabled."
        ));
    }
    let permitted = match cap {
        RequiredCapability::Read => access_allows_read(&access),
        RequiredCapability::Draft => access_allows_draft(&access),
        RequiredCapability::DirectSend => access_allows_direct_send(&access),
    };
    if !permitted {
        let needed = match cap {
            RequiredCapability::Read => "read, read_draft, or read_send",
            RequiredCapability::Draft => "read_draft, read_send, or send_only",
            RequiredCapability::DirectSend => "read_send or send_only",
        };
        return Err(format!(
            "Permission denied: bot '{}' has LINE access '{access}', which does not allow this action (requires {needed}).",
            bot.name
        ));
    }

    Ok(ResolvedGrant {
        account_id,
        account_label,
        account_basic_id,
        account_display_name,
        allow_groups,
        chat_allowlist,
    })
}

fn lookup_chat_is_group(db: &Connection, account_id: &str, chat_id: &str) -> Option<bool> {
    if is_canonical_line_group_or_room_id(chat_id) {
        return Some(true);
    }
    db.query_row(
        "SELECT is_group, chat_type FROM line_chats WHERE account_id = ?1 AND chat_id = ?2",
        params![account_id, chat_id],
        |row| {
            let is_group = row.get::<_, i64>(0)? != 0;
            let chat_type: String = row.get(1)?;
            Ok(is_group || chat_type != "user")
        },
    )
    .optional()
    .ok()
    .flatten()
}

/// Returns true if `chat_id` is a known group/room OR an unresolved non-DM target.
/// Security invariant (fail closed): when `allow_groups == false`, only a synced non-group chat
/// or a canonical 1:1 LINE user ID (`U<32 hex>`) is permitted; unknown/unresolved targets fail closed.
pub(crate) fn chat_is_group(db: &Connection, account_id: &str, chat_id: &str) -> bool {
    match lookup_chat_is_group(db, account_id, chat_id) {
        Some(is_group) => is_group,
        None => !is_canonical_line_user_id(chat_id),
    }
}

fn append_allowlist_sql(
    grant: &ResolvedGrant,
    chat_id_col: &str,
    sql_params: &mut Vec<rusqlite::types::Value>,
) -> String {
    if grant.chat_allowlist.is_empty() {
        return String::new();
    }
    let mut placeholders = Vec::with_capacity(grant.chat_allowlist.len());
    for allowed in &grant.chat_allowlist {
        let idx = sql_params.len() + 1;
        sql_params.push(rusqlite::types::Value::Text(allowed.to_ascii_lowercase()));
        placeholders.push(format!("?{idx}"));
    }
    format!(" AND lower({chat_id_col}) IN ({})", placeholders.join(", "))
}

fn build_fts_query(raw: &str) -> Result<String, String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|tok| tok.replace('"', "\"\""))
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{tok}\""))
        .collect();
    if tokens.is_empty() {
        return Err("Search query must not be empty.".into());
    }
    if tokens.len() > 24 {
        return Err("Search query has too many terms (max 24).".into());
    }
    Ok(tokens.join(" "))
}

fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn search_line_messages(
    db: &Connection,
    grant: &ResolvedGrant,
    chat_filter: Option<&str>,
    raw_query: &str,
    fts_query: &str,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let mut sql_params: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Text(grant.account_id.clone()),
        rusqlite::types::Value::Integer(if grant.allow_groups { 1 } else { 0 }),
        rusqlite::types::Value::Text(fts_query.to_owned()),
    ];
    let allowlist_clause = append_allowlist_sql(grant, "m.chat_id", &mut sql_params);
    let chat_clause = if let Some(cid) = chat_filter {
        let idx = sql_params.len() + 1;
        sql_params.push(rusqlite::types::Value::Text(cid.to_owned()));
        format!(" AND m.chat_id = ?{idx}")
    } else {
        String::new()
    };
    let limit_idx = sql_params.len() + 1;
    sql_params.push(rusqlite::types::Value::Integer(limit as i64));

    let fts_sql = format!(
        "SELECT m.id, m.chat_id, COALESCE(c.title, m.chat_id), COALESCE(c.is_group, 0),
                m.sender_id, m.sender_name, m.from_me, m.body, m.media_type, m.timestamp_ms
         FROM line_messages_fts f
         JOIN line_messages m ON m.rowid = f.rowid
         LEFT JOIN line_chats c ON c.account_id = m.account_id AND c.chat_id = m.chat_id
         WHERE m.account_id = ?1
           AND (?2 = 1 OR (c.is_group = 0 AND c.chat_type = 'user'))
           AND line_messages_fts MATCH ?3
           {allowlist_clause}
           {chat_clause}
         ORDER BY m.timestamp_ms DESC
         LIMIT ?{limit_idx}"
    );

    let fts_rows: Vec<Value> = db
        .prepare(&fts_sql)
        .and_then(|mut stmt| {
            stmt.query_map(params_from_iter(sql_params), |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "chat_id": row.get::<_, String>(1)?,
                    "chat_title": row.get::<_, String>(2)?,
                    "is_group": row.get::<_, i64>(3)? != 0,
                    "sender_id": row.get::<_, String>(4)?,
                    "sender_name": row.get::<_, String>(5)?,
                    "from_me": row.get::<_, i64>(6)? != 0,
                    "body": row.get::<_, String>(7)?,
                    "media_type": row.get::<_, Option<String>>(8)?,
                    "timestamp_ms": row.get::<_, i64>(9)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();

    if !fts_rows.is_empty() {
        return Ok(fts_rows);
    }

    // Fallback LIKE search for CJK/Japanese/Thai substrings where unicode61 tokenizer splits differently.
    let needle = format!("%{}%", escape_like_pattern(raw_query.trim()));
    let mut like_params: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Text(grant.account_id.clone()),
        rusqlite::types::Value::Integer(if grant.allow_groups { 1 } else { 0 }),
        rusqlite::types::Value::Text(needle),
    ];
    let allowlist_clause = append_allowlist_sql(grant, "m.chat_id", &mut like_params);
    let chat_clause = if let Some(cid) = chat_filter {
        let idx = like_params.len() + 1;
        like_params.push(rusqlite::types::Value::Text(cid.to_owned()));
        format!(" AND m.chat_id = ?{idx}")
    } else {
        String::new()
    };
    let limit_idx = like_params.len() + 1;
    like_params.push(rusqlite::types::Value::Integer(limit as i64));

    let like_sql = format!(
        "SELECT m.id, m.chat_id, COALESCE(c.title, m.chat_id), COALESCE(c.is_group, 0),
                m.sender_id, m.sender_name, m.from_me, m.body, m.media_type, m.timestamp_ms
         FROM line_messages m
         LEFT JOIN line_chats c ON c.account_id = m.account_id AND c.chat_id = m.chat_id
         WHERE m.account_id = ?1
           AND (?2 = 1 OR (c.is_group = 0 AND c.chat_type = 'user'))
           AND (m.body LIKE ?3 ESCAPE '\\' OR m.sender_name LIKE ?3 ESCAPE '\\')
           {allowlist_clause}
           {chat_clause}
         ORDER BY m.timestamp_ms DESC
         LIMIT ?{limit_idx}"
    );
    let mut stmt = db
        .prepare(&like_sql)
        .map_err(|_| "Could not search LINE messages.".to_owned())?;
    let rows = stmt
        .query_map(params_from_iter(like_params), |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "chat_id": row.get::<_, String>(1)?,
                "chat_title": row.get::<_, String>(2)?,
                "is_group": row.get::<_, i64>(3)? != 0,
                "sender_id": row.get::<_, String>(4)?,
                "sender_name": row.get::<_, String>(5)?,
                "from_me": row.get::<_, i64>(6)? != 0,
                "body": row.get::<_, String>(7)?,
                "media_type": row.get::<_, Option<String>>(8)?,
                "timestamp_ms": row.get::<_, i64>(9)?,
            }))
        })
        .map_err(|_| "Could not execute LINE search.".to_owned())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Could not decode LINE search results.".to_owned())?;
    Ok(rows)
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn format_line_draft_card_markdown(
    chat_id: &str,
    recipient: &str,
    from_label: &str,
    body: &str,
    reply_to: Option<&str>,
) -> String {
    let safe_recipient = sanitize_header_value(recipient);
    let to_header = if safe_recipient.is_empty() || safe_recipient == chat_id {
        chat_id.to_owned()
    } else {
        format!("{safe_recipient} ({chat_id})")
    };
    let safe_from = sanitize_header_value(from_label);
    let mut max_ticks = 2usize;
    let mut run = 0usize;
    for ch in body.chars() {
        if ch == '`' {
            run += 1;
            max_ticks = max_ticks.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(max_ticks + 1);
    let mut out = String::new();
    if let Some(tok) = reply_to {
        out.push_str(&format!("LINE draft (replying with {tok}):\n\n"));
    }
    out.push_str(&format!("{fence}draft\nchannel: LINE\n"));
    if !safe_from.is_empty() {
        out.push_str(&format!("from: {safe_from}\n"));
    }
    out.push_str(&format!("to: {to_header}\n\n{body}\n{fence}"));
    out
}

fn create_approval_card_in_tx(
    tx: &Transaction<'_>,
    bot: &bots::Bot,
    launch_key: Option<&str>,
    draft_id: &str,
    card_text: &str,
    ts: i64,
) -> Result<i64, String> {
    let lookup_by_key =
        |key: &str| -> Result<Option<(String, String, String, i64, String)>, String> {
            tx.query_row(
                "SELECT launch_key, core_id, address, created_ms, agent
                 FROM journal WHERE launch_key = ?1 LIMIT 1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|_| "Could not look up bot launch session.".to_owned())
        };

    let mut resolved_launch = None;
    if let Some(key) = launch_key.map(str::trim).filter(|k| !k.is_empty()) {
        resolved_launch = lookup_by_key(key)?;
    }
    if resolved_launch.is_none()
        && let Some(key) = bot.noted_launch.as_deref().map(str::trim).filter(|k| !k.is_empty())
    {
        resolved_launch = lookup_by_key(key)?;
    }
    if resolved_launch.is_none() {
        resolved_launch = tx
            .query_row(
                "SELECT launch_key, core_id, address, created_ms, agent
                 FROM journal WHERE launch_key IS NOT NULL AND agent = ?1
                 ORDER BY id DESC LIMIT 1",
                [&bot.agent_name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|_| "Could not look up bot launch session.".to_owned())?;
    }

    let (resolved_key, reply_id) =
        if let Some((key, core_id, address, created_ms, agent)) = resolved_launch {
            let reply_id: i64 = tx
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'reply', 'received', ?6, 'line_draft', ?7)
                     RETURNING id",
                    params![key, core_id, address, created_ms, agent, card_text, ts],
                    |r| r.get(0),
                )
                .map_err(|_| "Could not post LINE draft card to bot chat.".to_owned())?;
            (key, reply_id)
        } else {
            let fallback_key = launch_key
                .or(bot.noted_launch.as_deref())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("ln-draft-{draft_id}"));
            let reply_id: i64 = tx
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     VALUES (NULL, 'line', ?1, ?2, ?3, 'reply', 'received', ?4, 'line_draft', ?2)
                     RETURNING id",
                    params![bot.id, ts, bot.agent_name, card_text],
                    |r| r.get(0),
                )
                .map_err(|_| "Could not post LINE draft card to bot chat.".to_owned())?;
            (fallback_key, reply_id)
        };

    bots::card_life::record_draft_for_reply(tx, bot, &resolved_key, reply_id, card_text, ts)
        .map_err(|_| "Could not record LINE draft approval card.".to_owned())?
        .ok_or_else(|| "Could not parse LINE draft approval card.".to_owned())
}

// ---------------------------------------------------------------------------
// Bot command execution (MCP & CLI)
// ---------------------------------------------------------------------------

pub(crate) async fn bot_command_async(
    w: &Workspace,
    key: &str,
    command: Command,
) -> Result<String, String> {
    let bot = {
        let db = w
            .history
            .db()
            .map_err(|_| "Could not open workspace history.".to_owned())?;
        match bots::of_launch(&db, key).map_err(|_| "Could not verify bot identity.".to_owned())? {
            bots::Who::Bot(bot) => *bot,
            bots::Who::Helper => {
                return Err(
                    "Helpers cannot access LINE tools directly. Report back to your parent bot."
                        .into(),
                );
            }
            bots::Who::Nobody => {
                return Err("Only registered SwarmHub bots can use LINE tools.".into());
            }
        }
    };
    let mgr = manager_for(&w.history);
    execute_bot_command_for_launch(&w.history, w.vault.as_ref(), &mgr, &bot, Some(key), command)
        .await
}

pub(crate) async fn execute_bot_command_for_launch(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<LineManager>,
    bot: &bots::Bot,
    launch_key: Option<&str>,
    command: Command,
) -> Result<String, String> {
    match command {
        Command::Chats { account_id, limit } => {
            let limit = limit.unwrap_or(DEFAULT_CHATS_LIMIT).clamp(1, MAX_CHATS_LIMIT);
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            let mut sql_params: Vec<rusqlite::types::Value> = vec![
                rusqlite::types::Value::Text(grant.account_id.clone()),
                rusqlite::types::Value::Integer(if grant.allow_groups { 1 } else { 0 }),
            ];
            let allowlist_clause = append_allowlist_sql(&grant, "chat_id", &mut sql_params);
            let limit_idx = sql_params.len() + 1;
            sql_params.push(rusqlite::types::Value::Integer(limit as i64));
            let sql = format!(
                "SELECT chat_id, chat_type, title, is_group, last_message_ms, unread_count
                 FROM line_chats
                 WHERE account_id = ?1
                   AND (?2 = 1 OR (is_group = 0 AND chat_type = 'user'))
                   {allowlist_clause}
                 ORDER BY COALESCE(last_message_ms, 0) DESC
                 LIMIT ?{limit_idx}"
            );
            let mut stmt = db
                .prepare(&sql)
                .map_err(|_| "Could not query LINE chats.".to_owned())?;
            let rows: Vec<Value> = stmt
                .query_map(params_from_iter(sql_params), |row| {
                    Ok(json!({
                        "chat_id": row.get::<_, String>(0)?,
                        "chat_type": row.get::<_, String>(1)?,
                        "title": row.get::<_, String>(2)?,
                        "is_group": row.get::<_, i64>(3)? != 0,
                        "last_message_ms": row.get::<_, Option<i64>>(4)?,
                        "unread_count": row.get::<_, i64>(5)?,
                    }))
                })
                .map_err(|_| "Could not list LINE chats.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode LINE chats.".to_owned())?;

            Ok(json!({
                "account_id": grant.account_id,
                "account_label": grant.account_label,
                "chats": rows,
            })
            .to_string())
        }
        Command::Search {
            account_id,
            query,
            chat_id,
            limit,
        } => {
            let limit = limit
                .unwrap_or(DEFAULT_SEARCH_LIMIT)
                .clamp(1, MAX_SEARCH_LIMIT);
            let fts_query = build_fts_query(&query)?;
            let chat_filter = match chat_id {
                Some(raw) => Some(validate_chat_id(&raw)?),
                None => None,
            };
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            if let Some(ref cid) = chat_filter {
                if !grant.permits_chat(cid) {
                    return Err(format!(
                        "Permission denied: chat '{cid}' is not in this bot's LINE chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&db, &grant.account_id, cid) {
                    return Err(
                        "Permission denied: group chat access is disabled for this bot.".into(),
                    );
                }
            }
            let hits = search_line_messages(
                &db,
                &grant,
                chat_filter.as_deref(),
                &query,
                &fts_query,
                limit,
            )?;
            Ok(json!({
                "account_id": grant.account_id,
                "query": query.trim(),
                "matches": hits,
            })
            .to_string())
        }
        Command::Read {
            account_id,
            chat_id,
            limit,
        } => {
            let chat_id = validate_chat_id(&chat_id)?;
            let limit = limit.unwrap_or(DEFAULT_READ_LIMIT).clamp(1, MAX_READ_LIMIT);
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            if !grant.permits_chat(&chat_id) {
                return Err(format!(
                    "Permission denied: chat '{chat_id}' is not in this bot's LINE chat allowlist."
                ));
            }
            if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_id) {
                return Err("Permission denied: group chat access is disabled for this bot.".into());
            }
            let chat_title: String = db
                .query_row(
                    "SELECT title FROM line_chats WHERE account_id = ?1 AND chat_id = ?2",
                    params![grant.account_id, chat_id],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or_else(|| chat_id.clone());

            let mut stmt = db
                .prepare(
                    "SELECT id, sender_id, sender_name, from_me, body, media_type, reply_to_message_id, timestamp_ms
                     FROM line_messages
                     WHERE account_id = ?1 AND chat_id = ?2
                     ORDER BY timestamp_ms DESC
                     LIMIT ?3",
                )
                .map_err(|_| "Could not read LINE messages.".to_owned())?;
            let mut messages: Vec<Value> = stmt
                .query_map(params![grant.account_id, chat_id, limit as i64], |row| {
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "sender_id": row.get::<_, String>(1)?,
                        "sender_name": row.get::<_, String>(2)?,
                        "from_me": row.get::<_, i64>(3)? != 0,
                        "body": row.get::<_, String>(4)?,
                        "media_type": row.get::<_, Option<String>>(5)?,
                        "reply_to_message_id": row.get::<_, Option<String>>(6)?,
                        "timestamp_ms": row.get::<_, i64>(7)?,
                    }))
                })
                .map_err(|_| "Could not query LINE messages.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode LINE messages.".to_owned())?;
            messages.reverse();

            Ok(json!({
                "account_id": grant.account_id,
                "chat_id": chat_id,
                "chat_title": chat_title,
                "messages": messages,
            })
            .to_string())
        }
        Command::Draft {
            account_id,
            chat_id,
            recipient_name,
            body,
            reply_to,
        } => {
            let chat_id = validate_chat_id(&chat_id)?;
            let body = validate_draft_body(&body)?;
            let reply_to = match reply_to {
                Some(raw) => Some(validate_reply_to(&raw)?),
                None => None,
            };
            let draft_id = random_hex_id();
            let ts = now();

            let (grant, resolved_recipient, card_id) = {
                let mut db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| "Could not start LINE draft transaction.".to_owned())?;
                let grant =
                    resolve_bot_grant(&tx, bot, account_id.as_deref(), RequiredCapability::Draft)?;
                if !grant.permits_chat(&chat_id) {
                    return Err(format!(
                        "Permission denied: chat '{chat_id}' is not in this bot's LINE chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_id) {
                    return Err(
                        "Permission denied: group chat drafting is disabled for this bot.".into(),
                    );
                }
                let recipient = tx
                    .query_row(
                        "SELECT title FROM line_chats WHERE account_id = ?1 AND chat_id = ?2",
                        params![grant.account_id, chat_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "Could not resolve LINE chat.".to_owned())?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        recipient_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| chat_id.clone());

                let from_label = grant
                    .account_basic_id
                    .clone()
                    .or_else(|| grant.account_display_name.clone())
                    .unwrap_or_else(|| grant.account_label.clone());
                let card_text = format_line_draft_card_markdown(
                    &chat_id,
                    &recipient,
                    &from_label,
                    &body,
                    reply_to.as_deref(),
                );
                let card_id =
                    create_approval_card_in_tx(&tx, bot, launch_key, &draft_id, &card_text, ts)?;
                let card_id_str = card_id.to_string();

                tx.execute(
                    "INSERT INTO line_drafts
                        (id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                         status, card_id, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9, ?9)",
                    params![
                        draft_id,
                        grant.account_id,
                        bot.name,
                        chat_id,
                        recipient,
                        body,
                        reply_to,
                        card_id_str,
                        ts,
                    ],
                )
                .map_err(|_| "Could not store LINE draft.".to_owned())?;
                tx.commit()
                    .map_err(|_| "Could not commit LINE draft.".to_owned())?;
                history.notify_changed();
                (grant, recipient, card_id_str)
            };

            Ok(json!({
                "draft_id": draft_id,
                "card_id": card_id,
                "account_id": grant.account_id,
                "chat_id": chat_id,
                "recipient_name": resolved_recipient,
                "reply_to": reply_to,
                "status": "pending",
                "note": "Draft approval card posted in chat. Click 'Send it' to deliver via LINE.",
            })
            .to_string())
        }
        Command::Send {
            account_id,
            chat_id,
            recipient_name,
            body,
            reply_to,
        } => {
            let chat_id = validate_chat_id(&chat_id)?;
            let body = validate_draft_body(&body)?;
            let reply_to = match reply_to {
                Some(raw) => Some(validate_reply_to(&raw)?),
                None => None,
            };
            let draft_id = random_hex_id();
            let ts = now();

            let (grant, resolved_recipient) = {
                let mut db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| "Could not start LINE send transaction.".to_owned())?;
                let grant = resolve_bot_grant(
                    &tx,
                    bot,
                    account_id.as_deref(),
                    RequiredCapability::DirectSend,
                )?;
                if !grant.permits_chat(&chat_id) {
                    return Err(format!(
                        "Permission denied: chat '{chat_id}' is not in this bot's LINE chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_id) {
                    return Err(
                        "Permission denied: group chat sending is disabled for this bot.".into(),
                    );
                }
                let recipient = tx
                    .query_row(
                        "SELECT title FROM line_chats WHERE account_id = ?1 AND chat_id = ?2",
                        params![grant.account_id, chat_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "Could not resolve LINE chat.".to_owned())?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        recipient_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| chat_id.clone());

                tx.execute(
                    "INSERT INTO line_drafts
                        (id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                         status, card_id, decided_by, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', NULL, 'bot_direct_send', ?8, ?8)",
                    params![
                        draft_id,
                        grant.account_id,
                        bot.name,
                        chat_id,
                        recipient,
                        body,
                        reply_to,
                        ts,
                    ],
                )
                .map_err(|_| "Could not store LINE send audit record.".to_owned())?;
                tx.commit()
                    .map_err(|_| "Could not commit LINE send audit record.".to_owned())?;
                (grant, recipient)
            };

            match execute_claimed_draft(
                history,
                vault,
                mgr,
                &draft_id,
                "bot_direct_send",
                false,
                DraftClaimMode::Pending,
            )
            .await
            {
                Ok(sent) => Ok(json!({
                    "draft_id": sent.id,
                    "account_id": grant.account_id,
                    "chat_id": sent.chat_id,
                    "recipient_name": resolved_recipient,
                    "reply_to": sent.reply_to,
                    "status": sent.status,
                    "provider_msg_id": sent.provider_msg_id,
                    "decided_by": sent.decided_by,
                    "sent_ms": sent.sent_ms,
                })
                .to_string()),
                Err((_status, reason)) => {
                    if let Ok(db) = history.db() {
                        let _ = db.execute(
                            "UPDATE line_drafts
                             SET status = 'failed', error = ?2, updated_ms = ?3
                             WHERE id = ?1 AND status = 'pending'",
                            params![draft_id, reason, now()],
                        );
                        history.notify_changed();
                    }
                    Err(reason)
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// MCP definitions & CLI parser
// ---------------------------------------------------------------------------

pub(crate) fn mcp_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "line_chats",
            "description": "List synced LINE chats (1:1 users and groups/rooms if allowed) for an account this bot has read access to.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional LINE account ID, label, or basic ID." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of chats to return (default 20)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "line_search",
            "description": "Search synced LINE messages (FTS5 + substring fallback) across allowed chats.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional LINE account ID, label, or basic ID." },
                    "query": { "type": "string", "description": "Search query text." },
                    "chat_id": { "type": "string", "description": "Optional LINE chat ID (U..., C..., R...) to restrict search." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Maximum number of matches (default 15)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "line_read",
            "description": "Read recent messages from a specific LINE chat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional LINE account ID, label, or basic ID." },
                    "chat_id": { "type": "string", "description": "LINE chat ID (user U..., group C..., room R..., or bridge chat ID)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of recent messages (default 25)." }
                },
                "required": ["chat_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "line_draft",
            "description": "Create an outbound LINE message draft and post an approval card in chat for the operator to review and send.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional LINE account ID, label, or basic ID." },
                    "chat_id": { "type": "string", "description": "Target LINE chat ID (user U..., group C..., room R..., or bridge chat ID)." },
                    "recipient_name": { "type": "string", "description": "Optional display name for the approval card." },
                    "body": { "type": "string", "description": "Message text to send." },
                    "reply_to": { "type": "string", "description": "Optional LINE quoteToken or 'reply_token:<token>' to reply directly." }
                },
                "required": ["chat_id", "body"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "line_send",
            "description": "Send a LINE message directly (requires 'read_send' or 'send_only' grant on the LINE account).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional LINE account ID, label, or basic ID." },
                    "chat_id": { "type": "string", "description": "Target LINE chat ID (user U..., group C..., room R..., or bridge chat ID)." },
                    "recipient_name": { "type": "string", "description": "Optional display name for audit logs." },
                    "body": { "type": "string", "description": "Message text to send." },
                    "reply_to": { "type": "string", "description": "Optional LINE quoteToken or 'reply_token:<token>' to reply directly." }
                },
                "required": ["chat_id", "body"],
                "additionalProperties": false
            }
        }),
    ]
}

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    if args.is_empty() || matches!(args[0].as_str(), "--help" | "-h" | "help") {
        println!("{CLI_USAGE}");
        return Ok(());
    }
    let command = parse_cli(&args).map_err(|e| format!("{e}\n\n{CLI_USAGE}"))?;
    let said = road::ask(
        Action::Bot(bots::cli::Ask::Line { command }),
        std::time::Duration::from_secs(60),
    )
    .map_err(bots::cli::worded)?;
    println!("{}", said.text);
    Ok(())
}

pub(crate) fn parse_cli(args: &[String]) -> Result<Command, String> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = &args[1..];
    match sub {
        "chats" => {
            let mut account_id = None;
            let mut limit = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("--account requires a value.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let val = rest.get(i).ok_or("--limit requires a number.")?;
                        limit = Some(val.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
                    }
                    other => return Err(format!("Unknown flag '{other}' for line chats.")),
                }
                i += 1;
            }
            Ok(Command::Chats { account_id, limit })
        }
        "search" => {
            let mut account_id = None;
            let mut chat_id = None;
            let mut limit = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("--account requires a value.")?.clone());
                    }
                    "--chat" => {
                        i += 1;
                        chat_id = Some(rest.get(i).ok_or("--chat requires a chat ID.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let val = rest.get(i).ok_or("--limit requires a number.")?;
                        limit = Some(val.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag '{other}' for line search."));
                    }
                    val => positional.push(val.to_owned()),
                }
                i += 1;
            }
            if positional.is_empty() {
                return Err("line search requires a QUERY.".into());
            }
            Ok(Command::Search {
                account_id,
                query: positional.join(" "),
                chat_id,
                limit,
            })
        }
        "read" => {
            let mut account_id = None;
            let mut limit = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("--account requires a value.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let val = rest.get(i).ok_or("--limit requires a number.")?;
                        limit = Some(val.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag '{other}' for line read."));
                    }
                    val => positional.push(val.to_owned()),
                }
                i += 1;
            }
            let Some(chat_id) = positional.into_iter().next() else {
                return Err("line read requires a CHAT_ID.".into());
            };
            Ok(Command::Read {
                account_id,
                chat_id,
                limit,
            })
        }
        "draft" | "send" => {
            let mut account_id = None;
            let mut recipient_name = None;
            let mut reply_to = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("--account requires a value.")?.clone());
                    }
                    "--recipient" => {
                        i += 1;
                        recipient_name = Some(rest.get(i).ok_or("--recipient requires a value.")?.clone());
                    }
                    "--reply-to" => {
                        i += 1;
                        reply_to = Some(rest.get(i).ok_or("--reply-to requires a value.")?.clone());
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag '{other}' for line {sub}."));
                    }
                    val => positional.push(val.to_owned()),
                }
                i += 1;
            }
            if positional.len() < 2 {
                return Err(format!("line {sub} requires CHAT_ID and BODY."));
            }
            let chat_id = positional.remove(0);
            let body = positional.join(" ");
            if sub == "draft" {
                Ok(Command::Draft {
                    account_id,
                    chat_id,
                    recipient_name,
                    body,
                    reply_to,
                })
            } else {
                Ok(Command::Send {
                    account_id,
                    chat_id,
                    recipient_name,
                    body,
                    reply_to,
                })
            }
        }
        other => Err(format!("Unknown line subcommand '{other}'.")),
    }
}

// ---------------------------------------------------------------------------
// Jarvis bot_rights_show / bot_rights_set integration
// ---------------------------------------------------------------------------

pub(crate) fn list_rights(
    db: &Connection,
    bot_filter: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id, mode, label, basic_id, display_name, status, enabled, ingest_groups
         FROM line_accounts
         ORDER BY created_ms ASC, id ASC",
    )?;
    let accounts: Vec<(
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        bool,
        bool,
    )> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get::<_, i64>(6)? != 0,
                row.get::<_, i64>(7)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, chat_allowlist
         FROM line_bot_grants
         WHERE account_id = ?1
         ORDER BY lower(bot_name) ASC",
    )?;
    let mut out = Vec::with_capacity(accounts.len());
    for (id, mode, label, basic_id, display_name, status, enabled, ingest_groups) in accounts {
        let grants: Vec<Value> = grant_stmt
            .query_map([&id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                    parse_allowlist_json(row.get(3)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(name, _, _, _)| {
                bot_filter.is_none_or(|wanted| name.eq_ignore_ascii_case(wanted))
            })
            .map(|(bot_name, access, allow_groups, chat_allowlist)| {
                json!({
                    "bot_name": bot_name,
                    "access": access,
                    "allow_groups": allow_groups,
                    "chat_allowlist": chat_allowlist,
                })
            })
            .collect();
        out.push(json!({
            "id": id,
            "mode": mode,
            "label": label,
            "basic_id": basic_id,
            "display_name": display_name,
            "status": status,
            "enabled": enabled,
            "ingest_groups": ingest_groups,
            "grants": grants,
        }));
    }
    Ok(out)
}

pub(crate) fn set_bot_grant(
    db: &Connection,
    bot_name: &str,
    access: &str,
    account: Option<&str>,
    allow_groups: Option<bool>,
    now_ms: i64,
) -> rusqlite::Result<Result<Vec<Value>, String>> {
    let canonical_bot = bot_name.trim();
    if canonical_bot.is_empty()
        || canonical_bot.chars().count() > 80
        || canonical_bot.chars().any(char::is_control)
    {
        return Ok(Err("bot_name must be 1 to 80 plain characters.".into()));
    }
    let level = match validate_access(access) {
        Ok(v) => v,
        Err(err) => return Ok(Err(err)),
    };
    let mut stmt = db.prepare(
        "SELECT id, mode, label, basic_id, display_name, status, enabled
         FROM line_accounts
         ORDER BY created_ms ASC, id ASC",
    )?;
    let accounts: Vec<(
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        bool,
    )> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get::<_, i64>(6)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if accounts.is_empty() {
        return Ok(Err("No LINE accounts are connected.".into()));
    }
    let targets = match account.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if accounts.len() == 1 {
                accounts
            } else {
                let labels: Vec<String> = accounts
                    .iter()
                    .map(|(id, _, label, basic_id, _, _, _)| {
                        basic_id
                            .as_deref()
                            .map(|b| format!("{id} ({label}, {b})"))
                            .unwrap_or_else(|| format!("{id} ({label})"))
                    })
                    .collect();
                return Ok(Err(format!(
                    "Multiple LINE accounts are connected ({}). Specify --account ID_OR_BASIC_ID_OR_LABEL or --account all.",
                    labels.join(", ")
                )));
            }
        }
        Some(req) if req.eq_ignore_ascii_case("all") => accounts,
        Some(req) => {
            let req_clean = req.trim_start_matches('@');
            let matched: Vec<_> = accounts
                .into_iter()
                .filter(|(id, _, label, basic_id, display_name, _, _)| {
                    id.eq_ignore_ascii_case(req)
                        || label.eq_ignore_ascii_case(req)
                        || basic_id
                            .as_deref()
                            .is_some_and(|b| b.trim_start_matches('@').eq_ignore_ascii_case(req_clean))
                        || display_name
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case(req))
                })
                .collect();
            if matched.is_empty() {
                return Ok(Err(format!("No LINE account matches '{req}'.")));
            }
            matched
        }
    };

    let mut updated = Vec::with_capacity(targets.len());
    for (id, mode, label, basic_id, display_name, _, _) in targets {
        let existing: Option<(bool, Option<String>)> = db
            .query_row(
                "SELECT allow_groups, chat_allowlist FROM line_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![id, canonical_bot],
                |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)),
            )
            .optional()?;
        let effective_groups = allow_groups.unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.0));
        let existing_allowlist = existing.and_then(|e| e.1);

        db.execute(
            "DELETE FROM line_bot_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
            params![id, canonical_bot],
        )?;
        if level != "none" {
            db.execute(
                "INSERT INTO line_bot_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    canonical_bot,
                    level,
                    if effective_groups { 1 } else { 0 },
                    existing_allowlist,
                    now_ms,
                ],
            )?;
        }
        updated.push(json!({
            "account_id": id,
            "mode": mode,
            "label": label,
            "basic_id": basic_id,
            "display_name": display_name,
            "bot_name": canonical_bot,
            "access": level,
            "allow_groups": effective_groups,
        }));
    }
    Ok(Ok(updated))
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line_runtime::{compute_webhook_signature, register_manager_for_test};
    use axum::{Router as AxumRouter, extract::State as AxumState, routing::{get as axum_get, post as axum_post}};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    fn test_history() -> (tempfile::TempDir, History) {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        (dir, history)
    }

    fn seed_bot(history: &History, name: &str) -> bots::Bot {
        let db = history.db().unwrap();
        let id = name.to_ascii_lowercase();
        let ts = now();
        db.execute(
            "INSERT INTO bots (id, name, agent_name, main, instructions, created_ms, updated_ms)
             VALUES (?1, ?2, ?2, 0, 'test', ?3, ?3)",
            params![id, name, ts],
        )
        .unwrap();
        bots::one(&db, &id).unwrap().unwrap()
    }

    async fn spawn_mock_server(app: AxumRouter) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[test]
    fn validate_bridge_url_blocks_ssrf_and_plaintext_bypass() {
        // Allowed
        assert_eq!(
            validate_bridge_url("https://line-bridge.example.com/").unwrap(),
            "https://line-bridge.example.com"
        );
        assert_eq!(
            validate_bridge_url("http://127.0.0.1:8791").unwrap(),
            "http://127.0.0.1:8791"
        );
        assert_eq!(
            validate_bridge_url("http://localhost:8791/api").unwrap(),
            "http://localhost:8791/api"
        );
        assert_eq!(
            validate_bridge_url("http://[::1]:8791").unwrap(),
            "http://[::1]:8791"
        );

        // Blocked
        for bad in [
            "http://169.254.169.254/latest/meta-data",
            "http://evil.example.com",
            "http://127.0.0.1.evil.com:8791",
            "http://127.0.0.1@evil.example.com",
            "https://user:pass@bridge.example.com",
            "https://bridge.example.com?token=leak",
            "https://bridge.example.com#frag",
            "ftp://127.0.0.1:21",
            "file:///etc/passwd",
            "http://localhost:8791\r\nX-Injected: 1",
            "",
        ] {
            assert!(
                validate_bridge_url(bad).is_err(),
                "expected validate_bridge_url to reject: {bad:?}"
            );
        }
    }

    #[test]
    fn is_webhook_path_validates_id_strictly() {
        assert!(is_webhook_path("/api/integrations/line/accounts/ln_abc123/webhook"));
        assert!(is_webhook_path("/hooks/line/ln_abc123"));
        assert!(!is_webhook_path("/api/integrations/line/accounts/../secret/webhook"));
        assert!(!is_webhook_path("/api/integrations/line/accounts//webhook"));
        assert!(!is_webhook_path("/hooks/line/"));
        assert!(!is_webhook_path("/api/integrations/line/accounts/ln_1/grants"));
    }

    #[test]
    fn hmac_signature_verification_and_webhook_trigger_firing() {
        let (_dir, history) = test_history();
        let secret = "line_channel_secret_0123456789abcdef";
        let token = "line_channel_access_token_0123456789abcdef";
        let acct_id = "ln_test_acct";
        let vault_key = vault_key_for_account(acct_id);
        save_account_secret(
            &history,
            None,
            &vault_key,
            &AccountSecret::MessagingApi {
                channel_access_token: token.into(),
                channel_secret: secret.into(),
            },
        )
        .unwrap();

        // Verify local key file created with 0o600 permissions
        let key_path = history
            .file()
            .parent()
            .unwrap()
            .join("line-secrets/.master.key");
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let ts = now();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO line_accounts (id, mode, label, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'messaging_api', 'Support OA', ?2, 'connected', 1, 1, ?3, ?3)",
                params![acct_id, vault_key, ts],
            )
            .unwrap();
        }

        let reader_bot = seed_bot(&history, "Support");
        let denied_bot = seed_bot(&history, "Blocked");
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO line_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                 VALUES (?1, ?2, 'read', 0, ?3)",
                params![acct_id, reader_bot.name, ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO line_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                 VALUES (?1, ?2, 'send_only', 1, ?3)",
                params![acct_id, denied_bot.name, ts],
            )
            .unwrap();
        }

        // Create webhook triggers accepting source "line" for both bots
        let (support_trig_id, blocked_trig_id) = bots::write(&history, |ctx| {
            let (t1, _) = crate::triggers::create(
                ctx.db,
                &crate::triggers::CreateTrigger {
                    name: "LINE Support".into(),
                    owner_bot: reader_bot.id.clone(),
                    source_kind: "webhook".into(),
                    config_json: json!({"accept_sources": ["line"]}).to_string(),
                    remediation_scope: Some("investigate_only".into()),
                    poll_interval_secs: None,
                    cooldown_secs: Some(0),
                    max_consecutive_failures: None,
                    daily_action_cap: None,
                    webhook_secret: None,
                },
                ctx.now,
            )?
            .unwrap();
            let (t2, _) = crate::triggers::create(
                ctx.db,
                &crate::triggers::CreateTrigger {
                    name: "LINE Blocked".into(),
                    owner_bot: denied_bot.id.clone(),
                    source_kind: "webhook".into(),
                    config_json: json!({"accept_sources": ["line"]}).to_string(),
                    remediation_scope: Some("investigate_only".into()),
                    poll_interval_secs: None,
                    cooldown_secs: Some(0),
                    max_consecutive_failures: None,
                    daily_action_cap: None,
                    webhook_secret: None,
                },
                ctx.now,
            )?
            .unwrap();
            Ok((t1.id, t2.id))
        })
        .unwrap();

        let dm_user = "U0123456789abcdef0123456789abcdef";
        let grp_id = "C0123456789abcdef0123456789abcdef";
        let body = serde_json::to_vec(&json!({
            "destination": "Uffffffffffffffffffffffffffffffff",
            "events": [
                {
                    "type": "message",
                    "replyToken": "rtok_123",
                    "timestamp": 1734400000000i64,
                    "source": { "type": "user", "userId": dm_user, "displayName": "Kenji" },
                    "message": { "id": "m_dm_1", "type": "text", "text": "Order #42 status?" }
                },
                {
                    "type": "message",
                    "replyToken": "rtok_456",
                    "timestamp": 1734400001000i64,
                    "source": { "type": "group", "groupId": grp_id, "userId": dm_user, "groupName": "Ops Room" },
                    "message": { "id": "m_grp_1", "type": "text", "text": "Group ping" }
                }
            ]
        }))
        .unwrap();

        // Missing or wrong signature rejected with 401
        assert_eq!(
            ingest_webhook_payload(&history, None, acct_id, None, &body)
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            ingest_webhook_payload(&history, None, acct_id, Some("invalid_sig"), &body)
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );

        // Valid signature succeeds and fires trigger ONLY for DM on Support (allow_groups=0 blocks group, send_only blocks Blocked)
        let sig = compute_webhook_signature(secret, &body);
        let (stored, triggered) =
            ingest_webhook_payload(&history, None, acct_id, Some(&sig), &body).unwrap();
        assert_eq!(stored, 2);
        assert_eq!(triggered, 1);

        {
            let db = history.db().unwrap();
            let support_events: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM trigger_events WHERE trigger_id = ?1 AND dedupe_key = ?2",
                    params![support_trig_id, format!("line:{acct_id}:m_dm_1")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(support_events, 1);
            let blocked_events: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM trigger_events WHERE trigger_id = ?1",
                    [blocked_trig_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(blocked_events, 0);
        }

        // Redelivering identical webhook does NOT duplicate trigger events
        let (stored_again, triggered_again) =
            ingest_webhook_payload(&history, None, acct_id, Some(&sig), &body).unwrap();
        assert_eq!(stored_again, 2);
        assert_eq!(triggered_again, 0);

        // Empty LINE Verify ping succeeds with 0 ingested
        let verify_body = br#"{"destination":"Uffffffffffffffffffffffffffffffff","events":[]}"#;
        let verify_sig = compute_webhook_signature(secret, verify_body);
        let (v_stored, v_trig) =
            ingest_webhook_payload(&history, None, acct_id, Some(&verify_sig), verify_body)
                .unwrap();
        assert_eq!((v_stored, v_trig), (0, 0));
    }

    #[tokio::test]
    async fn official_api_connect_send_reply_and_unconfirmed_status_handling() {
        let (_dir, history) = test_history();
        let push_calls = Arc::new(AtomicUsize::new(0));
        let reply_calls = Arc::new(AtomicUsize::new(0));
        let fail_mode = Arc::new(Mutex::new(StatusCode::OK));

        let push_counter = Arc::clone(&push_calls);
        let reply_counter = Arc::clone(&reply_calls);
        let fail_state = Arc::clone(&fail_mode);

        let app = AxumRouter::new()
            .route(
                "/v2/bot/info",
                axum_get(|| async {
                    Json(json!({
                        "userId": "Ubot0000000000000000000000000001",
                        "basicId": "@swarmops",
                        "displayName": "SwarmHub LINE OA",
                        "chatMode": "bot"
                    }))
                }),
            )
            .route(
                "/v2/bot/message/push",
                axum_post(
                    move |AxumState((cnt, status_lock)): AxumState<(Arc<AtomicUsize>, Arc<Mutex<StatusCode>>)>| async move {
                        let n = cnt.fetch_add(1, Ordering::SeqCst) + 1;
                        let code = *status_lock.lock().unwrap();
                        if code != StatusCode::OK {
                            return (code, Json(json!({ "message": "upstream failure" }))).into_response();
                        }
                        (
                            StatusCode::OK,
                            Json(json!({ "sentMessages": [{ "id": format!("line_push_{n}") }] })),
                        )
                            .into_response()
                    },
                )
                .with_state((push_counter, fail_state)),
            )
            .route(
                "/v2/bot/message/reply",
                axum_post(move |AxumState(cnt): AxumState<Arc<AtomicUsize>>| async move {
                    let n = cnt.fetch_add(1, Ordering::SeqCst) + 1;
                    Json(json!({ "sentMessages": [{ "id": format!("line_reply_{n}") }] }))
                })
                .with_state(reply_counter),
            );

        let base = spawn_mock_server(app).await;
        let mgr = LineManager::new(history.clone(), base);
        register_manager_for_test(&history, Arc::clone(&mgr));

        let acct = connect_messaging_api_account(
            &history,
            None,
            &mgr,
            "channel_access_token_1234567890",
            "channel_secret_1234567890",
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(acct.label, "SwarmHub LINE OA");
        assert_eq!(acct.basic_id.as_deref(), Some("@swarmops"));
        assert_eq!(acct.status, "connected");

        let sender_bot = seed_bot(&history, "Dispatcher");
        {
            let db = history.db().unwrap();
            set_bot_grant(&db, &sender_bot.name, "read_send", Some(&acct.id), Some(false), now())
                .unwrap()
                .unwrap();
        }

        let dm = "Uaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        // Direct push send
        let res_str = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &sender_bot,
            None,
            Command::Send {
                account_id: Some(acct.id.clone()),
                chat_id: dm.into(),
                recipient_name: Some("Alice".into()),
                body: "Order shipped!".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap();
        let res: Value = serde_json::from_str(&res_str).unwrap();
        assert_eq!(res["status"], "sent");
        assert_eq!(res["provider_msg_id"], "line_push_1");
        assert_eq!(push_calls.load(Ordering::SeqCst), 1);

        // Reply via reply_token:
        let reply_str = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &sender_bot,
            None,
            Command::Send {
                account_id: Some(acct.id.clone()),
                chat_id: dm.into(),
                recipient_name: None,
                body: "Instant reply!".into(),
                reply_to: Some("reply_token:tok_xyz".into()),
            },
        )
        .await
        .unwrap();
        let reply_val: Value = serde_json::from_str(&reply_str).unwrap();
        assert_eq!(reply_val["provider_msg_id"], "line_reply_1");
        assert_eq!(reply_calls.load(Ordering::SeqCst), 1);

        // 503 / 429 / 408 must yield SendError::Unconfirmed and keep draft in status='approved' with error!
        for ambiguous in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            *fail_mode.lock().unwrap() = ambiguous;
            let err = mgr
                .send_message_for_account(&acct.id, None, dm, "retry probe", None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, SendError::Unconfirmed(_)),
                "expected Unconfirmed for {ambiguous}, got {err:?}"
            );
        }

        // 400 Bad Request must yield SendError::NotSent
        *fail_mode.lock().unwrap() = StatusCode::BAD_REQUEST;
        let err = mgr
            .send_message_for_account(&acct.id, None, dm, "bad payload", None)
            .await
            .unwrap_err();
        assert!(matches!(err, SendError::NotSent(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn allow_groups_fails_closed_and_chat_allowlist_pushed_to_sql() {
        let (_dir, history) = test_history();
        let mgr = LineManager::new(history.clone(), "http://127.0.0.1:1");
        let ts = now();
        let acct_id = "ln_guard_test";
        let allowed_dm = "U11111111111111111111111111111111";
        let other_dm = "U22222222222222222222222222222222";
        let group_chat = "C33333333333333333333333333333333";
        let room_chat = "R44444444444444444444444444444444";

        let bot = seed_bot(&history, "Analyst");
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO line_accounts (id, mode, label, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'messaging_api', 'OA', 'connected', 1, 1, ?2, ?2)",
                params![acct_id, ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO line_bot_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                 VALUES (?1, ?2, 'read_draft', 0, ?3, ?4)",
                params![
                    acct_id,
                    bot.name,
                    serde_json::to_string(&vec![allowed_dm]).unwrap(),
                    ts,
                ],
            )
            .unwrap();

            // Seed 10 newer unallowlisted chats + 1 older allowlisted chat to prove SQL pushdown!
            for i in 0..10 {
                let cid = format!("U{:032x}", i + 100);
                db.execute(
                    "INSERT INTO line_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
                     VALUES (?1, ?2, 'user', 'Other', 0, ?3)",
                    params![acct_id, cid, ts + 1000 + i],
                )
                .unwrap();
            }
            db.execute(
                "INSERT INTO line_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
                 VALUES (?1, ?2, 'user', 'VIP Client', 0, ?3)",
                params![acct_id, allowed_dm, ts],
            )
            .unwrap();

            // Verify fail-closed chat_is_group behavior on unresolved targets
            assert!(!chat_is_group(&db, acct_id, allowed_dm));
            assert!(!chat_is_group(&db, acct_id, other_dm));
            assert!(chat_is_group(&db, acct_id, group_chat));
            assert!(chat_is_group(&db, acct_id, room_chat));
            assert!(chat_is_group(&db, acct_id, "unresolved_bridge_target"));
        }

        // LIMIT 1 must still find the older allowlisted chat (proves SQL pushdown, not post-LIMIT filter!)
        let chats_json = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &bot,
            None,
            Command::Chats {
                account_id: Some(acct_id.into()),
                limit: Some(1),
            },
        )
        .await
        .unwrap();
        let chats_val: Value = serde_json::from_str(&chats_json).unwrap();
        let chats = chats_val["chats"].as_array().unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0]["chat_id"], allowed_dm);

        // Reading unallowlisted chat is denied
        let err = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &bot,
            None,
            Command::Read {
                account_id: Some(acct_id.into()),
                chat_id: other_dm.into(),
                limit: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("allowlist"), "{err}");

        // Clear allowlist and verify fail-closed group enforcement on Draft
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE line_bot_grants SET chat_allowlist = NULL WHERE account_id = ?1",
                [acct_id],
            )
            .unwrap();
        }
        for blocked_target in [group_chat, room_chat, "unresolved_bridge_room"] {
            let err = execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &bot,
                None,
                Command::Draft {
                    account_id: Some(acct_id.into()),
                    chat_id: blocked_target.into(),
                    recipient_name: None,
                    body: "Hello".into(),
                    reply_to: None,
                },
            )
            .await
            .unwrap_err();
            assert!(err.contains("group chat"), "target={blocked_target}: {err}");
        }

        // Draft to allowed DM succeeds and posts approval card, while Send is denied (only read_draft)
        let draft_str = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &bot,
            None,
            Command::Draft {
                account_id: Some(acct_id.into()),
                chat_id: allowed_dm.into(),
                recipient_name: Some("VIP Client".into()),
                body: "Follow-up ready".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap();
        let draft_val: Value = serde_json::from_str(&draft_str).unwrap();
        assert_eq!(draft_val["status"], "pending");
        assert!(draft_val["card_id"].as_str().is_some());

        let send_err = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &bot,
            None,
            Command::Send {
                account_id: Some(acct_id.into()),
                chat_id: allowed_dm.into(),
                recipient_name: None,
                body: "Bypass".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap_err();
        assert!(send_err.contains("Permission denied"), "{send_err}");
    }

    #[tokio::test]
    async fn browser_bridge_connect_sync_and_enabled_guard() {
        let (_dir, history) = test_history();
        let app = AxumRouter::new()
            .route(
                "/sessions/{id}/start",
                axum_post(|| async {
                    Json(json!({
                        "status": "connected",
                        "display_name": "Konrad Personal LINE",
                        "user_id": "U99999999999999999999999999999999"
                    }))
                }),
            )
            .route(
                "/sessions/{id}/sync",
                axum_post(|| async {
                    Json(json!({
                        "messages": [{
                            "id": "bmsg_1",
                            "chat_id": "U88888888888888888888888888888888",
                            "chat_type": "user",
                            "chat_title": "Yuki",
                            "is_group": false,
                            "sender_id": "U88888888888888888888888888888888",
                            "sender_name": "Yuki",
                            "from_me": false,
                            "body": "Lunch at 12:30?"
                        }]
                    }))
                }),
            )
            .route(
                "/sessions/{id}/logout",
                axum_post(|| async { Json(json!({ "ok": true })) }),
            );
        let bridge_base = spawn_mock_server(app).await;
        let mgr = LineManager::new(history.clone(), "http://127.0.0.1:1");

        let acct = connect_browser_bridge_account(
            &history,
            None,
            &mgr,
            Some("Personal LINE"),
            Some(&bridge_base),
            Some("bridge_secret_tok"),
            Some("browser_box"),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(acct.mode, "browser_bridge");
        assert_eq!(acct.status, "connected");
        mgr.stop_poller(&acct.id);

        let sync = mgr.sync_bridge_once(&acct.id, None).await.unwrap();
        assert_eq!(sync.synced_messages, 1);

        // Disabling account blocks further bridge sync
        {
            let db = history.db().unwrap();
            db.execute("UPDATE line_accounts SET enabled = 0 WHERE id = ?1", [&acct.id])
                .unwrap();
        }
        let err = mgr.sync_bridge_once(&acct.id, None).await.unwrap_err();
        assert!(err.contains("disconnected"), "{err}");

        // Delete removes account and local secret cleanly
        let deleted = delete_account(&history, None, &mgr, &acct.id).await.unwrap();
        assert!(deleted);
    }

    #[test]
    fn parse_cli_covers_all_line_subcommands() {
        let parse = |line: &str| {
            let parts: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            parse_cli(&parts)
        };
        assert!(matches!(
            parse("chats --account ln1 --limit 10").unwrap(),
            Command::Chats { account_id: Some(ref a), limit: Some(10) } if a == "ln1"
        ));
        assert!(matches!(
            parse("search invoice --chat U123 --limit 5").unwrap(),
            Command::Search { ref query, chat_id: Some(ref c), limit: Some(5), .. }
            if query == "invoice" && c == "U123"
        ));
        assert!(matches!(
            parse("read U123 --limit 20").unwrap(),
            Command::Read { ref chat_id, limit: Some(20), .. } if chat_id == "U123"
        ));
        assert!(matches!(
            parse("draft U123 Hello world --recipient Yuki --reply-to q1").unwrap(),
            Command::Draft { ref chat_id, ref body, recipient_name: Some(ref r), reply_to: Some(ref rt), .. }
            if chat_id == "U123" && body == "Hello world" && r == "Yuki" && rt == "q1"
        ));
        assert!(matches!(
            parse("send U123 Shipped --account ln1").unwrap(),
            Command::Send { account_id: Some(ref a), ref chat_id, ref body, .. }
            if a == "ln1" && chat_id == "U123" && body == "Shipped"
        ));
        assert!(parse("approve d1").is_err());
    }

    fn test_workspace(history: &History) -> Workspace {
        Workspace {
            core: crate::core::Core(history.file().with_extension("sock")),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: crate::approvals::Desk::default(),
            drafts: crate::live_reply::Drafts::default(),
            connected_files: None,
            drive_access: crate::drive_access::Desk::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        }
    }

    #[tokio::test]
    async fn poller_preserves_qr_during_pairing_and_syncs_only_after_connected() {
        let (_dir, history) = test_history();
        let status_hits = Arc::new(AtomicUsize::new(0));
        let sync_hits = Arc::new(AtomicUsize::new(0));
        let status_hits_c = Arc::clone(&status_hits);
        let sync_hits_c = Arc::clone(&sync_hits);

        let app = AxumRouter::new()
            .route(
                "/sessions/{id}/start",
                axum_post(|| async {
                    Json(json!({
                        "status": "pairing",
                        "qr": "https://line.me/R/au/q/PAIRING_QR_1",
                        "qr_expires_ms": 9_999_999_999_i64
                    }))
                }),
            )
            .route(
                "/sessions/{id}/status",
                axum_get(move || {
                    let hits = Arc::clone(&status_hits_c);
                    async move {
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        match n {
                            // Tick 1: still pairing, omits qr (must NOT wipe cached QR)
                            0 => (
                                StatusCode::OK,
                                Json(json!({ "status": "pairing" })),
                            )
                                .into_response(),
                            // Tick 2: transient bridge error while pairing (must NOT wipe QR)
                            1 => (
                                StatusCode::SERVICE_UNAVAILABLE,
                                "bridge busy",
                            )
                                .into_response(),
                            // Tick 3: user scanned QR -> connected
                            _ => (
                                StatusCode::OK,
                                Json(json!({
                                    "status": "connected",
                                    "display_name": "Konrad LINE",
                                    "user_id": "U_PAIRED_12345"
                                })),
                            )
                                .into_response(),
                        }
                    }
                }),
            )
            .route(
                "/sessions/{id}/sync",
                axum_post(move || {
                    let hits = Arc::clone(&sync_hits_c);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "messages": [{
                                "id": "pair_sync_msg_1",
                                "chat_id": "U_FRIEND_1",
                                "chat_type": "user",
                                "chat_title": "Hana",
                                "is_group": false,
                                "sender_id": "U_FRIEND_1",
                                "sender_name": "Hana",
                                "from_me": false,
                                "body": "Welcome back!"
                            }]
                        }))
                    }
                }),
            );

        let bridge_base = spawn_mock_server(app).await;
        let mgr = LineManager::new(history.clone(), "http://127.0.0.1:1");

        let acct = connect_browser_bridge_account(
            &history,
            None,
            &mgr,
            Some("Pairing LINE"),
            Some(&bridge_base),
            Some("bridge_tok"),
            Some("browser_box"),
            None,
            true,
        )
        .await
        .unwrap();
        mgr.stop_poller(&acct.id);

        assert_eq!(acct.status, "pairing");
        assert_eq!(
            acct.qr.as_deref(),
            Some("https://line.me/R/au/q/PAIRING_QR_1")
        );

        // Reset hit counters in case background poller fired tick 0 before stop_poller
        // and re-seed initial pairing state cleanly for deterministic step assertions.
        status_hits.store(0, Ordering::SeqCst);
        sync_hits.store(0, Ordering::SeqCst);
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE line_accounts SET status = 'pairing', last_error = NULL WHERE id = ?1",
                [&acct.id],
            )
            .unwrap();
        }
        mgr.set_live_state(
            &acct.id,
            crate::line_runtime::LiveState {
                status: "pairing".into(),
                last_error: None,
                qr: Some("https://line.me/R/au/q/PAIRING_QR_1".into()),
                qr_expires_ms: Some(9_999_999_999),
            },
        );

        // Tick 1: bridge_status returns pairing without qr -> QR preserved, /sync NOT called
        assert_eq!(mgr.poll_bridge_once(&acct.id, None).await.unwrap(), true);
        assert_eq!(sync_hits.load(Ordering::SeqCst), 0);
        let live1 = mgr.live_state(&acct.id).unwrap();
        assert_eq!(live1.status, "pairing");
        assert_eq!(
            live1.qr.as_deref(),
            Some("https://line.me/R/au/q/PAIRING_QR_1")
        );

        // Tick 2: transient status error while pairing -> QR still preserved, /sync NOT called
        assert!(mgr.poll_bridge_once(&acct.id, None).await.is_err());
        assert_eq!(sync_hits.load(Ordering::SeqCst), 0);
        let live2 = mgr.live_state(&acct.id).unwrap();
        assert_eq!(live2.status, "pairing");
        assert_eq!(
            live2.qr.as_deref(),
            Some("https://line.me/R/au/q/PAIRING_QR_1")
        );
        assert!(live2.last_error.is_some());

        // Tick 3: bridge_status returns connected -> status transitions, metadata persisted, QR cleared
        assert_eq!(mgr.poll_bridge_once(&acct.id, None).await.unwrap(), true);
        assert_eq!(sync_hits.load(Ordering::SeqCst), 0);
        let live3 = mgr.live_state(&acct.id).unwrap();
        assert_eq!(live3.status, "connected");
        assert!(live3.qr.is_none());
        {
            let db = history.db().unwrap();
            let (st, dn, uid): (String, Option<String>, Option<String>) = db
                .query_row(
                    "SELECT status, display_name, bot_user_id FROM line_accounts WHERE id = ?1",
                    [&acct.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(st, "connected");
            assert_eq!(dn.as_deref(), Some("Konrad LINE"));
            assert_eq!(uid.as_deref(), Some("U_PAIRED_12345"));
        }

        // Tick 4: now connected -> calls sync_bridge_once
        assert_eq!(mgr.poll_bridge_once(&acct.id, None).await.unwrap(), true);
        assert_eq!(sync_hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn search_line_messages_fail_closed_groups_and_escapes_like_wildcards() {
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        let ts = now();
        db.execute(
            "INSERT INTO line_accounts (id, mode, label, status, enabled, ingest_groups, created_ms, updated_ms)
             VALUES ('ln_search', 'messaging_api', 'SearchTest', 'connected', 1, 1, ?1, ?1)",
            [ts],
        )
        .unwrap();

        // Direct user chat
        db.execute(
            "INSERT INTO line_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
             VALUES ('ln_search', 'U_direct', 'user', 'Alice', 0, ?1)",
            [ts],
        )
        .unwrap();
        // Multi-person room chat with is_group = 0 but chat_type = 'room' (must be excluded when allow_groups = false)
        db.execute(
            "INSERT INTO line_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
             VALUES ('ln_search', 'R_room', 'room', 'Side Room', 0, ?1)",
            [ts],
        )
        .unwrap();
        // Note: 'C_orphan' has NO row in line_chats (LEFT JOIN yields NULL -> must fail closed!)

        for (id, chat_id, body) in [
            ("m1", "U_direct", "secretword 100% discount foo_bar 東京"),
            ("m2", "U_direct", "1000 discount fooxbar"),
            ("m3", "R_room", "secretword 100% 東京 room"),
            ("m4", "C_orphan", "secretword 100% 東京 orphan"),
        ] {
            db.execute(
                "INSERT INTO line_messages (id, account_id, chat_id, sender_id, sender_name, from_me, body, timestamp_ms)
                 VALUES (?1, 'ln_search', ?2, 'S1', 'Sender', 0, ?3, ?4)",
                params![id, chat_id, body, ts],
            )
            .unwrap();
        }

        let dm_only_grant = ResolvedGrant {
            account_id: "ln_search".into(),
            account_label: "SearchTest".into(),
            account_basic_id: None,
            account_display_name: None,
            allow_groups: false,
            chat_allowlist: Vec::new(),
        };

        // FTS5 path: fail-closed excludes R_room and C_orphan
        let fts_hits = search_line_messages(&db, &dm_only_grant, None, "secretword", "secretword", 10).unwrap();
        let ids: Vec<&str> = fts_hits.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["m1"]);

        // Fallback LIKE path (CJK substring where unicode61 FTS misses): fail-closed excludes R_room and C_orphan
        let like_cjk = search_line_messages(&db, &dm_only_grant, None, "東京", "\"__no_fts_match__\"", 10).unwrap();
        let ids: Vec<&str> = like_cjk.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["m1"]);

        // Wildcard escaping: '%' must NOT match '1000', '_' must NOT match 'fooxbar'
        let pct_hits = search_line_messages(&db, &dm_only_grant, None, "100%", "\"__no_fts_match__\"", 10).unwrap();
        let ids: Vec<&str> = pct_hits.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["m1"]);

        let lone_pct = search_line_messages(&db, &dm_only_grant, None, "%", "\"__no_fts_match__\"", 10).unwrap();
        let ids: Vec<&str> = lone_pct.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["m1"]);

        let underscore_hits = search_line_messages(&db, &dm_only_grant, None, "foo_bar", "\"__no_fts_match__\"", 10).unwrap();
        let ids: Vec<&str> = underscore_hits.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["m1"]);

        // With allow_groups = true, room and orphan rows ARE included
        let all_grant = ResolvedGrant {
            allow_groups: true,
            ..dm_only_grant
        };
        let all_hits = search_line_messages(&db, &all_grant, None, "secretword", "secretword", 10).unwrap();
        assert_eq!(all_hits.len(), 3);
    }

    #[tokio::test]
    async fn execute_claimed_draft_sets_in_flight_sentinel_before_send_and_blocks_resends() {
        let (_dir, history) = test_history();
        let hist_for_mock = history.clone();
        let saw_sentinel = Arc::new(AtomicUsize::new(0));
        let saw_sentinel_c = Arc::clone(&saw_sentinel);

        let app = AxumRouter::new().route(
            "/v2/bot/message/push",
            axum_post(move || {
                let h = hist_for_mock.clone();
                let flag = Arc::clone(&saw_sentinel_c);
                async move {
                    let db = h.db().unwrap();
                    let (st, err): (String, Option<String>) = db
                        .query_row(
                            "SELECT status, error FROM line_drafts WHERE id = 'draft_inflight'",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .unwrap();
                    let ready = ready_approved_draft_ids(&db).unwrap();
                    if st == "approved" && err.is_some() && !ready.contains(&"draft_inflight".to_owned()) {
                        flag.fetch_add(1, Ordering::SeqCst);
                    }
                    Json(json!({
                        "sentMessages": [{ "id": "line_msg_sent_1", "quoteToken": "qt_1" }]
                    }))
                }
            }),
        );
        let api_base = spawn_mock_server(app).await;
        let mgr = LineManager::new(history.clone(), &api_base);

        let ts = now();
        let vault_key = vault_key_for_account("ln_inflight");
        save_account_secret(
            &history,
            None,
            &vault_key,
            &AccountSecret::MessagingApi {
                channel_access_token: "a_valid_channel_access_token_1234567890".into(),
                channel_secret: "abcdef1234567890abcdef1234567890".into(),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO line_accounts (id, mode, label, vault_token_key, status, enabled, created_ms, updated_ms)
                 VALUES ('ln_inflight', 'messaging_api', 'Official', ?1, 'connected', 1, ?2, ?2)",
                params![vault_key, ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO line_drafts (id, account_id, bot_name, chat_id, recipient_name, body, status, created_ms, updated_ms)
                 VALUES ('draft_inflight', 'ln_inflight', 'Jarvis', 'U12345678901234567890123456789012', 'Yuki', 'Hi there', 'pending', ?1, ?1)",
                [ts],
            )
            .unwrap();
        }

        let sent = approve_draft(&history, None, &mgr, "draft_inflight")
            .await
            .unwrap();
        assert_eq!(saw_sentinel.load(Ordering::SeqCst), 1);
        assert_eq!(sent.status, "sent");
        assert!(sent.error.is_none());
        assert_eq!(sent.provider_msg_id.as_deref(), Some("line_msg_sent_1"));
    }

    #[tokio::test]
    async fn patch_account_http_preserves_secrets_persists_vault_key_and_checks_bridge_on_enable() {
        let (_dir, history) = test_history();
        let app = AxumRouter::new()
            .route(
                "/v2/bot/info",
                axum_get(|| async {
                    Json(json!({
                        "userId": "U_BOT_999",
                        "basicId": "@bot999",
                        "displayName": "Bot 999"
                    }))
                }),
            )
            .route(
                "/sessions/{id}/status",
                axum_get(|| async {
                    Json(json!({
                        "status": "pairing",
                        "qr": "https://line.me/R/au/q/PATCH_QR",
                        "qr_expires_ms": 9_999_999_999_i64
                    }))
                }),
            );
        let mock_base = spawn_mock_server(app).await;
        let mgr = LineManager::new(history.clone(), &mock_base);
        register_manager_for_test(&history, Arc::clone(&mgr));
        let ws = test_workspace(&history);
        let ts = now();

        // 1) Corrupt stored secret file -> patching bridge_token returns 500 and does NOT overwrite file
        let corrupt_key = vault_key_for_account("ln_corrupt");
        save_account_secret(
            &history,
            None,
            &corrupt_key,
            &AccountSecret::BrowserBridge {
                bridge_token: Some("old_tok".into()),
                session_token: Some("sess_must_not_be_wiped".into()),
            },
        )
        .unwrap();
        let secret_file = history
            .file()
            .parent()
            .unwrap()
            .join("line-secrets")
            .join(format!("{corrupt_key}.enc"));
        std::fs::write(&secret_file, b"corrupt-ciphertext").unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO line_accounts (id, mode, label, vault_token_key, status, enabled, created_ms, updated_ms)
                 VALUES ('ln_corrupt', 'browser_bridge', 'Corrupt', ?1, 'disconnected', 0, ?2, ?2)",
                params![corrupt_key, ts],
            )
            .unwrap();
        }
        let resp = patch_account_http(
            State(ws.clone()),
            Path("ln_corrupt".into()),
            Json(PatchAccountBody {
                label: None,
                enabled: None,
                ingest_groups: None,
                webhook_url: None,
                channel_access_token: None,
                channel_secret: None,
                bridge_url: None,
                bridge_token: Some("new_tok".into()),
                session_mode: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(std::fs::read(&secret_file).unwrap(), b"corrupt-ciphertext");

        // 2) NULL vault_token_key is persisted when saving bridge_token; enabling without bridge_url returns 400
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO line_accounts (id, mode, label, vault_token_key, bridge_config_json, status, enabled, created_ms, updated_ms)
                 VALUES ('ln_nullkey', 'browser_bridge', 'NullKey', NULL, '{\"bridge_url\":null,\"session_mode\":\"browser_box\",\"has_session\":false}', 'disconnected', 0, ?1, ?1)",
                [ts],
            )
            .unwrap();
        }
        let resp = patch_account_http(
            State(ws.clone()),
            Path("ln_nullkey".into()),
            Json(PatchAccountBody {
                label: None,
                enabled: None,
                ingest_groups: None,
                webhook_url: None,
                channel_access_token: None,
                channel_secret: None,
                bridge_url: None,
                bridge_token: Some("fresh_tok".into()),
                session_mode: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let db = history.db().unwrap();
            let stored_key: Option<String> = db
                .query_row(
                    "SELECT vault_token_key FROM line_accounts WHERE id = 'ln_nullkey'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stored_key.as_deref(), Some(vault_key_for_account("ln_nullkey").as_str()));
        }

        // Enabling browser_bridge without bridge_url (and without env var) -> 400
        if std::env::var("SWARMHUB_LINE_BRIDGE_URL").is_err() {
            let resp = patch_account_http(
                State(ws.clone()),
                Path("ln_nullkey".into()),
                Json(PatchAccountBody {
                    label: None,
                    enabled: Some(true),
                    ingest_groups: None,
                    webhook_url: None,
                    channel_access_token: None,
                    channel_secret: None,
                    bridge_url: None,
                    bridge_token: None,
                    session_mode: None,
                }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }

        // Enabling browser_bridge with bridge_url checks live status (returns pairing, NOT blindly connected)
        let resp = patch_account_http(
            State(ws.clone()),
            Path("ln_nullkey".into()),
            Json(PatchAccountBody {
                label: None,
                enabled: Some(true),
                ingest_groups: None,
                webhook_url: None,
                channel_access_token: None,
                channel_secret: None,
                bridge_url: Some(mock_base.clone()),
                bridge_token: None,
                session_mode: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        mgr.stop_poller("ln_nullkey");
        {
            let db = history.db().unwrap();
            let (en, st): (i64, String) = db
                .query_row(
                    "SELECT enabled, status FROM line_accounts WHERE id = 'ln_nullkey'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(en, 1);
            assert_eq!(st, "pairing");
        }

        // 3) Disabled messaging_api account does NOT flip to 'connected' when updating channel_access_token
        let msg_key = vault_key_for_account("ln_disabled_msg");
        save_account_secret(
            &history,
            None,
            &msg_key,
            &AccountSecret::MessagingApi {
                channel_access_token: "old_channel_access_token_1234567890".into(),
                channel_secret: "abcdef1234567890abcdef1234567890".into(),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO line_accounts (id, mode, label, vault_token_key, status, enabled, created_ms, updated_ms)
                 VALUES ('ln_disabled_msg', 'messaging_api', 'DisabledOfficial', ?1, 'disconnected', 0, ?2, ?2)",
                params![msg_key, ts],
            )
            .unwrap();
        }
        let resp = patch_account_http(
            State(ws.clone()),
            Path("ln_disabled_msg".into()),
            Json(PatchAccountBody {
                label: None,
                enabled: None,
                ingest_groups: None,
                webhook_url: None,
                channel_access_token: Some("rotated_channel_access_token_1234567890".into()),
                channel_secret: None,
                bridge_url: None,
                bridge_token: None,
                session_mode: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let db = history.db().unwrap();
            let (en, st, uid): (i64, String, Option<String>) = db
                .query_row(
                    "SELECT enabled, status, bot_user_id FROM line_accounts WHERE id = 'ln_disabled_msg'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(en, 0);
            assert_eq!(st, "disconnected");
            assert_eq!(uid.as_deref(), Some("U_BOT_999"));
        }
    }

    #[tokio::test]
    async fn approve_and_reject_draft_close_linked_chat_cards() {
        let (_dir, history) = test_history();
        let bot = seed_bot(&history, "Jarvis");
        let app = AxumRouter::new().route(
            "/v2/bot/message/push",
            axum_post(|| async {
                Json(json!({
                    "sentMessages": [{ "id": "line_msg_card_1", "quoteToken": "qt_c1" }]
                }))
            }),
        );
        let api_base = spawn_mock_server(app).await;
        let mgr = LineManager::new(history.clone(), &api_base);

        let ts = now();
        let vault_key = vault_key_for_account("ln_cards");
        save_account_secret(
            &history,
            None,
            &vault_key,
            &AccountSecret::MessagingApi {
                channel_access_token: "a_valid_channel_access_token_1234567890".into(),
                channel_secret: "abcdef1234567890abcdef1234567890".into(),
            },
        )
        .unwrap();
        let (card1_id, card2_id) = {
            let mut db = history.db().unwrap();
            let tx = db.transaction().unwrap();
            tx.execute(
                "INSERT INTO line_accounts (id, mode, label, vault_token_key, status, enabled, created_ms, updated_ms)
                 VALUES ('ln_cards', 'messaging_api', 'Official', ?1, 'connected', 1, ?2, ?2)",
                params![vault_key, ts],
            )
            .unwrap();
            let card1_text = format_line_draft_card_markdown(
                "U12345678901234567890123456789012",
                "Alice",
                "Official",
                "Hello Alice",
                None,
            );
            let c1 = create_approval_card_in_tx(
                &tx,
                &bot,
                None,
                "draft_card_approve",
                &card1_text,
                ts,
            )
            .unwrap();
            let card2_text = format_line_draft_card_markdown(
                "U12345678901234567890123456789012",
                "Bob",
                "Official",
                "Hello Bob",
                None,
            );
            let c2 = create_approval_card_in_tx(
                &tx,
                &bot,
                None,
                "draft_card_reject",
                &card2_text,
                ts,
            )
            .unwrap();
            tx.execute(
                "INSERT INTO line_drafts (id, account_id, bot_name, chat_id, recipient_name, body, status, card_id, created_ms, updated_ms)
                 VALUES ('draft_card_approve', 'ln_cards', 'Jarvis', 'U12345678901234567890123456789012', 'Alice', 'Hello Alice', 'pending', ?1, ?2, ?2)",
                params![c1.to_string(), ts],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO line_drafts (id, account_id, bot_name, chat_id, recipient_name, body, status, card_id, created_ms, updated_ms)
                 VALUES ('draft_card_reject', 'ln_cards', 'Jarvis', 'U12345678901234567890123456789012', 'Bob', 'Hello Bob', 'pending', ?1, ?2, ?2)",
                params![c2.to_string(), ts],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO line_drafts (id, account_id, bot_name, chat_id, recipient_name, body, status, error, created_ms, updated_ms)
                 VALUES ('draft_approved_no_err', 'ln_cards', 'Jarvis', 'U12345678901234567890123456789012', 'Eve', 'In flight', 'approved', NULL, ?1, ?1)",
                [ts],
            )
            .unwrap();
            tx.commit().unwrap();
            (c1, c2)
        };

        // Approving draft closes its linked chat card as 'answered'
        let approved = approve_draft(&history, None, &mgr, "draft_card_approve")
            .await
            .unwrap();
        assert_eq!(approved.status, "sent");
        {
            let db = history.db().unwrap();
            let state: String = db
                .query_row("SELECT state FROM bot_cards WHERE id = ?1", [card1_id], |r| r.get(0))
                .unwrap();
            assert_eq!(state, "answered");
        }

        // Rejecting draft closes its linked chat card as 'withdrawn'
        let rejected = reject_draft(&history, "draft_card_reject", Some("Changed mind"), false)
            .unwrap();
        assert_eq!(rejected.status, "rejected");
        {
            let db = history.db().unwrap();
            let state: String = db
                .query_row("SELECT state FROM bot_cards WHERE id = ?1", [card2_id], |r| r.get(0))
                .unwrap();
            assert_eq!(state, "withdrawn");
        }

        // Dismissing an approved draft with error == NULL is rejected with 409 CONFLICT
        let (code, _) = reject_draft(&history, "draft_approved_no_err", None, true).unwrap_err();
        assert_eq!(code, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn put_grants_http_propagates_revocation_delete_error() {
        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let ts = now();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO line_accounts (id, mode, label, status, enabled, created_ms, updated_ms)
                 VALUES ('ln_grants_err', 'messaging_api', 'Grants', 'connected', 1, ?1, ?1)",
                [ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO line_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                 VALUES ('ln_grants_err', 'Jarvis', 'read', 0, ?1)",
                [ts],
            )
            .unwrap();
            db.execute(
                "CREATE TRIGGER fail_line_grant_delete BEFORE DELETE ON line_bot_grants
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated delete failure');
                 END",
                [],
            )
            .unwrap();
        }

        // Revocation (access = "none") must return 500 instead of silently succeeding
        let resp = put_grants_http(
            State(ws.clone()),
            Path("ln_grants_err".into()),
            Json(PutGrantsBody::Batch {
                grants: vec![GrantEntryInput {
                    bot_name: "Jarvis".into(),
                    access: "none".into(),
                    allow_groups: false,
                    chat_allowlist: None,
                }],
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Replacing an existing grant must also return 500 when DELETE fails
        let resp2 = put_grants_http(
            State(ws.clone()),
            Path("ln_grants_err".into()),
            Json(PutGrantsBody::Batch {
                grants: vec![GrantEntryInput {
                    bot_name: "Jarvis".into(),
                    access: "read_draft".into(),
                    allow_groups: false,
                    chat_allowlist: None,
                }],
            }),
        )
        .await;
        assert_eq!(resp2.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Grant row must still exist because transaction rolled back
        let count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM line_bot_grants WHERE account_id = 'ln_grants_err'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }
}
