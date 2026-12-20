//! Native WeChat Integration: operator REST API, WeCom (Enterprise WeChat), Official Account,
//! and Personal WeChat Browser Box bridge account management, SHA-1 signed inbound webhook
//! verification & XML/JSON ingestion + trigger emission, bot-callable MCP tools & CLI
//! (`wechat_chats`, `wechat_search`, `wechat_read`, `wechat_draft`, `wechat_send`),
//! per-bot grant enforcement (with SQL-pushed chat allowlists & fail-closed group checks),
//! FTS5 message search, signed draft review cards, and direct send for `read_send`/`send_only` grants.

use crate::{
    Workspace, bots,
    helpers::{Action, cli as road},
    history::{History, now},
    vault::Vault,
    wechat_runtime::{
        AccountSecret, BROWSER_BRIDGE_HINT, BridgeConfig, DecryptCallbackError, IngestMessage,
        SendError, WeChatManager, decode_encoding_aes_key, decrypt_wechat_callback,
        delete_account_secret, extract_encrypted_field, fire_inbound_triggers, load_account_secret,
        manager_for, parse_webhook_messages, random_hex_id, save_account_secret,
        upsert_message_row, vault_key_for_account, verify_callback_signature,
    },
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{StatusCode, header},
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
const UNCONFIRMED_ERROR: &str = "Delivery unconfirmed. Check WeChat before resending.";
const IN_FLIGHT_ERROR: &str = "Delivery in flight; verify WeChat before retrying.";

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

pub(crate) const CLI_USAGE: &str = "WeChat:
  swarmhub-herdr wechat chats [--account ID] [--limit N]
  swarmhub-herdr wechat search QUERY [--account ID] [--chat CHAT_ID] [--limit N]
  swarmhub-herdr wechat read CHAT_ID [--account ID] [--limit N]
  swarmhub-herdr wechat draft CHAT_ID BODY [--account ID] [--recipient NAME] [--reply-to MSG_ID]
  swarmhub-herdr wechat send CHAT_ID BODY [--account ID] [--recipient NAME] [--reply-to MSG_ID]";

/// Bot-callable WeChat operations. Account management & operator draft approval are strictly excluded.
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
    pub corp_id: Option<String>,
    pub agent_id: Option<i64>,
    pub app_id: Option<String>,
    pub account_handle: Option<String>,
    pub display_name: Option<String>,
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
    wecom_ready: bool,
    official_account_ready: bool,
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
    corp_id: Option<String>,
    #[serde(default)]
    agent_id: Option<i64>,
    #[serde(default)]
    corp_secret: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    app_secret: Option<String>,
    #[serde(default)]
    callback_token: Option<String>,
    #[serde(default)]
    encoding_aes_key: Option<String>,
    #[serde(default)]
    account_handle: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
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
    corp_id: Option<String>,
    #[serde(default)]
    agent_id: Option<i64>,
    #[serde(default)]
    corp_secret: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    app_secret: Option<String>,
    #[serde(default)]
    callback_token: Option<String>,
    #[serde(default)]
    encoding_aes_key: Option<String>,
    #[serde(default)]
    account_handle: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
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

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct WebhookQuery {
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub msg_signature: Option<String>,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub nonce: Option<String>,
    #[serde(default)]
    pub echostr: Option<String>,
}

/// Identifies signed WeChat inbound webhook paths so `local_browser` middleware can allow
/// callback verification (`GET`) and delivery (`POST`) without an Origin header while the handler
/// strictly enforces SHA-1 signature verification.
pub(crate) fn is_webhook_path(path: &str) -> bool {
    let valid_id = |id: &str| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if let Some(rest) = path.strip_prefix("/api/integrations/wechat/accounts/")
        && let Some(id) = rest.strip_suffix("/webhook")
    {
        return valid_id(id);
    }
    if let Some(id) = path.strip_prefix("/hooks/wechat/") {
        return valid_id(id);
    }
    false
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/api/integrations/wechat/accounts",
            get(list_accounts_http).post(create_account_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}",
            patch(patch_account_http).delete(delete_account_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}/test",
            post(test_account_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}/sync",
            post(sync_account_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}/connect",
            post(connect_account_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}/disconnect",
            post(disconnect_account_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}/grants",
            get(get_grants_http).put(put_grants_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}/chats",
            get(list_chats_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}/messages",
            get(list_messages_http),
        )
        .route(
            "/api/integrations/wechat/accounts/{id}/webhook",
            get(webhook_verify_http)
                .post(webhook_http)
                .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
        )
        .route(
            "/hooks/wechat/{id}",
            get(webhook_verify_http)
                .post(webhook_http)
                .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
        )
        .route("/api/integrations/wechat/drafts", get(list_drafts_http))
        .route(
            "/api/integrations/wechat/drafts/{id}/approve",
            post(approve_draft_http),
        )
        .route(
            "/api/integrations/wechat/drafts/{id}/reject",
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
        "wecom" | "enterprise" | "qywx" | "work" => Ok("wecom"),
        "official_account" | "official" | "oa" | "mp" | "service_account" => Ok("official_account"),
        "browser_bridge" | "browser_box" | "personal" | "bridge" => Ok("browser_bridge"),
        _ => Err("mode must be 'wecom', 'official_account', or 'browser_bridge'.".into()),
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

pub(crate) fn validate_corp_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 4
        || trimmed.len() > 128
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "corp_id must be a valid WeCom CorpID (4-128 non-whitespace chars).".into(),
        );
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_agent_id(raw: i64) -> Result<i64, String> {
    if raw <= 0 {
        return Err("agent_id must be a positive WeCom AgentID integer.".into());
    }
    Ok(raw)
}

pub(crate) fn validate_corp_secret(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 8
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "corp_secret must be a valid WeCom app secret (8-512 non-whitespace chars).".into(),
        );
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_app_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 4
        || trimmed.len() > 128
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "app_id must be a valid WeChat Official Account AppID (4-128 non-whitespace chars)."
                .into(),
        );
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_app_secret(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 8
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "app_secret must be a valid WeChat Official Account AppSecret (8-512 non-whitespace chars)."
                .into(),
        );
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_callback_token(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 3
        || trimmed.len() > 128
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "callback_token must be 3-128 non-whitespace characters.".into(),
        );
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_encoding_aes_key(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    decode_encoding_aes_key(trimmed)?;
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_chat_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if raw != trimmed
        || trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'@'))
    {
        return Err(
            "chat_id must be a WeChat user/openid/wxid/WeCom ID or group chat ID (e.g. ...@chatroom)."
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
        return Err("WeChat bridge_url must be a clean URL.".into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_whitespace) {
        return Err("WeChat bridge_url must be a clean URL.".into());
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| {
        "WeChat bridge_url must be a valid https:// or loopback http:// URL.".to_owned()
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("WeChat bridge_url must not contain credentials (userinfo).".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("WeChat bridge_url must not contain query parameters or fragments.".into());
    }
    let host = parsed.host_str().unwrap_or("");
    let allowed = match parsed.scheme() {
        "https" => !host.is_empty(),
        "http" => matches!(host, "localhost" | "127.0.0.1" | "[::1]"),
        _ => false,
    };
    if !allowed {
        return Err(
            "WeChat bridge_url must use https:// or loopback http://127.0.0.1 / http://localhost / http://[::1]."
                .into(),
        );
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

fn validate_webhook_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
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

fn validate_optional_plain_strict(
    raw: &str,
    max_chars: usize,
    field: &str,
) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > max_chars || trimmed.chars().any(char::is_control) {
        return Err(format!(
            "{field} must be at most {max_chars} plain characters without control characters."
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_draft_body(raw: &str) -> Result<String, String> {
    let normalized = raw.replace("\r\n", "\n");
    if normalized.trim().is_empty() {
        return Err("Message body must not be empty.".into());
    }
    if normalized.chars().count() > MAX_DRAFT_BODY_CHARS || normalized.len() > MAX_DRAFT_BODY_BYTES
    {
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
        return Err("reply_to must be a valid WeChat message ID.".into());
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

fn is_canonical_wechat_user_id(chat_id: &str) -> bool {
    let Some(rest) = chat_id.strip_prefix("wxid_") else {
        return false;
    };
    rest.len() >= 4
        && !chat_id.to_ascii_lowercase().ends_with("@chatroom")
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_canonical_wechat_group_id(chat_id: &str) -> bool {
    chat_id.to_ascii_lowercase().ends_with("@chatroom")
}

// ---------------------------------------------------------------------------
// Account summary & DB loading helpers
// ---------------------------------------------------------------------------

fn load_account_grants(db: &Connection, account_id: &str) -> rusqlite::Result<Vec<BotGrant>> {
    let mut stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, chat_allowlist, updated_ms
         FROM wechat_bot_grants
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
         FROM wechat_drafts
         WHERE account_id = ?1 AND status IN ('pending', 'approved')
         ORDER BY created_ms DESC
         LIMIT 50",
    )?;
    let rows = stmt.query_map([account_id], load_draft_row)?;
    rows.collect()
}

fn load_account_summary(
    db: &Connection,
    mgr: &WeChatManager,
    account_id: &str,
) -> rusqlite::Result<Option<AccountSummary>> {
    let row = db
        .query_row(
            "SELECT id, mode, label, corp_id, agent_id, app_id, account_handle, display_name,
                    webhook_url, bridge_config_json, status, enabled, ingest_groups,
                    last_connected_ms, last_sync_ms, last_webhook_ms, last_error,
                    created_ms, updated_ms
             FROM wechat_accounts WHERE id = ?1",
            [account_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, i64>(11)? != 0,
                    r.get::<_, i64>(12)? != 0,
                    r.get::<_, Option<i64>>(13)?,
                    r.get::<_, Option<i64>>(14)?,
                    r.get::<_, Option<i64>>(15)?,
                    r.get::<_, Option<String>>(16)?,
                    r.get::<_, i64>(17)?,
                    r.get::<_, i64>(18)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        mode,
        label,
        corp_id,
        agent_id,
        app_id,
        account_handle,
        display_name,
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
        "SELECT COUNT(*) FROM wechat_chats WHERE account_id = ?1",
        [&id],
        |r| r.get(0),
    )?;
    let message_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM wechat_messages WHERE account_id = ?1",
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
        webhook_path: format!("/api/integrations/wechat/accounts/{id}/webhook"),
        id,
        mode,
        label,
        corp_id,
        agent_id,
        app_id,
        account_handle,
        display_name,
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
    mgr: &WeChatManager,
) -> rusqlite::Result<Vec<AccountSummary>> {
    let mut stmt = db.prepare("SELECT id FROM wechat_accounts ORDER BY created_ms ASC, id ASC")?;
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
    let Ok(mut stmt) = db.prepare("SELECT name FROM bots ORDER BY main DESC, lower(name) ASC")
    else {
        return Vec::new();
    };
    stmt.query_map([], |row| row.get::<_, String>(0))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect()
}

// ---------------------------------------------------------------------------
// Account lifecycle (WeCom, Official Account, Personal Browser Box Bridge)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(crate) async fn connect_wecom_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<WeChatManager>,
    corp_id: &str,
    agent_id: i64,
    corp_secret: &str,
    callback_token: Option<&str>,
    encoding_aes_key: Option<&str>,
    label: Option<&str>,
    account_handle: Option<&str>,
    display_name: Option<&str>,
    webhook_url: Option<&str>,
    ingest_groups: bool,
) -> Result<AccountSummary, (StatusCode, String)> {
    let corp_id = validate_corp_id(corp_id).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let agent_id = validate_agent_id(agent_id).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let corp_secret = validate_corp_secret(corp_secret).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let clean_cb_token = match callback_token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_callback_token(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
        None => None,
    };
    let clean_aes_key = match encoding_aes_key.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            Some(validate_encoding_aes_key(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?)
        }
        None => None,
    };
    let validated_webhook = match webhook_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_webhook_url(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
        None => None,
    };
    let clean_handle = match account_handle {
        Some(raw) => validate_optional_plain_strict(raw, 128, "account_handle")
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => None,
    };
    let clean_display = match display_name {
        Some(raw) => validate_optional_plain_strict(raw, 128, "display_name")
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => None,
    };
    let final_label = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_label(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => clean_display
            .clone()
            .unwrap_or_else(|| format!("WeCom ({corp_id})")),
    };

    mgr.wecom_fetch_access_token(&corp_id, &corp_secret, true)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let account_id = format!("wc_{}", random_hex_id());
    let vault_key = vault_key_for_account(&account_id);
    save_account_secret(
        history,
        vault,
        &vault_key,
        &AccountSecret::Wecom {
            corp_id: corp_id.clone(),
            agent_id,
            corp_secret,
            callback_token: clean_cb_token,
            encoding_aes_key: clean_aes_key,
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
        "INSERT INTO wechat_accounts
            (id, mode, label, corp_id, agent_id, account_handle, display_name, webhook_url,
             vault_token_key, status, enabled, ingest_groups, last_connected_ms, created_ms, updated_ms)
         VALUES (?1, 'wecom', ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'connected', 1, ?9, ?10, ?10, ?10)",
        params![
            account_id,
            final_label,
            corp_id,
            agent_id,
            clean_handle,
            clean_display,
            validated_webhook,
            vault_key,
            if ingest_groups { 1 } else { 0 },
            ts,
        ],
    ) {
        let _ = delete_account_secret(history, vault, &vault_key);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not save WeCom account: {err}"),
        ));
    }
    history.notify_changed();
    load_account_summary(&db, mgr, &account_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reload WeChat account.".to_owned(),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Saved WeChat account disappeared.".to_owned(),
            )
        })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn connect_official_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<WeChatManager>,
    app_id: &str,
    app_secret: &str,
    callback_token: Option<&str>,
    encoding_aes_key: Option<&str>,
    label: Option<&str>,
    account_handle: Option<&str>,
    display_name: Option<&str>,
    webhook_url: Option<&str>,
    ingest_groups: bool,
) -> Result<AccountSummary, (StatusCode, String)> {
    let app_id = validate_app_id(app_id).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let app_secret = validate_app_secret(app_secret).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let clean_cb_token = match callback_token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_callback_token(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
        None => None,
    };
    let clean_aes_key = match encoding_aes_key.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            Some(validate_encoding_aes_key(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?)
        }
        None => None,
    };
    let validated_webhook = match webhook_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_webhook_url(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
        None => None,
    };
    let clean_handle = match account_handle {
        Some(raw) => validate_optional_plain_strict(raw, 128, "account_handle")
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => None,
    };
    let clean_display = match display_name {
        Some(raw) => validate_optional_plain_strict(raw, 128, "display_name")
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => None,
    };
    let final_label = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_label(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => clean_display
            .clone()
            .unwrap_or_else(|| format!("WeChat OA ({app_id})")),
    };

    mgr.official_fetch_access_token(&app_id, &app_secret, true)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let account_id = format!("wc_{}", random_hex_id());
    let vault_key = vault_key_for_account(&account_id);
    save_account_secret(
        history,
        vault,
        &vault_key,
        &AccountSecret::OfficialAccount {
            app_id: app_id.clone(),
            app_secret,
            callback_token: clean_cb_token,
            encoding_aes_key: clean_aes_key,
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
        "INSERT INTO wechat_accounts
            (id, mode, label, app_id, account_handle, display_name, webhook_url,
             vault_token_key, status, enabled, ingest_groups, last_connected_ms, created_ms, updated_ms)
         VALUES (?1, 'official_account', ?2, ?3, ?4, ?5, ?6, ?7, 'connected', 1, ?8, ?9, ?9, ?9)",
        params![
            account_id,
            final_label,
            app_id,
            clean_handle,
            clean_display,
            validated_webhook,
            vault_key,
            if ingest_groups { 1 } else { 0 },
            ts,
        ],
    ) {
        let _ = delete_account_secret(history, vault, &vault_key);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not save WeChat Official Account: {err}"),
        ));
    }
    history.notify_changed();
    load_account_summary(&db, mgr, &account_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reload WeChat account.".to_owned(),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Saved WeChat account disappeared.".to_owned(),
            )
        })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn connect_browser_bridge_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<WeChatManager>,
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
        && let Some(env_url) = WeChatManager::default_bridge_url()
    {
        validate_bridge_url(&env_url).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    }
    let clean_session_mode = validate_session_mode(session_mode.unwrap_or("browser_box"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let final_label = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_label(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => "WeChat Personal".to_owned(),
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
            "Could not serialize WeChat bridge configuration.".to_owned(),
        )
    })?;

    let account_id = format!("wc_{}", random_hex_id());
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
        "INSERT INTO wechat_accounts
            (id, mode, label, account_handle, display_name, vault_token_key, bridge_config_json,
             status, enabled, ingest_groups, last_connected_ms, last_error, created_ms, updated_ms)
         VALUES (?1, 'browser_bridge', ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10, ?11, ?11)",
        params![
            account_id,
            final_label,
            start_outcome.account_handle,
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
            format!("Could not save WeChat bridge account: {err}"),
        ));
    }

    if config.bridge_url.is_some() || mgr.bridge_ready() {
        mgr.start_poller(&account_id, vault.cloned());
    }
    history.notify_changed();
    load_account_summary(&db, mgr, &account_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reload WeChat account.".to_owned(),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Saved WeChat account disappeared.".to_owned(),
            )
        })
}

pub(crate) async fn delete_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<WeChatManager>,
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
            "SELECT mode, vault_token_key, bridge_config_json FROM wechat_accounts WHERE id = ?1",
            [account_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not inspect WeChat account.".to_owned(),
            )
        })?
    };
    let Some((mode, vault_key, bridge_json)) = existing else {
        return Err((StatusCode::NOT_FOUND, "WeChat account not found.".to_owned()));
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
                AccountSecret::Wecom { .. } | AccountSecret::OfficialAccount { .. } => None,
            });
        let config: BridgeConfig = bridge_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        mgr.bridge_logout_remote(account_id, &config, bridge_token.as_deref())
            .await;
    }

    // Strict Vault error propagation: abort before dropping the row if secret deletion fails.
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
        db.execute("DELETE FROM wechat_accounts WHERE id = ?1", [account_id])
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not delete WeChat account.".to_owned(),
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
// Inbound webhook verification (GET echostr) & ingestion (POST SHA-1 verified)
// ---------------------------------------------------------------------------

struct WebhookAccountAuth {
    mode: String,
    ingest_groups: bool,
    callback_token: String,
    encoding_aes_key: Option<String>,
    expected_receive_id: Option<String>,
}

fn load_webhook_account_auth(
    history: &History,
    vault: Option<&Vault>,
    account_id: &str,
) -> Result<WebhookAccountAuth, (StatusCode, String)> {
    let (mode, vault_key, enabled, ingest_groups) = {
        let db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.".to_owned(),
            )
        })?;
        let row: Option<(String, Option<String>, bool, bool)> = db
            .query_row(
                "SELECT mode, vault_token_key, enabled, ingest_groups FROM wechat_accounts WHERE id = ?1",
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
                    "Could not load WeChat account.".to_owned(),
                )
            })?;
        let Some(found) = row else {
            return Err((StatusCode::NOT_FOUND, "WeChat account not found.".to_owned()));
        };
        found
    };

    if !matches!(mode.as_str(), "wecom" | "official_account") {
        return Err((
            StatusCode::BAD_REQUEST,
            "WeChat webhooks are only supported for WeCom and Official Account modes.".to_owned(),
        ));
    }
    if !enabled {
        return Err((
            StatusCode::FORBIDDEN,
            "WeChat account is disabled.".to_owned(),
        ));
    }
    let vault_key = vault_key.ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            "WeChat account has no stored credentials.".to_owned(),
        )
    })?;
    let secret = load_account_secret(history, vault, &vault_key)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                "WeChat credentials not found in secure storage.".to_owned(),
            )
        })?;
    let (callback_token, encoding_aes_key, expected_receive_id) = match secret {
        AccountSecret::Wecom {
            corp_id,
            callback_token,
            encoding_aes_key,
            ..
        } => (
            callback_token,
            encoding_aes_key,
            (!corp_id.trim().is_empty()).then_some(corp_id),
        ),
        AccountSecret::OfficialAccount {
            app_id,
            callback_token,
            encoding_aes_key,
            ..
        } => (
            callback_token,
            encoding_aes_key,
            (!app_id.trim().is_empty()).then_some(app_id),
        ),
        AccountSecret::BrowserBridge { .. } => {
            return Err((
                StatusCode::BAD_REQUEST,
                "WeChat account credentials do not match webhook mode.".to_owned(),
            ));
        }
    };
    let callback_token = callback_token
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                "WeChat account has no callback_token configured.".to_owned(),
            )
        })?;
    let encoding_aes_key = encoding_aes_key
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty());

    Ok(WebhookAccountAuth {
        mode,
        ingest_groups,
        callback_token,
        encoding_aes_key,
        expected_receive_id,
    })
}

fn map_decrypt_callback_error(err: DecryptCallbackError) -> (StatusCode, String) {
    match err {
        DecryptCallbackError::ReceiveIdMismatch => (StatusCode::UNAUTHORIZED, err.to_string()),
        DecryptCallbackError::InvalidKey(_) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        DecryptCallbackError::InvalidCiphertext(_)
        | DecryptCallbackError::InvalidPadding(_)
        | DecryptCallbackError::InvalidPayload(_) => (StatusCode::BAD_REQUEST, err.to_string()),
    }
}

const WEBHOOK_MAX_CLOCK_SKEW_SECS: i64 = 300;

fn validate_webhook_timestamp(raw: &str) -> Result<&str, (StatusCode, String)> {
    let ts_secs = raw.parse::<i64>().map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            "Invalid WeChat webhook timestamp.".to_owned(),
        )
    })?;
    let now_secs = now() / 1000;
    if (now_secs - ts_secs).abs() > WEBHOOK_MAX_CLOCK_SKEW_SECS {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Expired or out-of-window WeChat webhook timestamp.".to_owned(),
        ));
    }
    Ok(raw)
}

pub(crate) fn verify_webhook_challenge(
    history: &History,
    vault: Option<&Vault>,
    account_id: &str,
    query: &WebhookQuery,
) -> Result<String, (StatusCode, String)> {
    let auth = load_webhook_account_auth(history, vault, account_id)?;
    let timestamp = query
        .timestamp
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, "Missing timestamp parameter.".to_owned()))?;
    validate_webhook_timestamp(timestamp)?;
    let nonce = query
        .nonce
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, "Missing nonce parameter.".to_owned()))?;
    let echostr = query
        .echostr
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "Missing echostr parameter.".to_owned()))?;

    if let Some(msg_sig) = query
        .msg_signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !verify_callback_signature(
            &auth.callback_token,
            timestamp,
            nonce,
            Some(echostr),
            msg_sig,
        ) {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Invalid WeChat webhook signature.".to_owned(),
            ));
        }
        if let Some(aes_key) = auth.encoding_aes_key.as_deref() {
            return decrypt_wechat_callback(aes_key, echostr, auth.expected_receive_id.as_deref())
                .map_err(map_decrypt_callback_error);
        }
        return Ok(echostr.to_owned());
    }

    if let Some(sig) = query
        .signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if auth.mode == "wecom" && auth.encoding_aes_key.is_some() {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Encrypted WeCom webhook verification requires msg_signature.".to_owned(),
            ));
        }
        if !verify_callback_signature(&auth.callback_token, timestamp, nonce, None, sig) {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Invalid WeChat webhook signature.".to_owned(),
            ));
        }
        return Ok(echostr.to_owned());
    }

    Err((
        StatusCode::UNAUTHORIZED,
        "Missing signature or msg_signature parameter.".to_owned(),
    ))
}

pub(crate) fn ingest_webhook_payload(
    history: &History,
    vault: Option<&Vault>,
    account_id: &str,
    query: &WebhookQuery,
    raw_body: &[u8],
) -> Result<(usize, usize), (StatusCode, String)> {
    let auth = load_webhook_account_auth(history, vault, account_id)?;
    let ingest_groups = auth.ingest_groups;
    let timestamp = query
        .timestamp
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, "Missing timestamp parameter.".to_owned()))?;
    validate_webhook_timestamp(timestamp)?;
    let nonce = query
        .nonce
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, "Missing nonce parameter.".to_owned()))?;

    let encrypted_field = extract_encrypted_field(raw_body);
    let batch = if let Some(msg_sig) = query
        .msg_signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let Some(enc) = encrypted_field.as_deref() else {
            return Err((
                StatusCode::UNAUTHORIZED,
                "msg_signature requires an Encrypt field in the webhook payload.".to_owned(),
            ));
        };
        if !verify_callback_signature(&auth.callback_token, timestamp, nonce, Some(enc), msg_sig) {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Invalid WeChat webhook signature.".to_owned(),
            ));
        }
        if let Some(aes_key) = auth.encoding_aes_key.as_deref() {
            let decrypted =
                decrypt_wechat_callback(aes_key, enc, auth.expected_receive_id.as_deref())
                    .map_err(map_decrypt_callback_error)?;
            parse_webhook_messages(decrypted.as_bytes()).map_err(|e| (StatusCode::BAD_REQUEST, e))?
        } else {
            parse_webhook_messages(raw_body).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "Encrypted WeChat callback received, but encoding_aes_key is not configured for this account."
                        .to_owned(),
                )
            })?
        }
    } else if let Some(sig) = query
        .signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if auth.encoding_aes_key.is_some() {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Encrypted WeChat webhook requires msg_signature.".to_owned(),
            ));
        }
        if !verify_callback_signature(&auth.callback_token, timestamp, nonce, None, sig) {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Invalid WeChat webhook signature.".to_owned(),
            ));
        }
        parse_webhook_messages(raw_body).map_err(|e| {
            if encrypted_field.is_some() {
                (
                    StatusCode::BAD_REQUEST,
                    "Encrypted WeChat callback requires msg_signature and encoding_aes_key."
                        .to_owned(),
                )
            } else {
                (StatusCode::BAD_REQUEST, e)
            }
        })?
    } else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Missing signature or msg_signature parameter.".to_owned(),
        ));
    };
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
                "Could not start WeChat webhook transaction.".to_owned(),
            )
        })?;
        let still_enabled: bool = tx
            .query_row(
                "SELECT enabled FROM wechat_accounts WHERE id = ?1",
                [account_id],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not verify WeChat account state.".to_owned(),
                )
            })?
            .unwrap_or(false);
        if !still_enabled {
            return Err((
                StatusCode::FORBIDDEN,
                "WeChat account is disabled.".to_owned(),
            ));
        }
        for msg in batch.messages {
            let outcome = upsert_message_row(&tx, account_id, &msg, ingest_groups).map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not store WeChat webhook message.".to_owned(),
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
            "UPDATE wechat_accounts
             SET account_handle = COALESCE(account_handle, ?2),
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
                "Could not update WeChat webhook timestamp.".to_owned(),
            )
        })?;
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit WeChat webhook transaction.".to_owned(),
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
                "Could not load WeChat accounts.",
            );
        }
    };
    let bots = list_workspace_bots(&db);
    let bridge_ready = mgr.bridge_ready();
    Json(AccountsResponse {
        accounts,
        bots,
        vault_configured: w.vault.is_some(),
        wecom_ready: true,
        official_account_ready: true,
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
    let mode = match validate_mode(body.mode.as_deref().unwrap_or("wecom")) {
        Ok(m) => m,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };
    let ingest_groups = body.ingest_groups.unwrap_or(true);
    let result = match mode {
        "wecom" => {
            let Some(corp_id) = body.corp_id.as_deref() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "corp_id is required for WeCom accounts.",
                );
            };
            let Some(agent_id) = body.agent_id else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "agent_id is required for WeCom accounts.",
                );
            };
            let Some(corp_secret) = body.corp_secret.as_deref() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "corp_secret is required for WeCom accounts.",
                );
            };
            connect_wecom_account(
                &w.history,
                w.vault.as_ref(),
                &mgr,
                corp_id,
                agent_id,
                corp_secret,
                body.callback_token.as_deref(),
                body.encoding_aes_key.as_deref(),
                body.label.as_deref(),
                body.account_handle.as_deref(),
                body.display_name.as_deref(),
                body.webhook_url.as_deref(),
                ingest_groups,
            )
            .await
        }
        "official_account" => {
            let Some(app_id) = body.app_id.as_deref() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "app_id is required for WeChat Official Accounts.",
                );
            };
            let Some(app_secret) = body.app_secret.as_deref() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "app_secret is required for WeChat Official Accounts.",
                );
            };
            connect_official_account(
                &w.history,
                w.vault.as_ref(),
                &mgr,
                app_id,
                app_secret,
                body.callback_token.as_deref(),
                body.encoding_aes_key.as_deref(),
                body.label.as_deref(),
                body.account_handle.as_deref(),
                body.display_name.as_deref(),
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
    let existing: Option<(
        String,
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
        Option<i64>,
        Option<String>,
    )> = {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        match db
            .query_row(
                "SELECT mode, vault_token_key, bridge_config_json, enabled, corp_id, agent_id, app_id
                 FROM wechat_accounts WHERE id = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
        {
            Ok(row) => row,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat account.",
                );
            }
        }
    };
    let Some((mode, vault_key, bridge_json, current_enabled, db_corp_id, db_agent_id, db_app_id)) =
        existing
    else {
        return json_error(StatusCode::NOT_FOUND, "WeChat account not found.");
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
    let new_handle = match body.account_handle {
        Some(ref raw) => match validate_optional_plain_strict(raw, 128, "account_handle") {
            Ok(v) => Some(v),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };
    let new_display = match body.display_name {
        Some(ref raw) => match validate_optional_plain_strict(raw, 128, "display_name") {
            Ok(v) => Some(v),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };
    if let Some(ref raw_aes) = body.encoding_aes_key
        && !raw_aes.trim().is_empty()
        && let Err(err) = validate_encoding_aes_key(raw_aes)
    {
        return json_error(StatusCode::BAD_REQUEST, err);
    }

    let next_enabled = body.enabled.unwrap_or(current_enabled);
    let mut updated_corp_id: Option<String> = None;
    let mut updated_agent_id: Option<i64> = None;
    let mut updated_app_id: Option<String> = None;
    let mut verified_api_creds = false;
    let mut api_enable_outcome: Option<Result<(), String>> = None;
    let mut updated_bridge_json: Option<String> = None;
    let mut pending_secret: Option<AccountSecret> = None;
    let key_name = vault_key.unwrap_or_else(|| vault_key_for_account(&id));
    let mut effective_bridge_cfg: BridgeConfig = bridge_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let mut effective_bridge_token: Option<Option<String>> = None;

    // Phase 1 & 2: Validate all mode-specific fields and perform network verification
    // BEFORE mutating Vault/secret storage or SQLite.
    if mode == "wecom" {
        let mutating_creds = body.corp_id.is_some()
            || body.agent_id.is_some()
            || body.corp_secret.is_some()
            || body.callback_token.is_some()
            || body.encoding_aes_key.is_some();
        if mutating_creds || body.enabled == Some(true) {
            let current = match load_account_secret(&w.history, w.vault.as_ref(), &key_name) {
                Ok(sec) => sec,
                Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
            };
            let (old_corp_id, old_agent_id, old_secret, old_cb_token, old_aes_key) = match current {
                Some(AccountSecret::Wecom {
                    corp_id,
                    agent_id,
                    corp_secret,
                    callback_token,
                    encoding_aes_key,
                }) => (
                    Some(corp_id),
                    Some(agent_id),
                    Some(corp_secret),
                    callback_token,
                    encoding_aes_key,
                ),
                _ => (db_corp_id.clone(), db_agent_id, None, None, None),
            };
            let next_corp_id = match body.corp_id {
                Some(ref raw) => match validate_corp_id(raw) {
                    Ok(v) => v,
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => match old_corp_id {
                    Some(v) => v,
                    None => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            "corp_id is missing from stored WeCom credentials.",
                        );
                    }
                },
            };
            let next_agent_id = match body.agent_id {
                Some(raw) => match validate_agent_id(raw) {
                    Ok(v) => v,
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => match old_agent_id {
                    Some(v) => v,
                    None => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            "agent_id is missing from stored WeCom credentials.",
                        );
                    }
                },
            };
            let next_secret = match body.corp_secret {
                Some(ref raw) => match validate_corp_secret(raw) {
                    Ok(v) => v,
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => match old_secret {
                    Some(v) => v,
                    None => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            "corp_secret is missing from stored WeCom credentials.",
                        );
                    }
                },
            };
            let next_cb_token = match body.callback_token {
                Some(ref raw) if raw.trim().is_empty() => None,
                Some(ref raw) => match validate_callback_token(raw) {
                    Ok(v) => Some(v),
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => old_cb_token,
            };
            let next_aes_key = match body.encoding_aes_key {
                Some(ref raw) if raw.trim().is_empty() => None,
                Some(ref raw) => match validate_encoding_aes_key(raw) {
                    Ok(v) => Some(v),
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => old_aes_key,
            };
            if body.corp_id.is_some() || body.corp_secret.is_some() {
                if let Err(err) = mgr
                    .wecom_fetch_access_token(&next_corp_id, &next_secret, true)
                    .await
                {
                    return json_error(StatusCode::BAD_REQUEST, err);
                }
                verified_api_creds = true;
                if body.enabled == Some(true) {
                    api_enable_outcome = Some(Ok(()));
                }
            } else if body.enabled == Some(true) {
                api_enable_outcome = Some(
                    mgr.wecom_fetch_access_token(&next_corp_id, &next_secret, true)
                        .await
                        .map(|_| ()),
                );
            }
            if mutating_creds {
                pending_secret = Some(AccountSecret::Wecom {
                    corp_id: next_corp_id.clone(),
                    agent_id: next_agent_id,
                    corp_secret: next_secret,
                    callback_token: next_cb_token,
                    encoding_aes_key: next_aes_key,
                });
                updated_corp_id = Some(next_corp_id);
                updated_agent_id = Some(next_agent_id);
            }
        }
    } else if mode == "official_account" {
        let mutating_creds = body.app_id.is_some()
            || body.app_secret.is_some()
            || body.callback_token.is_some()
            || body.encoding_aes_key.is_some();
        if mutating_creds || body.enabled == Some(true) {
            let current = match load_account_secret(&w.history, w.vault.as_ref(), &key_name) {
                Ok(sec) => sec,
                Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
            };
            let (old_app_id, old_secret, old_cb_token, old_aes_key) = match current {
                Some(AccountSecret::OfficialAccount {
                    app_id,
                    app_secret,
                    callback_token,
                    encoding_aes_key,
                }) => (Some(app_id), Some(app_secret), callback_token, encoding_aes_key),
                _ => (db_app_id.clone(), None, None, None),
            };
            let next_app_id = match body.app_id {
                Some(ref raw) => match validate_app_id(raw) {
                    Ok(v) => v,
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => match old_app_id {
                    Some(v) => v,
                    None => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            "app_id is missing from stored Official Account credentials.",
                        );
                    }
                },
            };
            let next_secret = match body.app_secret {
                Some(ref raw) => match validate_app_secret(raw) {
                    Ok(v) => v,
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => match old_secret {
                    Some(v) => v,
                    None => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            "app_secret is missing from stored Official Account credentials.",
                        );
                    }
                },
            };
            let next_cb_token = match body.callback_token {
                Some(ref raw) if raw.trim().is_empty() => None,
                Some(ref raw) => match validate_callback_token(raw) {
                    Ok(v) => Some(v),
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => old_cb_token,
            };
            let next_aes_key = match body.encoding_aes_key {
                Some(ref raw) if raw.trim().is_empty() => None,
                Some(ref raw) => match validate_encoding_aes_key(raw) {
                    Ok(v) => Some(v),
                    Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
                },
                None => old_aes_key,
            };
            if body.app_id.is_some() || body.app_secret.is_some() {
                if let Err(err) = mgr
                    .official_fetch_access_token(&next_app_id, &next_secret, true)
                    .await
                {
                    return json_error(StatusCode::BAD_REQUEST, err);
                }
                verified_api_creds = true;
                if body.enabled == Some(true) {
                    api_enable_outcome = Some(Ok(()));
                }
            } else if body.enabled == Some(true) {
                api_enable_outcome = Some(
                    mgr.official_fetch_access_token(&next_app_id, &next_secret, true)
                        .await
                        .map(|_| ()),
                );
            }
            if mutating_creds {
                pending_secret = Some(AccountSecret::OfficialAccount {
                    app_id: next_app_id.clone(),
                    app_secret: next_secret,
                    callback_token: next_cb_token,
                    encoding_aes_key: next_aes_key,
                });
                updated_app_id = Some(next_app_id);
            }
        }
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
                        "Could not serialize WeChat bridge configuration.",
                    );
                }
            }
        }
        if (body.enabled == Some(true) || (next_enabled && body.bridge_url.is_some()))
            && effective_bridge_cfg.bridge_url.is_none()
            && !mgr.bridge_ready()
        {
            return json_error(StatusCode::BAD_REQUEST, BROWSER_BRIDGE_HINT);
        }
        if let Some(ref raw_tok) = body.bridge_token {
            let existing_session =
                match load_account_secret(&w.history, w.vault.as_ref(), &key_name) {
                    Ok(sec) => sec.and_then(|sec| match sec {
                        AccountSecret::BrowserBridge { session_token, .. } => session_token,
                        AccountSecret::Wecom { .. } | AccountSecret::OfficialAccount { .. } => None,
                    }),
                    Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
                };
            let next_tok = (!raw_tok.trim().is_empty()).then(|| raw_tok.trim().to_owned());
            pending_secret = Some(AccountSecret::BrowserBridge {
                bridge_token: next_tok.clone(),
                session_token: existing_session,
            });
            effective_bridge_token = Some(next_tok);
        }
    }

    let mut bridge_enable_outcome: Option<Result<crate::wechat_runtime::BridgeStartOutcome, String>> =
        None;
    if mode == "browser_bridge" && body.enabled == Some(true) {
        let bridge_token = match effective_bridge_token {
            Some(tok) => tok,
            None => match load_account_secret(&w.history, w.vault.as_ref(), &key_name) {
                Ok(sec) => sec.and_then(|s| match s {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    AccountSecret::Wecom { .. } | AccountSecret::OfficialAccount { .. } => None,
                }),
                Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
            },
        };
        bridge_enable_outcome = Some(
            mgr.bridge_status(&id, &effective_bridge_cfg, bridge_token.as_deref())
                .await,
        );
    }

    // Phase 3: All validation & probes passed; persist secret then DB transaction.
    let saved_secret = if let Some(ref secret_to_save) = pending_secret {
        if let Err(err) = save_account_secret(&w.history, w.vault.as_ref(), &key_name, secret_to_save)
        {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
        }
        true
    } else {
        false
    };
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
            "Could not start WeChat account update transaction.",
        );
    };
    if let Some(ref lbl) = new_label {
        if tx
            .execute(
                "UPDATE wechat_accounts SET label = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, lbl, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat account label.",
            );
        }
    }
    if let Some(ingest) = body.ingest_groups {
        if tx
            .execute(
                "UPDATE wechat_accounts SET ingest_groups = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, if ingest { 1 } else { 0 }, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat group ingestion setting.",
            );
        }
    }
    if let Some(wh) = new_webhook {
        if tx
            .execute(
                "UPDATE wechat_accounts SET webhook_url = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, wh, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat webhook URL.",
            );
        }
    }
    if let Some(handle) = new_handle {
        if tx
            .execute(
                "UPDATE wechat_accounts SET account_handle = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, handle, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat account handle.",
            );
        }
    }
    if let Some(display) = new_display {
        if tx
            .execute(
                "UPDATE wechat_accounts SET display_name = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, display, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat display name.",
            );
        }
    }
    if saved_secret {
        if tx
            .execute(
                "UPDATE wechat_accounts
                 SET vault_token_key = COALESCE(?2, vault_token_key), updated_ms = ?3
                 WHERE id = ?1",
                params![id, key_name, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not persist WeChat credential key.",
            );
        }
    }
    if let Some(ref cid) = updated_corp_id {
        if tx
            .execute(
                "UPDATE wechat_accounts SET corp_id = ?2, agent_id = COALESCE(?3, agent_id), updated_ms = ?4 WHERE id = ?1",
                params![id, cid, updated_agent_id, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeCom account details.",
            );
        }
    }
    if let Some(ref aid) = updated_app_id {
        if tx
            .execute(
                "UPDATE wechat_accounts SET app_id = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, aid, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat Official Account details.",
            );
        }
    }
    if verified_api_creds && next_enabled {
        if tx
            .execute(
                "UPDATE wechat_accounts
                 SET status = 'connected', last_error = NULL, last_connected_ms = ?2, updated_ms = ?2
                 WHERE id = ?1",
                params![id, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat connection state.",
            );
        }
    }
    if let Some(ref cfg_json) = updated_bridge_json {
        if tx
            .execute(
                "UPDATE wechat_accounts SET bridge_config_json = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, cfg_json, ts],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat bridge configuration.",
            );
        }
    }
    if let Some(en) = body.enabled {
        let res = if !en {
            tx.execute(
                "UPDATE wechat_accounts SET enabled = 0, status = 'disconnected', updated_ms = ?2 WHERE id = ?1",
                params![id, ts],
            )
        } else if mode == "browser_bridge" {
            match bridge_enable_outcome.as_ref() {
                Some(Ok(out)) => {
                    let connected_ms = (out.status == "connected").then_some(ts);
                    tx.execute(
                        "UPDATE wechat_accounts
                         SET enabled = 1,
                             status = ?2,
                             display_name = COALESCE(?3, display_name),
                             account_handle = COALESCE(?4, account_handle),
                             last_connected_ms = COALESCE(?5, last_connected_ms),
                             last_error = ?6,
                             updated_ms = ?7
                         WHERE id = ?1",
                        params![
                            id,
                            out.status,
                            out.display_name,
                            out.account_handle,
                            connected_ms,
                            out.last_error,
                            ts
                        ],
                    )
                }
                Some(Err(err)) => tx.execute(
                    "UPDATE wechat_accounts
                     SET enabled = 1, status = 'error', last_error = ?2, updated_ms = ?3
                     WHERE id = ?1",
                    params![id, err, ts],
                ),
                None => tx.execute(
                    "UPDATE wechat_accounts
                     SET enabled = 1, status = 'disconnected', updated_ms = ?2
                     WHERE id = ?1",
                    params![id, ts],
                ),
            }
        } else {
            match api_enable_outcome.as_ref() {
                Some(Ok(())) => tx.execute(
                    "UPDATE wechat_accounts
                     SET enabled = 1, status = 'connected', last_error = NULL,
                         last_connected_ms = ?2, updated_ms = ?2
                     WHERE id = ?1",
                    params![id, ts],
                ),
                Some(Err(err)) => tx.execute(
                    "UPDATE wechat_accounts
                     SET enabled = 1, status = 'error', last_error = ?2, updated_ms = ?3
                     WHERE id = ?1",
                    params![id, err, ts],
                ),
                None => tx.execute(
                    "UPDATE wechat_accounts
                     SET enabled = 1, status = 'disconnected', updated_ms = ?2
                     WHERE id = ?1",
                    params![id, ts],
                ),
            }
        };
        if res.is_err() {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat account status.",
            );
        }
    }
    if tx.commit().is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit WeChat account changes.",
        );
    }
    if body.enabled == Some(false) {
        mgr.stop_poller(&id);
        mgr.clear_live_state(&id);
    } else if mode == "browser_bridge"
        && next_enabled
        && (body.enabled == Some(true)
            || body.bridge_url.is_some()
            || body.bridge_token.is_some()
            || body.session_mode.is_some())
    {
        if let Some(Err(ref err)) = bridge_enable_outcome {
            mgr.set_live_state(
                &id,
                crate::wechat_runtime::LiveState {
                    status: "error".into(),
                    last_error: Some(err.clone()),
                    qr: None,
                    qr_expires_ms: None,
                },
            );
        }
        mgr.start_poller(&id, w.vault.clone());
    }
    w.history.notify_changed();
    match load_account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "WeChat account not found."),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload WeChat account.",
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
        match db
            .query_row(
                "SELECT mode, vault_token_key, bridge_config_json FROM wechat_accounts WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
        {
            Ok(row) => row,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat account.",
                );
            }
        }
    };
    let Some((mode, vault_key, bridge_json)) = row else {
        return json_error(StatusCode::NOT_FOUND, "WeChat account not found.");
    };
    let Some(key) = vault_key else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "WeChat account has no stored credentials.",
        );
    };
    let secret = match load_account_secret(&w.history, w.vault.as_ref(), &key) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "WeChat credentials not found in secure storage.",
            );
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let ts = now();
    match (mode.as_str(), secret) {
        (
            "wecom",
            AccountSecret::Wecom {
                corp_id,
                agent_id,
                corp_secret,
                ..
            },
        ) => match mgr.wecom_fetch_access_token(&corp_id, &corp_secret, true).await {
            Ok(info) => {
                let Ok(db) = w.history.db() else {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not open workspace history.",
                    );
                };
                if db
                    .execute(
                        "UPDATE wechat_accounts
                         SET status = CASE WHEN enabled = 1 THEN 'connected' ELSE status END,
                             last_connected_ms = ?2, last_error = NULL, updated_ms = ?2
                         WHERE id = ?1",
                        params![id, ts],
                    )
                    .is_err()
                {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not update WeChat account status.",
                    );
                }
                w.history.notify_changed();
                Json(json!({
                    "ok": true,
                    "mode": "wecom",
                    "corp_id": corp_id,
                    "agent_id": agent_id,
                    "expires_in_secs": info.expires_in_secs,
                    "status": "connected",
                }))
                .into_response()
            }
            Err(err) => {
                let Ok(db) = w.history.db() else {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not open workspace history.",
                    );
                };
                if db
                    .execute(
                        "UPDATE wechat_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1",
                        params![id, err, ts],
                    )
                    .is_err()
                {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not persist WeChat test error.",
                    );
                }
                w.history.notify_changed();
                Json(json!({
                    "ok": false,
                    "mode": "wecom",
                    "status": "error",
                    "error": err,
                }))
                .into_response()
            }
        },
        (
            "official_account",
            AccountSecret::OfficialAccount {
                app_id, app_secret, ..
            },
        ) => match mgr
            .official_fetch_access_token(&app_id, &app_secret, true)
            .await
        {
            Ok(info) => {
                let Ok(db) = w.history.db() else {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not open workspace history.",
                    );
                };
                if db
                    .execute(
                        "UPDATE wechat_accounts
                         SET status = CASE WHEN enabled = 1 THEN 'connected' ELSE status END,
                             last_connected_ms = ?2, last_error = NULL, updated_ms = ?2
                         WHERE id = ?1",
                        params![id, ts],
                    )
                    .is_err()
                {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not update WeChat account status.",
                    );
                }
                w.history.notify_changed();
                Json(json!({
                    "ok": true,
                    "mode": "official_account",
                    "app_id": app_id,
                    "expires_in_secs": info.expires_in_secs,
                    "status": "connected",
                }))
                .into_response()
            }
            Err(err) => {
                let Ok(db) = w.history.db() else {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not open workspace history.",
                    );
                };
                if db
                    .execute(
                        "UPDATE wechat_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1",
                        params![id, err, ts],
                    )
                    .is_err()
                {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not persist WeChat test error.",
                    );
                }
                w.history.notify_changed();
                Json(json!({
                    "ok": false,
                    "mode": "official_account",
                    "status": "error",
                    "error": err,
                }))
                .into_response()
            }
        },
        ("browser_bridge", AccountSecret::BrowserBridge { bridge_token, .. }) => {
            let cfg: BridgeConfig = bridge_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            match mgr.bridge_status(&id, &cfg, bridge_token.as_deref()).await {
                Ok(out) => {
                    let Ok(db) = w.history.db() else {
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Could not open workspace history.",
                        );
                    };
                    if db
                        .execute(
                            "UPDATE wechat_accounts
                             SET status = CASE WHEN enabled = 1 THEN ?2 ELSE status END,
                                 display_name = COALESCE(?3, display_name),
                                 account_handle = COALESCE(?4, account_handle),
                                 last_error = ?5, updated_ms = ?6
                             WHERE id = ?1",
                            params![
                                id,
                                out.status,
                                out.display_name,
                                out.account_handle,
                                out.last_error,
                                ts
                            ],
                        )
                        .is_err()
                    {
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Could not update WeChat bridge status.",
                        );
                    }
                    w.history.notify_changed();
                    Json(json!({
                        "ok": out.status == "connected" || out.status == "pairing",
                        "mode": "browser_bridge",
                        "account_handle": out.account_handle,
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
            "WeChat credential type does not match account mode.",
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
        match db
            .query_row(
                "SELECT mode, enabled, vault_token_key FROM wechat_accounts WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)),
            )
            .optional()
        {
            Ok(row) => row,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat account.",
                );
            }
        }
    };
    let Some((mode, enabled, vault_key)) = mode_and_enabled else {
        return json_error(StatusCode::NOT_FOUND, "WeChat account not found.");
    };
    if !enabled {
        return json_error(
            StatusCode::CONFLICT,
            "WeChat account is disconnected. Connect it before syncing.",
        );
    }

    match mode.as_str() {
        "wecom" => {
            let Some(key) = vault_key else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "WeChat account has no stored credentials.",
                );
            };
            let (corp_id, corp_secret) =
                match load_account_secret(&w.history, w.vault.as_ref(), &key) {
                    Ok(Some(AccountSecret::Wecom {
                        corp_id,
                        corp_secret,
                        ..
                    })) => (corp_id, corp_secret),
                    _ => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            "WeCom credentials not found.",
                        );
                    }
                };
            match mgr.wecom_fetch_access_token(&corp_id, &corp_secret, true).await {
                Ok(_) => {
                    let ts = now();
                    let Ok(db) = w.history.db() else {
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Could not open workspace history.",
                        );
                    };
                    if db
                        .execute(
                            "UPDATE wechat_accounts
                             SET last_sync_ms = ?2, last_connected_ms = ?2,
                                 status = 'connected', last_error = NULL, updated_ms = ?2
                             WHERE id = ?1 AND enabled = 1",
                            params![id, ts],
                        )
                        .is_err()
                    {
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Could not record WeCom sync state.",
                        );
                    }
                    w.history.notify_changed();
                    Json(json!({
                        "ok": true,
                        "account_id": id,
                        "synced_messages": 0,
                        "triggered_events": 0,
                        "note": "WeCom API verified; inbound messages arrive via callback webhook.",
                    }))
                    .into_response()
                }
                Err(err) => json_error(StatusCode::BAD_GATEWAY, err),
            }
        }
        "official_account" => {
            let Some(key) = vault_key else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "WeChat account has no stored credentials.",
                );
            };
            let (app_id, app_secret) =
                match load_account_secret(&w.history, w.vault.as_ref(), &key) {
                    Ok(Some(AccountSecret::OfficialAccount {
                        app_id, app_secret, ..
                    })) => (app_id, app_secret),
                    _ => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            "WeChat Official Account credentials not found.",
                        );
                    }
                };
            match mgr
                .official_fetch_access_token(&app_id, &app_secret, true)
                .await
            {
                Ok(_) => {
                    let ts = now();
                    let Ok(db) = w.history.db() else {
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Could not open workspace history.",
                        );
                    };
                    if db
                        .execute(
                            "UPDATE wechat_accounts
                             SET last_sync_ms = ?2, last_connected_ms = ?2,
                                 status = 'connected', last_error = NULL, updated_ms = ?2
                             WHERE id = ?1 AND enabled = 1",
                            params![id, ts],
                        )
                        .is_err()
                    {
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Could not record Official Account sync state.",
                        );
                    }
                    w.history.notify_changed();
                    Json(json!({
                        "ok": true,
                        "account_id": id,
                        "synced_messages": 0,
                        "triggered_events": 0,
                        "note": "WeChat Official Account API verified; inbound messages arrive via callback webhook.",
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
        _ => json_error(StatusCode::BAD_REQUEST, "Unsupported WeChat account mode."),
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
        match db
            .query_row(
                "SELECT mode, vault_token_key, bridge_config_json FROM wechat_accounts WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
        {
            Ok(row) => row,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat account.",
                );
            }
        }
    };
    let Some((mode, vault_key, bridge_json)) = row else {
        return json_error(StatusCode::NOT_FOUND, "WeChat account not found.");
    };
    let Some(key) = vault_key else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "WeChat account has no stored credentials.",
        );
    };
    let secret = match load_account_secret(&w.history, w.vault.as_ref(), &key) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "WeChat credentials not found in secure storage.",
            );
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let ts = now();
    match (mode.as_str(), secret) {
        (
            "wecom",
            AccountSecret::Wecom {
                corp_id,
                corp_secret,
                ..
            },
        ) => {
            if let Err(err) = mgr.wecom_fetch_access_token(&corp_id, &corp_secret, true).await {
                return json_error(StatusCode::BAD_GATEWAY, err);
            }
            let Ok(db) = w.history.db() else {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            };
            if db
                .execute(
                    "UPDATE wechat_accounts
                     SET enabled = 1, status = 'connected', last_connected_ms = ?2, last_error = NULL, updated_ms = ?2
                     WHERE id = ?1",
                    params![id, ts],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not update WeChat account status.",
                );
            }
            w.history.notify_changed();
            match load_account_summary(&db, &mgr, &id) {
                Ok(Some(summary)) => Json(summary).into_response(),
                Ok(None) => json_error(StatusCode::NOT_FOUND, "WeChat account not found."),
                Err(_) => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not reload WeChat account.",
                ),
            }
        }
        (
            "official_account",
            AccountSecret::OfficialAccount {
                app_id, app_secret, ..
            },
        ) => {
            if let Err(err) = mgr
                .official_fetch_access_token(&app_id, &app_secret, true)
                .await
            {
                return json_error(StatusCode::BAD_GATEWAY, err);
            }
            let Ok(db) = w.history.db() else {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            };
            if db
                .execute(
                    "UPDATE wechat_accounts
                     SET enabled = 1, status = 'connected', last_connected_ms = ?2, last_error = NULL, updated_ms = ?2
                     WHERE id = ?1",
                    params![id, ts],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not update WeChat account status.",
                );
            }
            w.history.notify_changed();
            match load_account_summary(&db, &mgr, &id) {
                Ok(Some(summary)) => Json(summary).into_response(),
                Ok(None) => json_error(StatusCode::NOT_FOUND, "WeChat account not found."),
                Err(_) => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not reload WeChat account.",
                ),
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
            if db
                .execute(
                    "UPDATE wechat_accounts
                     SET enabled = 1, status = ?2, display_name = COALESCE(?3, display_name),
                         account_handle = COALESCE(?4, account_handle),
                         last_connected_ms = COALESCE(?5, last_connected_ms),
                         last_error = ?6, updated_ms = ?7
                     WHERE id = ?1",
                    params![
                        id,
                        outcome.status,
                        outcome.display_name,
                        outcome.account_handle,
                        connected_ms,
                        outcome.last_error,
                        ts
                    ],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not update WeChat bridge status.",
                );
            }
            if cfg.bridge_url.is_some() || mgr.bridge_ready() {
                mgr.start_poller(&id, w.vault.clone());
            }
            w.history.notify_changed();
            match load_account_summary(&db, &mgr, &id) {
                Ok(Some(summary)) => Json(summary).into_response(),
                Ok(None) => json_error(StatusCode::NOT_FOUND, "WeChat account not found."),
                Err(_) => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not reload WeChat account.",
                ),
            }
        }
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "WeChat credential type does not match account mode.",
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
        match db
            .query_row(
                "SELECT mode, vault_token_key, bridge_config_json FROM wechat_accounts WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
        {
            Ok(row) => row,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat account.",
                );
            }
        }
    };
    let Some((mode, vault_key, bridge_json)) = existing else {
        return json_error(StatusCode::NOT_FOUND, "WeChat account not found.");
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
                AccountSecret::Wecom { .. } | AccountSecret::OfficialAccount { .. } => None,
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
    if db
        .execute(
            "UPDATE wechat_accounts SET enabled = 0, status = 'disconnected', last_error = NULL, updated_ms = ?2 WHERE id = ?1",
            params![id, ts],
        )
        .is_err()
    {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not disconnect WeChat account.",
        );
    }
    w.history.notify_changed();
    match load_account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "WeChat account not found."),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload WeChat account.",
        ),
    }
}

async fn webhook_verify_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(query): Query<WebhookQuery>,
) -> Response {
    match verify_webhook_challenge(&w.history, w.vault.as_ref(), &id, &query) {
        Ok(echostr) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            echostr,
        )
            .into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn webhook_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(query): Query<WebhookQuery>,
    body: Bytes,
) -> Response {
    match ingest_webhook_payload(&w.history, w.vault.as_ref(), &id, &query, &body) {
        Ok((_stored, _triggered)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "success",
        )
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
    let exists = match db
        .query_row("SELECT 1 FROM wechat_accounts WHERE id = ?1", [&id], |_| {
            Ok(())
        })
        .optional()
    {
        Ok(opt) => opt.is_some(),
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not verify WeChat account.",
            );
        }
    };
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "WeChat account not found.");
    }
    match load_account_grants(&db, &id) {
        Ok(grants) => Json(json!({ "account_id": id, "grants": grants })).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not load WeChat grants.",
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
    let exists = match db
        .query_row("SELECT 1 FROM wechat_accounts WHERE id = ?1", [&id], |_| {
            Ok(())
        })
        .optional()
    {
        Ok(opt) => opt.is_some(),
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not verify WeChat account.",
            );
        }
    };
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "WeChat account not found.");
    }
    let Ok(tx) = db.transaction() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not start WeChat grants transaction.",
        );
    };
    for (bot_name, access, allow_groups, allowlist) in validated {
        if access == "none" {
            if tx
                .execute(
                    "DELETE FROM wechat_bot_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                    params![id, bot_name],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not revoke WeChat grant.",
                );
            }
        } else {
            let allowlist_json = serialize_allowlist_json(&allowlist);
            if tx
                .execute(
                    "DELETE FROM wechat_bot_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                    params![id, bot_name],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not replace WeChat grant.",
                );
            }
            if tx
                .execute(
                    "INSERT INTO wechat_bot_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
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
                    "Could not save WeChat grant.",
                );
            }
        }
    }
    if tx.commit().is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit WeChat grants.",
        );
    }
    w.history.notify_changed();
    match load_account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "WeChat account not found."),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload WeChat account.",
        ),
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
    let exists = match db
        .query_row("SELECT 1 FROM wechat_accounts WHERE id = ?1", [&id], |_| {
            Ok(())
        })
        .optional()
    {
        Ok(opt) => opt.is_some(),
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not verify WeChat account.",
            );
        }
    };
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "WeChat account not found.");
    }
    let Ok(mut stmt) = db.prepare(
        "SELECT chat_id, chat_type, title, is_group, last_message_ms, unread_count
         FROM wechat_chats
         WHERE account_id = ?1
         ORDER BY COALESCE(last_message_ms, 0) DESC
         LIMIT ?2",
    ) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not query WeChat chats.",
        );
    };
    let mapped = match stmt.query_map(params![id, limit as i64], |r| {
        Ok(json!({
            "chat_id": r.get::<_, String>(0)?,
            "chat_type": r.get::<_, String>(1)?,
            "title": r.get::<_, String>(2)?,
            "is_group": r.get::<_, i64>(3)? != 0,
            "last_message_ms": r.get::<_, Option<i64>>(4)?,
            "unread_count": r.get::<_, i64>(5)?,
        }))
    }) {
        Ok(iter) => iter,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not query WeChat chats.",
            );
        }
    };
    let rows: Vec<Value> = match mapped.collect::<Result<Vec<_>, _>>() {
        Ok(rows) => rows,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read WeChat chats.",
            );
        }
    };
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
         FROM wechat_messages
         WHERE account_id = ?1 AND chat_id = ?2
         ORDER BY timestamp_ms DESC
         LIMIT ?3",
    ) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not query WeChat messages.",
        );
    };
    let mapped = match stmt.query_map(params![id, chat_id, limit as i64], |r| {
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
    }) {
        Ok(iter) => iter,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not query WeChat messages.",
            );
        }
    };
    let mut messages: Vec<Value> = match mapped.collect::<Result<Vec<_>, _>>() {
        Ok(rows) => rows,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read WeChat messages.",
            );
        }
    };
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
             FROM wechat_drafts WHERE account_id = ?1 ORDER BY created_ms DESC LIMIT 100",
        ) else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not list WeChat drafts.",
            );
        };
        let mapped = match stmt.query_map([account_id], load_draft_row) {
            Ok(iter) => iter,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not list WeChat drafts.",
                );
            }
        };
        match mapped.collect::<Result<Vec<_>, _>>() {
            Ok(rows) => rows,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat drafts.",
                );
            }
        }
    } else {
        let Ok(mut stmt) = db.prepare(
            "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                    status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
             FROM wechat_drafts ORDER BY created_ms DESC LIMIT 100",
        ) else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not list WeChat drafts.",
            );
        };
        let mapped = match stmt.query_map([], load_draft_row) {
            Ok(iter) => iter,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not list WeChat drafts.",
                );
            }
        };
        match mapped.collect::<Result<Vec<_>, _>>() {
            Ok(rows) => rows,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat drafts.",
                );
            }
        }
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
                "SELECT body FROM wechat_drafts
                 WHERE account_id = ?1 AND chat_id = ?2 AND id != ?3
                   AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
                   AND COALESCE(sent_ms, updated_ms) >= ?4",
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not check WeChat duplicate guard.".to_owned(),
                )
            })?;
        let recent = stmt
            .query_map(params![account_id, chat_id, draft_id, dedup_cutoff], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not query recent WeChat sends.".to_owned(),
                )
            })?;
        for item in recent {
            let prior = item.map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not decode recent WeChat sends.".to_owned(),
                )
            })?;
            if normalize_dedup_body(&prior) == target_norm {
                return Err((
                    StatusCode::CONFLICT,
                    "Duplicate WeChat message blocked: identical text was sent to this chat within the last 10 minutes."
                        .to_owned(),
                ));
            }
        }
    }

    let rate_cutoff = now_ms.saturating_sub(RATE_LIMIT_WINDOW_MS);
    let total_hour: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM wechat_drafts
             WHERE account_id = ?1 AND id != ?2
               AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
               AND COALESCE(sent_ms, updated_ms) >= ?3",
            params![account_id, draft_id, rate_cutoff],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check WeChat hourly rate limit.".to_owned(),
            )
        })?;
    if total_hour >= RATE_LIMIT_TOTAL_PER_HOUR {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "WeChat hourly rate limit exceeded ({RATE_LIMIT_TOTAL_PER_HOUR} messages/hour total)."
            ),
        ));
    }

    let chat_hour: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM wechat_drafts
             WHERE account_id = ?1 AND chat_id = ?2 AND id != ?3
               AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
               AND COALESCE(sent_ms, updated_ms) >= ?4",
            params![account_id, chat_id, draft_id, rate_cutoff],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check WeChat per-chat rate limit.".to_owned(),
            )
        })?;
    if chat_hour >= RATE_LIMIT_PER_CHAT_PER_HOUR {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "WeChat per-chat rate limit exceeded ({RATE_LIMIT_PER_CHAT_PER_HOUR} messages/hour to this chat)."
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
            "SELECT id, bot_name, chat_id FROM wechat_drafts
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
                "UPDATE wechat_drafts
                 SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                 WHERE id = ?1 AND status = 'pending'",
                params![draft_id, reason, now_ms],
            )?;
            let notice = format!(
                "[From SwarmHub] WeChat draft #{draft_id} to {chat_id} was NOT sent: {reason}"
            );
            notify_bot_draft_outcome(db, &bot_name, &notice, now_ms);
            return Ok(());
        }
        match validate_draft_body(raw_edited) {
            Ok(body) => Some(body),
            Err(reason) => {
                db.execute(
                    "UPDATE wechat_drafts
                     SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![draft_id, reason, now_ms],
                )?;
                let notice = format!(
                    "[From SwarmHub] WeChat draft #{draft_id} to {chat_id} was NOT sent: {reason}"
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
            "UPDATE wechat_drafts
             SET status = 'approved', body = ?2, decided_by = 'operator', error = NULL, updated_ms = ?3
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, final_body, now_ms],
        )?;
    } else {
        db.execute(
            "UPDATE wechat_drafts
             SET status = 'approved', decided_by = 'operator', error = NULL, updated_ms = ?2
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, now_ms],
        )?;
    }
    Ok(())
}

pub(crate) fn ready_approved_draft_ids(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT id FROM wechat_drafts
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
                    "WeChat draft #{draft_id}: failed to persist {action} (attempt {}/3): {last_err}",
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
    mgr: &Arc<WeChatManager>,
    draft_id: &str,
    decided_by: &str,
    notify_bot: bool,
    claim_mode: DraftClaimMode,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let _dispatch_guard = DraftDispatchGuard::acquire(draft_id).ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "WeChat draft is already being dispatched.".to_owned(),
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
                    "Could not start WeChat draft claim transaction.".to_owned(),
                )
            })?;
        let draft: Option<OutboundDraft> = tx
            .query_row(
                "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                        status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
                 FROM wechat_drafts WHERE id = ?1",
                [draft_id],
                load_draft_row,
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat draft.".to_owned(),
                )
            })?;
        let Some(draft) = draft else {
            return Err((StatusCode::NOT_FOUND, "WeChat draft not found.".to_owned()));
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
                format!("WeChat draft is already '{}'.", draft.status),
            ));
        }

        let (sender_id, sender_name): (String, String) = tx
            .query_row(
                "SELECT COALESCE(account_handle, corp_id, app_id, id), COALESCE(display_name, label)
                 FROM wechat_accounts WHERE id = ?1",
                [&draft.account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WeChat account.".to_owned(),
                )
            })?
            .ok_or_else(|| (StatusCode::NOT_FOUND, "WeChat account not found.".to_owned()))?;

        let final_body =
            validate_draft_body(&draft.body).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        if let Err((status, reason)) =
            check_send_guards(&tx, &draft.account_id, &draft.chat_id, &draft.id, &final_body, ts)
        {
            if claim_mode == DraftClaimMode::StagedApproved {
                if let Err(err) = tx.execute(
                    "UPDATE wechat_drafts SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![draft.id, reason, ts],
                ) {
                    eprintln!(
                        "WeChat draft #{}: could not persist guard failure: {err}",
                        draft.id
                    );
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not persist WeChat draft failure.".to_owned(),
                    ));
                }
                if notify_bot {
                    let notice = format!(
                        "[From SwarmHub] WeChat draft #{} to {} was NOT sent: {reason}",
                        draft.id, draft.chat_id
                    );
                    notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, ts);
                }
                if let Err(err) = tx.commit() {
                    eprintln!(
                        "WeChat draft #{}: could not commit guard failure: {err}",
                        draft.id
                    );
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not commit WeChat draft failure.".to_owned(),
                    ));
                }
                history.notify_changed();
            }
            return Err((status, reason));
        }

        let is_group = chat_is_group(&tx, &draft.account_id, &draft.chat_id);
        let changed = match claim_mode {
            DraftClaimMode::Pending => tx.execute(
                "UPDATE wechat_drafts
                 SET status = 'approved', decided_by = ?2, error = ?3, updated_ms = ?4
                 WHERE id = ?1 AND status = 'pending'",
                params![draft.id, decided_by, IN_FLIGHT_ERROR, ts],
            ),
            DraftClaimMode::StagedApproved => tx.execute(
                "UPDATE wechat_drafts
                 SET decided_by = COALESCE(decided_by, ?2), error = ?3, updated_ms = ?4
                 WHERE id = ?1 AND status = 'approved' AND error IS NULL",
                params![draft.id, decided_by, IN_FLIGHT_ERROR, ts],
            ),
        }
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not claim WeChat draft.".to_owned(),
            )
        })?;
        if changed != 1 {
            return Err((
                StatusCode::CONFLICT,
                "WeChat draft was already claimed.".to_owned(),
            ));
        }
        if let Some(card_id) = draft.card_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
            let _ = bots::card_life::close_draft_card(&tx, ts, card_id, "answered", None);
        }
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit WeChat draft claim.".to_owned(),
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
                        "UPDATE wechat_drafts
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
                        "WeChat message sent (id {provider_msg_id}) but could not update draft state: {db_err}"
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
                timestamp_ms: done_ts,
                raw_json: None,
            };
            if let Err(err) = upsert_message_row(&db, &draft.account_id, &outbound_msg, true) {
                eprintln!(
                    "WeChat draft #{}: sent message {provider_msg_id} but failed to log outbound message: {err}",
                    draft.id
                );
            }
            if notify_bot {
                let notice = format!(
                    "[From SwarmHub] WeChat draft #{} to {} was approved and sent.",
                    draft.id, draft.recipient_name
                );
                notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ts);
            }
            history.notify_changed();
            db.query_row(
                "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                        status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
                 FROM wechat_drafts WHERE id = ?1",
                [&draft.id],
                load_draft_row,
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not reload sent WeChat draft.".to_owned(),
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
                        "UPDATE wechat_drafts SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                        params![draft.id, reason, done_ts],
                    )
                },
            )
            .await
            {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "WeChat draft failed to send ({reason}) and could not persist failure status: {db_err}"
                    ),
                ));
            }
            if notify_bot {
                if let Ok(db) = history.db() {
                    let notice = format!(
                        "[From SwarmHub] WeChat draft #{} to {} failed to send: {reason}",
                        draft.id, draft.recipient_name
                    );
                    notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ts);
                }
            }
            history.notify_changed();
            Err((StatusCode::BAD_GATEWAY, reason))
        }
        Err(SendError::Unconfirmed(reason)) => {
            // Keep status = 'approved' with error set so the operator must verify WeChat before retrying.
            let full_err = format!("{UNCONFIRMED_ERROR} ({reason})");
            if let Err(db_err) = execute_draft_update_with_retry(
                history,
                &draft.id,
                "unconfirmed status",
                |db| {
                    db.execute(
                        "UPDATE wechat_drafts SET status = 'approved', error = ?2, updated_ms = ?3 WHERE id = ?1",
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
                        "[From SwarmHub] WeChat draft #{} to {}: {full_err}",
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
    mgr: &Arc<WeChatManager>,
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
    mgr: &Arc<WeChatManager>,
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
            "WeChat draft is already being dispatched.".to_owned(),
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
                "Could not start WeChat draft rejection transaction.".to_owned(),
            )
        })?;
    let draft: Option<OutboundDraft> = tx
        .query_row(
            "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                    status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
             FROM wechat_drafts WHERE id = ?1",
            [draft_id],
            load_draft_row,
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read WeChat draft.".to_owned(),
            )
        })?;
    let Some(draft) = draft else {
        return Err((StatusCode::NOT_FOUND, "WeChat draft not found.".to_owned()));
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
            format!("WeChat draft is '{}' and cannot be rejected.", draft.status),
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
            "UPDATE wechat_drafts
             SET status = ?2, decided_by = 'operator', error = COALESCE(?3, error), updated_ms = ?4
             WHERE id = ?1 AND status = ?5",
            params![draft.id, next_status, note, ts, draft.status],
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update WeChat draft.".to_owned(),
            )
        })?;
    if changed != 1 {
        return Err((
            StatusCode::CONFLICT,
            "WeChat draft was already acted on.".to_owned(),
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
        "[From SwarmHub] WeChat draft #{} to {} was {next_status}.",
        draft.id, draft.recipient_name
    );
    notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, ts);
    tx.commit().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit WeChat draft rejection.".to_owned(),
        )
    })?;
    history.notify_changed();
    db.query_row(
        "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
         FROM wechat_drafts WHERE id = ?1",
        [&draft.id],
        load_draft_row,
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload WeChat draft.".to_owned(),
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
    account_handle: Option<String>,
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
            "SELECT a.id, a.label, a.account_handle, a.corp_id, a.app_id, a.display_name, a.enabled,
                    g.access, g.allow_groups, g.chat_allowlist
             FROM wechat_accounts a
             JOIN wechat_bot_grants g ON g.account_id = a.id
             WHERE lower(g.bot_name) = lower(?1) OR lower(g.bot_name) = lower(?2) OR lower(g.bot_name) = lower(?3)
             ORDER BY a.created_ms ASC, a.id ASC",
        )
        .map_err(|_| "Could not query WeChat bot grants.".to_owned())?;

    let rows: Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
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
                r.get(4)?,
                r.get(5)?,
                r.get::<_, i64>(6)? != 0,
                r.get(7)?,
                r.get::<_, i64>(8)? != 0,
                parse_allowlist_json(r.get(9)?),
            ))
        })
        .map_err(|_| "Could not read WeChat bot grants.".to_owned())?
        .collect::<rusqlite::Result<_>>()
        .map_err(|_| "Could not decode WeChat bot grants.".to_owned())?;

    let mut matching: Vec<_> = rows
        .into_iter()
        .filter(|(id, label, handle, corp_id, app_id, display_name, _, _, _, _)| {
            let Some(req) = requested_account.map(str::trim).filter(|s| !s.is_empty()) else {
                return true;
            };
            let req_clean = req.trim_start_matches('@');
            id.eq_ignore_ascii_case(req)
                || label.eq_ignore_ascii_case(req)
                || handle
                    .as_deref()
                    .is_some_and(|h| h.trim_start_matches('@').eq_ignore_ascii_case(req_clean))
                || corp_id
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case(req))
                || app_id
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(req))
                || display_name
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case(req))
        })
        .collect();

    if matching.is_empty() {
        return Err(
            "Permission denied: this bot does not have access to any matching WeChat account."
                .into(),
        );
    }
    if matching.len() > 1 {
        let names: Vec<String> = matching
            .iter()
            .map(|(id, label, _, _, _, _, _, _, _, _)| format!("{id} ({label})"))
            .collect();
        return Err(format!(
            "Multiple WeChat accounts are granted ({}). Specify account_id.",
            names.join(", ")
        ));
    }

    let (
        account_id,
        account_label,
        account_handle,
        _corp_id,
        _app_id,
        account_display_name,
        enabled,
        access,
        allow_groups,
        chat_allowlist,
    ) = matching.remove(0);

    if !enabled {
        return Err(format!(
            "WeChat account '{account_label}' is currently disabled."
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
            "Permission denied: bot '{}' has WeChat access '{access}', which does not allow this action (requires {needed}).",
            bot.name
        ));
    }

    Ok(ResolvedGrant {
        account_id,
        account_label,
        account_handle,
        account_display_name,
        allow_groups,
        chat_allowlist,
    })
}

fn lookup_chat_is_group(db: &Connection, account_id: &str, chat_id: &str) -> Option<bool> {
    if is_canonical_wechat_group_id(chat_id) {
        return Some(true);
    }
    db.query_row(
        "SELECT is_group, chat_type FROM wechat_chats WHERE account_id = ?1 AND chat_id = ?2",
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

/// Returns true if `chat_id` is a known group/chatroom OR an unresolved non-DM target.
/// Security invariant (fail closed): when `allow_groups == false`, only a synced non-group chat
/// (`is_group = 0 AND chat_type = 'user'`) or a canonical 1:1 `wxid_...` user ID is permitted;
/// unknown/unresolved targets fail closed.
pub(crate) fn chat_is_group(db: &Connection, account_id: &str, chat_id: &str) -> bool {
    match lookup_chat_is_group(db, account_id, chat_id) {
        Some(is_group) => is_group,
        None => !is_canonical_wechat_user_id(chat_id),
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

fn search_wechat_messages(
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
         FROM wechat_messages_fts f
         JOIN wechat_messages m ON m.rowid = f.rowid
         LEFT JOIN wechat_chats c ON c.account_id = m.account_id AND c.chat_id = m.chat_id
         WHERE m.account_id = ?1
           AND (?2 = 1 OR (c.is_group = 0 AND c.chat_type = 'user'))
           AND wechat_messages_fts MATCH ?3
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

    // Fallback LIKE search for CJK/Chinese substrings where unicode61 tokenizer splits differently.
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
         FROM wechat_messages m
         LEFT JOIN wechat_chats c ON c.account_id = m.account_id AND c.chat_id = m.chat_id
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
        .map_err(|_| "Could not search WeChat messages.".to_owned())?;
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
        .map_err(|_| "Could not execute WeChat search.".to_owned())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Could not decode WeChat search results.".to_owned())?;
    Ok(rows)
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn format_wechat_draft_card_markdown(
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
        out.push_str(&format!("WeChat draft (replying to {tok}):\n\n"));
    }
    out.push_str(&format!("{fence}draft\nchannel: WeChat\n"));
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
        && let Some(key) = bot
            .noted_launch
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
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
                     VALUES (?1, ?2, ?3, ?4, ?5, 'reply', 'received', ?6, 'wechat_draft', ?7)
                     RETURNING id",
                    params![key, core_id, address, created_ms, agent, card_text, ts],
                    |r| r.get(0),
                )
                .map_err(|_| "Could not post WeChat draft card to bot chat.".to_owned())?;
            (key, reply_id)
        } else {
            let fallback_key = launch_key
                .or(bot.noted_launch.as_deref())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("wc-draft-{draft_id}"));
            let reply_id: i64 = tx
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     VALUES (NULL, 'wechat', ?1, ?2, ?3, 'reply', 'received', ?4, 'wechat_draft', ?2)
                     RETURNING id",
                    params![bot.id, ts, bot.agent_name, card_text],
                    |r| r.get(0),
                )
                .map_err(|_| "Could not post WeChat draft card to bot chat.".to_owned())?;
            (fallback_key, reply_id)
        };

    bots::card_life::record_draft_for_reply(tx, bot, &resolved_key, reply_id, card_text, ts)
        .map_err(|_| "Could not record WeChat draft approval card.".to_owned())?
        .ok_or_else(|| "Could not parse WeChat draft approval card.".to_owned())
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
                    "Helpers cannot access WeChat tools directly. Report back to your parent bot."
                        .into(),
                );
            }
            bots::Who::Nobody => {
                return Err("Only registered SwarmHub bots can use WeChat tools.".into());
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
    mgr: &Arc<WeChatManager>,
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
            let grant =
                resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            let mut sql_params: Vec<rusqlite::types::Value> = vec![
                rusqlite::types::Value::Text(grant.account_id.clone()),
                rusqlite::types::Value::Integer(if grant.allow_groups { 1 } else { 0 }),
            ];
            let allowlist_clause = append_allowlist_sql(&grant, "chat_id", &mut sql_params);
            let limit_idx = sql_params.len() + 1;
            sql_params.push(rusqlite::types::Value::Integer(limit as i64));
            let sql = format!(
                "SELECT chat_id, chat_type, title, is_group, last_message_ms, unread_count
                 FROM wechat_chats
                 WHERE account_id = ?1
                   AND (?2 = 1 OR (is_group = 0 AND chat_type = 'user'))
                   {allowlist_clause}
                 ORDER BY COALESCE(last_message_ms, 0) DESC
                 LIMIT ?{limit_idx}"
            );
            let mut stmt = db
                .prepare(&sql)
                .map_err(|_| "Could not query WeChat chats.".to_owned())?;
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
                .map_err(|_| "Could not list WeChat chats.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode WeChat chats.".to_owned())?;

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
            let grant =
                resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            if let Some(ref cid) = chat_filter {
                if !grant.permits_chat(cid) {
                    return Err(format!(
                        "Permission denied: chat '{cid}' is not in this bot's WeChat chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&db, &grant.account_id, cid) {
                    return Err(
                        "Permission denied: group chat access is disabled for this bot.".into(),
                    );
                }
            }
            let hits = search_wechat_messages(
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
            let grant =
                resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            if !grant.permits_chat(&chat_id) {
                return Err(format!(
                    "Permission denied: chat '{chat_id}' is not in this bot's WeChat chat allowlist."
                ));
            }
            if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_id) {
                return Err(
                    "Permission denied: group chat access is disabled for this bot.".into(),
                );
            }
            let chat_title: String = db
                .query_row(
                    "SELECT title FROM wechat_chats WHERE account_id = ?1 AND chat_id = ?2",
                    params![grant.account_id, chat_id],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or_else(|| chat_id.clone());

            let mut stmt = db
                .prepare(
                    "SELECT id, sender_id, sender_name, from_me, body, media_type, reply_to_message_id, timestamp_ms
                     FROM wechat_messages
                     WHERE account_id = ?1 AND chat_id = ?2
                     ORDER BY timestamp_ms DESC
                     LIMIT ?3",
                )
                .map_err(|_| "Could not read WeChat messages.".to_owned())?;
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
                .map_err(|_| "Could not query WeChat messages.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode WeChat messages.".to_owned())?;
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
                    .map_err(|_| "Could not start WeChat draft transaction.".to_owned())?;
                let grant =
                    resolve_bot_grant(&tx, bot, account_id.as_deref(), RequiredCapability::Draft)?;
                if !grant.permits_chat(&chat_id) {
                    return Err(format!(
                        "Permission denied: chat '{chat_id}' is not in this bot's WeChat chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_id) {
                    return Err(
                        "Permission denied: group chat drafting is disabled for this bot.".into(),
                    );
                }
                let recipient = tx
                    .query_row(
                        "SELECT title FROM wechat_chats WHERE account_id = ?1 AND chat_id = ?2",
                        params![grant.account_id, chat_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "Could not resolve WeChat chat.".to_owned())?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        recipient_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| chat_id.clone());

                let from_label = grant
                    .account_handle
                    .clone()
                    .or_else(|| grant.account_display_name.clone())
                    .unwrap_or_else(|| grant.account_label.clone());
                let card_text = format_wechat_draft_card_markdown(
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
                    "INSERT INTO wechat_drafts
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
                .map_err(|_| "Could not store WeChat draft.".to_owned())?;
                tx.commit()
                    .map_err(|_| "Could not commit WeChat draft.".to_owned())?;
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
                "note": "Draft approval card posted in chat. Click 'Send it' to deliver via WeChat.",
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
                    .map_err(|_| "Could not start WeChat send transaction.".to_owned())?;
                let grant = resolve_bot_grant(
                    &tx,
                    bot,
                    account_id.as_deref(),
                    RequiredCapability::DirectSend,
                )?;
                if !grant.permits_chat(&chat_id) {
                    return Err(format!(
                        "Permission denied: chat '{chat_id}' is not in this bot's WeChat chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_id) {
                    return Err(
                        "Permission denied: group chat sending is disabled for this bot.".into(),
                    );
                }
                let recipient = tx
                    .query_row(
                        "SELECT title FROM wechat_chats WHERE account_id = ?1 AND chat_id = ?2",
                        params![grant.account_id, chat_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "Could not resolve WeChat chat.".to_owned())?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        recipient_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| chat_id.clone());

                tx.execute(
                    "INSERT INTO wechat_drafts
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
                .map_err(|_| "Could not store WeChat send audit record.".to_owned())?;
                tx.commit()
                    .map_err(|_| "Could not commit WeChat send audit record.".to_owned())?;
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
                            "UPDATE wechat_drafts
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
            "name": "wechat_chats",
            "description": "List synced WeChat chats (1:1 users and groups if allowed) for an account this bot has read access to.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional WeChat account ID, label, handle, CorpID, or AppID." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of chats to return (default 20)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "wechat_search",
            "description": "Search synced WeChat messages (FTS5 + CJK substring fallback) across allowed chats.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional WeChat account ID, label, handle, CorpID, or AppID." },
                    "query": { "type": "string", "description": "Search query text." },
                    "chat_id": { "type": "string", "description": "Optional WeChat chat ID to restrict search." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Maximum number of matches (default 15)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "wechat_read",
            "description": "Read recent messages from a specific WeChat chat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional WeChat account ID, label, handle, CorpID, or AppID." },
                    "chat_id": { "type": "string", "description": "WeChat chat ID (WeCom user ID, OpenID, wxid, or ...@chatroom group ID)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of recent messages (default 25)." }
                },
                "required": ["chat_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "wechat_draft",
            "description": "Create an outbound WeChat message draft and post an approval card in chat for the operator to review and send.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional WeChat account ID, label, handle, CorpID, or AppID." },
                    "chat_id": { "type": "string", "description": "Target WeChat chat ID (WeCom user ID, OpenID, wxid, or ...@chatroom group ID)." },
                    "recipient_name": { "type": "string", "description": "Optional display name for the approval card." },
                    "body": { "type": "string", "description": "Message text to send." },
                    "reply_to": { "type": "string", "description": "Optional WeChat message ID being replied to." }
                },
                "required": ["chat_id", "body"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "wechat_send",
            "description": "Send a WeChat message directly (requires 'read_send' or 'send_only' grant on the WeChat account).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional WeChat account ID, label, handle, CorpID, or AppID." },
                    "chat_id": { "type": "string", "description": "Target WeChat chat ID (WeCom user ID, OpenID, wxid, or ...@chatroom group ID)." },
                    "recipient_name": { "type": "string", "description": "Optional display name for audit logs." },
                    "body": { "type": "string", "description": "Message text to send." },
                    "reply_to": { "type": "string", "description": "Optional WeChat message ID being replied to." }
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
        Action::Bot(bots::cli::Ask::Wechat { command }),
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
                        limit = Some(
                            val.parse::<usize>()
                                .map_err(|_| "--limit must be a positive integer.")?,
                        );
                    }
                    other => return Err(format!("Unknown flag '{other}' for wechat chats.")),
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
                        limit = Some(
                            val.parse::<usize>()
                                .map_err(|_| "--limit must be a positive integer.")?,
                        );
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag '{other}' for wechat search."));
                    }
                    val => positional.push(val.to_owned()),
                }
                i += 1;
            }
            if positional.is_empty() {
                return Err("wechat search requires a QUERY.".into());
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
                        limit = Some(
                            val.parse::<usize>()
                                .map_err(|_| "--limit must be a positive integer.")?,
                        );
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag '{other}' for wechat read."));
                    }
                    val => positional.push(val.to_owned()),
                }
                i += 1;
            }
            let Some(chat_id) = positional.into_iter().next() else {
                return Err("wechat read requires a CHAT_ID.".into());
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
                        recipient_name =
                            Some(rest.get(i).ok_or("--recipient requires a value.")?.clone());
                    }
                    "--reply-to" => {
                        i += 1;
                        reply_to = Some(rest.get(i).ok_or("--reply-to requires a value.")?.clone());
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag '{other}' for wechat {sub}."));
                    }
                    val => positional.push(val.to_owned()),
                }
                i += 1;
            }
            if positional.len() < 2 {
                return Err(format!("wechat {sub} requires CHAT_ID and BODY."));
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
        other => Err(format!("Unknown wechat subcommand '{other}'.")),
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
        "SELECT id, mode, label, corp_id, agent_id, app_id, account_handle, display_name, status, enabled, ingest_groups
         FROM wechat_accounts
         ORDER BY created_ms ASC, id ASC",
    )?;
    let accounts: Vec<(
        String,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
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
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get::<_, i64>(9)? != 0,
                row.get::<_, i64>(10)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, chat_allowlist
         FROM wechat_bot_grants
         WHERE account_id = ?1
         ORDER BY lower(bot_name) ASC",
    )?;
    let mut out = Vec::with_capacity(accounts.len());
    for (
        id,
        mode,
        label,
        corp_id,
        agent_id,
        app_id,
        account_handle,
        display_name,
        status,
        enabled,
        ingest_groups,
    ) in accounts
    {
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
            "corp_id": corp_id,
            "agent_id": agent_id,
            "app_id": app_id,
            "account_handle": account_handle,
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
        "SELECT id, mode, label, corp_id, app_id, account_handle, display_name, status, enabled
         FROM wechat_accounts
         ORDER BY created_ms ASC, id ASC",
    )?;
    let accounts: Vec<(
        String,
        String,
        String,
        Option<String>,
        Option<String>,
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
                row.get(6)?,
                row.get(7)?,
                row.get::<_, i64>(8)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if accounts.is_empty() {
        return Ok(Err("No WeChat accounts are connected.".into()));
    }
    let targets = match account.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if accounts.len() == 1 {
                accounts
            } else {
                let labels: Vec<String> = accounts
                    .iter()
                    .map(|(id, _, label, corp_id, app_id, handle, _, _, _)| {
                        let extra = handle
                            .as_deref()
                            .or(corp_id.as_deref())
                            .or(app_id.as_deref());
                        extra
                            .map(|e| format!("{id} ({label}, {e})"))
                            .unwrap_or_else(|| format!("{id} ({label})"))
                    })
                    .collect();
                return Ok(Err(format!(
                    "Multiple WeChat accounts are connected ({}). Specify --account ID_OR_HANDLE_OR_LABEL or --account all.",
                    labels.join(", ")
                )));
            }
        }
        Some(req) if req.eq_ignore_ascii_case("all") => accounts,
        Some(req) => {
            let req_clean = req.trim_start_matches('@');
            let matched: Vec<_> = accounts
                .into_iter()
                .filter(|(id, _, label, corp_id, app_id, handle, display_name, _, _)| {
                    id.eq_ignore_ascii_case(req)
                        || label.eq_ignore_ascii_case(req)
                        || corp_id
                            .as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case(req))
                        || app_id
                            .as_deref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(req))
                        || handle
                            .as_deref()
                            .is_some_and(|h| h.trim_start_matches('@').eq_ignore_ascii_case(req_clean))
                        || display_name
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case(req))
                })
                .collect();
            if matched.is_empty() {
                return Ok(Err(format!("No WeChat account matches '{req}'.")));
            }
            matched
        }
    };

    let mut updated = Vec::with_capacity(targets.len());
    for (id, mode, label, corp_id, app_id, account_handle, display_name, _, _) in targets {
        let existing: Option<(bool, Option<String>)> = db
            .query_row(
                "SELECT allow_groups, chat_allowlist FROM wechat_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![id, canonical_bot],
                |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)),
            )
            .optional()?;
        let effective_groups =
            allow_groups.unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.0));
        let existing_allowlist = existing.and_then(|e| e.1);

        db.execute(
            "DELETE FROM wechat_bot_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
            params![id, canonical_bot],
        )?;
        if level != "none" {
            db.execute(
                "INSERT INTO wechat_bot_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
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
            "corp_id": corp_id,
            "app_id": app_id,
            "account_handle": account_handle,
            "display_name": display_name,
            "bot_name": canonical_bot,
            "access": level,
            "allow_groups": effective_groups,
        }));
    }
    Ok(Ok(updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wechat_runtime::{compute_callback_signature, register_manager_for_test};
    use axum::{
        Router as AxumRouter,
        extract::State as AxumState,
        routing::{get as axum_get, post as axum_post},
    };
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

    async fn spawn_mock_server(app: AxumRouter) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn empty_patch() -> PatchAccountBody {
        PatchAccountBody {
            label: None,
            enabled: None,
            ingest_groups: None,
            corp_id: None,
            agent_id: None,
            corp_secret: None,
            app_id: None,
            app_secret: None,
            callback_token: None,
            encoding_aes_key: None,
            account_handle: None,
            display_name: None,
            webhook_url: None,
            bridge_url: None,
            bridge_token: None,
            session_mode: None,
        }
    }

    #[test]
    fn validate_bridge_url_blocks_ssrf_and_plaintext_bypass() {
        assert_eq!(
            validate_bridge_url("https://wechat-bridge.example.com/").unwrap(),
            "https://wechat-bridge.example.com"
        );
        assert_eq!(
            validate_bridge_url("http://127.0.0.1:8792").unwrap(),
            "http://127.0.0.1:8792"
        );
        assert_eq!(
            validate_bridge_url("http://localhost:8792/api").unwrap(),
            "http://localhost:8792/api"
        );
        assert_eq!(
            validate_bridge_url("http://[::1]:8792").unwrap(),
            "http://[::1]:8792"
        );

        for bad in [
            "http://169.254.169.254/latest/meta-data",
            "http://evil.example.com",
            "http://127.0.0.1.evil.com:8792",
            "http://127.0.0.1@evil.example.com",
            "https://user:pass@bridge.example.com",
            "https://bridge.example.com?token=leak",
            "https://bridge.example.com#frag",
            "ftp://127.0.0.1:21",
            "file:///etc/passwd",
            "http://localhost:8792\r\nX-Injected: 1",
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
        assert!(is_webhook_path("/api/integrations/wechat/accounts/wx_abc123/webhook"));
        assert!(is_webhook_path("/hooks/wechat/wx_abc123"));
        assert!(!is_webhook_path("/api/integrations/wechat/accounts/../secret/webhook"));
        assert!(!is_webhook_path("/api/integrations/wechat/accounts//webhook"));
        assert!(!is_webhook_path("/hooks/wechat/"));
        assert!(!is_webhook_path("/api/integrations/wechat/accounts/wx_1/grants"));
    }

    #[test]
    fn sha1_signature_echostr_challenge_and_xml_json_webhook_trigger_firing() {
        let (_dir, history) = test_history();
        let ts = now();

        // 1) WeCom account with callback_token
        let wecom_id = "wx_wecom_cb";
        let wecom_token = "wecom_cb_token_123456";
        let wecom_vault_key = vault_key_for_account(wecom_id);
        save_account_secret(
            &history,
            None,
            &wecom_vault_key,
            &AccountSecret::Wecom {
                corp_id: "ww1234567890abcdef".into(),
                agent_id: 1000002,
                corp_secret: "wecom_secret_0123456789abcdef".into(),
                callback_token: Some(wecom_token.into()),
                encoding_aes_key: None,
            },
        )
        .unwrap();

        // Verify local key file created with 0o600 permissions
        let key_path = history
            .file()
            .parent()
            .unwrap()
            .join("wechat-secrets/.master.key");
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // 2) Official Account with callback_token
        let oa_id = "wx_oa_cb";
        let oa_token = "oa_cb_token_987654";
        let oa_vault_key = vault_key_for_account(oa_id);
        save_account_secret(
            &history,
            None,
            &oa_vault_key,
            &AccountSecret::OfficialAccount {
                app_id: "wx1234567890abcdef".into(),
                app_secret: "oa_app_secret_0123456789abcdef".into(),
                callback_token: Some(oa_token.into()),
                encoding_aes_key: None,
            },
        )
        .unwrap();

        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'wecom', 'WeCom Ops', 'ww1234567890abcdef', 1000002, ?2, 'connected', 1, 1, ?3, ?3)",
                params![wecom_id, wecom_vault_key, ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, app_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'official_account', 'Official Support', 'wx1234567890abcdef', ?2, 'connected', 1, 1, ?3, ?3)",
                params![oa_id, oa_vault_key, ts],
            )
            .unwrap();
        }

        // GET echostr challenge verification for WeCom (msg_signature over token, timestamp, nonce, echostr)
        let timestamp_str = (now() / 1000).to_string();
        let timestamp = timestamp_str.as_str();
        let nonce = "nonce_abc";
        let echostr = "echo_challenge_xyz";
        let wecom_msg_sig =
            compute_callback_signature(wecom_token, timestamp, nonce, Some(echostr));
        let echoed = verify_webhook_challenge(
            &history,
            None,
            wecom_id,
            &WebhookQuery {
                signature: None,
                msg_signature: Some(wecom_msg_sig),
                timestamp: Some(timestamp.into()),
                nonce: Some(nonce.into()),
                echostr: Some(echostr.into()),
            },
        )
        .unwrap();
        assert_eq!(echoed, echostr);

        // Wrong signature rejected with 401
        let bad_challenge = verify_webhook_challenge(
            &history,
            None,
            wecom_id,
            &WebhookQuery {
                signature: None,
                msg_signature: Some("0".repeat(40)),
                timestamp: Some(timestamp.into()),
                nonce: Some(nonce.into()),
                echostr: Some(echostr.into()),
            },
        )
        .unwrap_err();
        assert_eq!(bad_challenge.0, StatusCode::UNAUTHORIZED);

        // GET echostr challenge verification for Official Account (signature over token, timestamp, nonce)
        let oa_sig = compute_callback_signature(oa_token, timestamp, nonce, None);
        let oa_echoed = verify_webhook_challenge(
            &history,
            None,
            oa_id,
            &WebhookQuery {
                signature: Some(oa_sig.clone()),
                msg_signature: None,
                timestamp: Some(timestamp.into()),
                nonce: Some(nonce.into()),
                echostr: Some("oa_echo_123".into()),
            },
        )
        .unwrap();
        assert_eq!(oa_echoed, "oa_echo_123");

        // Seed bots and webhook triggers accepting source "wechat"
        let reader_bot = seed_bot(&history, "Support");
        let denied_bot = seed_bot(&history, "Blocked");
        {
            let db = history.db().unwrap();
            for aid in [wecom_id, oa_id] {
                db.execute(
                    "INSERT INTO wechat_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                     VALUES (?1, ?2, 'read', 0, ?3)",
                    params![aid, reader_bot.name, ts],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO wechat_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                     VALUES (?1, ?2, 'send_only', 1, ?3)",
                    params![aid, denied_bot.name, ts],
                )
                .unwrap();
            }
        }

        let (support_trig_id, blocked_trig_id) = bots::write(&history, |ctx| {
            let (t1, _) = crate::triggers::create(
                ctx.db,
                &crate::triggers::CreateTrigger {
                    name: "WeChat Support".into(),
                    owner_bot: reader_bot.id.clone(),
                    source_kind: "webhook".into(),
                    config_json: json!({"accept_sources": ["wechat"]}).to_string(),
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
                    name: "WeChat Blocked".into(),
                    owner_bot: denied_bot.id.clone(),
                    source_kind: "webhook".into(),
                    config_json: json!({"accept_sources": ["wechat"]}).to_string(),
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

        // POST XML inbound DM to Official Account
        let xml_body = br#"<xml>
            <ToUserName><![CDATA[gh_swarmhub_oa]]></ToUserName>
            <FromUserName><![CDATA[wxid_customer_01]]></FromUserName>
            <CreateTime>1734400100</CreateTime>
            <MsgType><![CDATA[text]]></MsgType>
            <Content><![CDATA[Order #99 update?]]></Content>
            <MsgId>msg_xml_001</MsgId>
        </xml>"#;

        // Missing or wrong signature rejected with 401
        assert_eq!(
            ingest_webhook_payload(
                &history,
                None,
                oa_id,
                &WebhookQuery {
                    signature: None,
                    msg_signature: None,
                    timestamp: Some(timestamp.into()),
                    nonce: Some(nonce.into()),
                    echostr: None,
                },
                xml_body,
            )
            .unwrap_err()
            .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            ingest_webhook_payload(
                &history,
                None,
                oa_id,
                &WebhookQuery {
                    signature: Some("f".repeat(40)),
                    msg_signature: None,
                    timestamp: Some(timestamp.into()),
                    nonce: Some(nonce.into()),
                    echostr: None,
                },
                xml_body,
            )
            .unwrap_err()
            .0,
            StatusCode::UNAUTHORIZED
        );

        let valid_oa_query = WebhookQuery {
            signature: Some(oa_sig),
            msg_signature: None,
            timestamp: Some(timestamp.into()),
            nonce: Some(nonce.into()),
            echostr: None,
        };
        let (stored_xml, trig_xml) =
            ingest_webhook_payload(&history, None, oa_id, &valid_oa_query, xml_body).unwrap();
        assert_eq!(stored_xml, 1);
        assert_eq!(trig_xml, 1);

        // Redelivering identical XML does NOT duplicate trigger events
        let (stored_dup, trig_dup) =
            ingest_webhook_payload(&history, None, oa_id, &valid_oa_query, xml_body).unwrap();
        assert_eq!(stored_dup, 1);
        assert_eq!(trig_dup, 0);

        // POST JSON batch (1 DM + 1 group) to WeCom: DM triggers Support, group blocked by allow_groups=0, Blocked denied by send_only
        let wecom_sig = compute_callback_signature(wecom_token, timestamp, nonce, None);
        let wecom_query = WebhookQuery {
            signature: Some(wecom_sig),
            msg_signature: None,
            timestamp: Some(timestamp.into()),
            nonce: Some(nonce.into()),
            echostr: None,
        };
        let json_body = serde_json::to_vec(&json!({
            "messages": [
                {
                    "id": "msg_json_dm_1",
                    "FromUserName": "wxid_staff_01",
                    "SenderName": "Mei",
                    "MsgType": "text",
                    "Content": "Deploying release v2",
                    "CreateTime": 1734400200i64
                },
                {
                    "id": "msg_json_grp_1",
                    "FromUserName": "wxid_staff_01",
                    "ChatId": "12345678@chatroom",
                    "GroupName": "Ops Group",
                    "MsgType": "text",
                    "Content": "Group ping",
                    "CreateTime": 1734400201i64
                }
            ]
        }))
        .unwrap();
        let (stored_json, trig_json) =
            ingest_webhook_payload(&history, None, wecom_id, &wecom_query, &json_body).unwrap();
        assert_eq!(stored_json, 2);
        assert_eq!(trig_json, 1);

        // Verify trigger_events dedupe keys and source="wechat"
        {
            let db = history.db().unwrap();
            let xml_evt: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM trigger_events WHERE trigger_id = ?1 AND dedupe_key = ?2",
                    params![support_trig_id, format!("wechat:{oa_id}:msg_xml_001")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(xml_evt, 1);

            let json_evt: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM trigger_events WHERE trigger_id = ?1 AND dedupe_key = ?2",
                    params![support_trig_id, format!("wechat:{wecom_id}:msg_json_dm_1")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(json_evt, 1);

            let grp_evt: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM trigger_events WHERE trigger_id = ?1 AND dedupe_key = ?2",
                    params![support_trig_id, format!("wechat:{wecom_id}:msg_json_grp_1")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(grp_evt, 0);

            let blocked_evts: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM trigger_events WHERE trigger_id = ?1",
                    [blocked_trig_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(blocked_evts, 0);
        }
    }

    #[tokio::test]
    async fn wecom_and_official_connect_send_and_unconfirmed_handling() {
        let (_dir, history) = test_history();
        let send_calls = Arc::new(AtomicUsize::new(0));
        let fail_mode = Arc::new(Mutex::new(StatusCode::OK));
        let send_counter = Arc::clone(&send_calls);
        let fail_state = Arc::clone(&fail_mode);

        let app = AxumRouter::new()
            .route(
                "/cgi-bin/gettoken",
                axum_get(|| async {
                    Json(json!({
                        "errcode": 0,
                        "errmsg": "ok",
                        "access_token": "wecom_tok_live",
                        "expires_in": 7200
                    }))
                }),
            )
            .route(
                "/cgi-bin/token",
                axum_get(|| async {
                    Json(json!({
                        "access_token": "oa_tok_live",
                        "expires_in": 7200
                    }))
                }),
            )
            .route(
                "/cgi-bin/message/send",
                axum_post(
                    move |AxumState((cnt, status_lock)): AxumState<(
                        Arc<AtomicUsize>,
                        Arc<Mutex<StatusCode>>,
                    )>| async move {
                        let n = cnt.fetch_add(1, Ordering::SeqCst) + 1;
                        let code = *status_lock.lock().unwrap();
                        if code != StatusCode::OK {
                            return (
                                code,
                                Json(json!({ "errcode": -1, "errmsg": "upstream failure" })),
                            )
                                .into_response();
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "errcode": 0,
                                "errmsg": "ok",
                                "msgid": format!("wecom_msg_{n}")
                            })),
                        )
                            .into_response()
                    },
                )
                .with_state((send_counter, fail_state)),
            )
            .route(
                "/cgi-bin/message/custom/send",
                axum_post(|| async {
                    Json(json!({
                        "errcode": 0,
                        "errmsg": "ok"
                    }))
                }),
            );

        let base = spawn_mock_server(app).await;
        let mgr = WeChatManager::new(history.clone(), &base, &base);
        register_manager_for_test(&history, Arc::clone(&mgr));

        let wecom = connect_wecom_account(
            &history,
            None,
            &mgr,
            "ww1234567890abcdef",
            1000002,
            "wecom_corp_secret_1234567890",
            Some("wecom_cb_tok"),
            None,
            Some("WeCom Ops"),
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(wecom.mode, "wecom");
        assert_eq!(wecom.status, "connected");
        assert_eq!(wecom.corp_id.as_deref(), Some("ww1234567890abcdef"));
        assert_eq!(wecom.agent_id, Some(1000002));

        let oa = connect_official_account(
            &history,
            None,
            &mgr,
            "wx1234567890abcdef",
            "oa_secret_1234567890abcdef",
            Some("oa_cb_tok"),
            None,
            Some("Support OA"),
            Some("gh_support"),
            Some("SwarmHub Support"),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(oa.mode, "official_account");
        assert_eq!(oa.status, "connected");
        assert_eq!(oa.app_id.as_deref(), Some("wx1234567890abcdef"));

        let bot = seed_bot(&history, "Dispatcher");
        {
            let db = history.db().unwrap();
            set_bot_grant(&db, &bot.name, "read_send", Some(&wecom.id), Some(false), now())
                .unwrap()
                .unwrap();
        }

        let dm = "wxid_recipient_01";
        let res_str = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &bot,
            None,
            Command::Send {
                account_id: Some(wecom.id.clone()),
                chat_id: dm.into(),
                recipient_name: Some("Lin".into()),
                body: "Release is live!".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap();
        let res: Value = serde_json::from_str(&res_str).unwrap();
        assert_eq!(res["status"], "sent");
        assert_eq!(res["provider_msg_id"], "wecom_msg_1");
        assert_eq!(send_calls.load(Ordering::SeqCst), 1);

        // 500 / 408 / 429 must yield SendError::Unconfirmed
        for ambiguous in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            *fail_mode.lock().unwrap() = ambiguous;
            let err = mgr
                .send_message_for_account(&wecom.id, None, dm, "retry probe", None)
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
            .send_message_for_account(&wecom.id, None, dm, "bad payload", None)
            .await
            .unwrap_err();
        assert!(matches!(err, SendError::NotSent(_)), "got {err:?}");
        mgr.clear_token_cache();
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
                        "qr": "https://login.weixin.qq.com/l/PAIRING_QR_1",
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
                            0 => (StatusCode::OK, Json(json!({ "status": "pairing" }))).into_response(),
                            1 => (StatusCode::SERVICE_UNAVAILABLE, "bridge busy").into_response(),
                            _ => (
                                StatusCode::OK,
                                Json(json!({
                                    "status": "connected",
                                    "display_name": "Konrad WeChat",
                                    "account_handle": "wxid_paired_12345"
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
                                "id": "wx_pair_sync_1",
                                "chat_id": "wxid_friend_01",
                                "chat_type": "user",
                                "chat_title": "Wei",
                                "is_group": false,
                                "sender_id": "wxid_friend_01",
                                "sender_name": "Wei",
                                "from_me": false,
                                "body": "Welcome back!"
                            }]
                        }))
                    }
                }),
            );

        let bridge_base = spawn_mock_server(app).await;
        let mgr = WeChatManager::new(history.clone(), "http://127.0.0.1:1", "http://127.0.0.1:1");

        let acct = connect_browser_bridge_account(
            &history,
            None,
            &mgr,
            Some("Pairing WeChat"),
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
            Some("https://login.weixin.qq.com/l/PAIRING_QR_1")
        );

        // Reset hit counters and seed deterministic pairing state
        status_hits.store(0, Ordering::SeqCst);
        sync_hits.store(0, Ordering::SeqCst);
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE wechat_accounts SET status = 'pairing', last_error = NULL WHERE id = ?1",
                [&acct.id],
            )
            .unwrap();
        }
        mgr.set_live_state(
            &acct.id,
            crate::wechat_runtime::LiveState {
                status: "pairing".into(),
                last_error: None,
                qr: Some("https://login.weixin.qq.com/l/PAIRING_QR_1".into()),
                qr_expires_ms: Some(9_999_999_999),
            },
        );

        // Tick 1: still pairing without qr -> QR preserved, /sync NOT called
        assert_eq!(mgr.poll_bridge_once(&acct.id, None).await.unwrap(), true);
        assert_eq!(sync_hits.load(Ordering::SeqCst), 0);
        let live1 = mgr.live_state(&acct.id).unwrap();
        assert_eq!(live1.status, "pairing");
        assert_eq!(
            live1.qr.as_deref(),
            Some("https://login.weixin.qq.com/l/PAIRING_QR_1")
        );

        // Tick 2: transient status error while pairing -> QR still preserved, /sync NOT called
        assert!(mgr.poll_bridge_once(&acct.id, None).await.is_err());
        assert_eq!(sync_hits.load(Ordering::SeqCst), 0);
        let live2 = mgr.live_state(&acct.id).unwrap();
        assert_eq!(live2.status, "pairing");
        assert_eq!(
            live2.qr.as_deref(),
            Some("https://login.weixin.qq.com/l/PAIRING_QR_1")
        );
        assert!(live2.last_error.is_some());

        // Tick 3: transitions to connected -> metadata persisted, QR cleared, /sync NOT called yet
        assert_eq!(mgr.poll_bridge_once(&acct.id, None).await.unwrap(), true);
        assert_eq!(sync_hits.load(Ordering::SeqCst), 0);
        let live3 = mgr.live_state(&acct.id).unwrap();
        assert_eq!(live3.status, "connected");
        assert!(live3.qr.is_none());
        {
            let db = history.db().unwrap();
            let (st, dn, handle): (String, Option<String>, Option<String>) = db
                .query_row(
                    "SELECT status, display_name, account_handle FROM wechat_accounts WHERE id = ?1",
                    [&acct.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(st, "connected");
            assert_eq!(dn.as_deref(), Some("Konrad WeChat"));
            assert_eq!(handle.as_deref(), Some("wxid_paired_12345"));
        }

        // Tick 4: now connected -> calls sync_bridge_once
        assert_eq!(mgr.poll_bridge_once(&acct.id, None).await.unwrap(), true);
        assert_eq!(sync_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn allow_groups_fails_closed_escape_like_and_sql_chat_allowlist() {
        let (_dir, history) = test_history();
        let mgr = WeChatManager::new(history.clone(), "http://127.0.0.1:1", "http://127.0.0.1:1");
        let ts = now();
        let acct_id = "wx_guard_test";
        let allowed_dm = "wxid_vip_client_01";
        let other_dm = "wxid_other_user_02";
        let group_chat = "99887766@chatroom";

        let bot = seed_bot(&history, "Analyst");
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'wecom', 'WeCom', 'connected', 1, 1, ?2, ?2)",
                params![acct_id, ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO wechat_bot_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                 VALUES (?1, ?2, 'read_draft', 0, ?3, ?4)",
                params![
                    acct_id,
                    bot.name,
                    serde_json::to_string(&vec![allowed_dm]).unwrap(),
                    ts,
                ],
            )
            .unwrap();

            // Seed 10 newer unallowlisted chats + 1 older allowlisted chat to prove SQL pushdown
            for i in 0..10 {
                let cid = format!("wxid_other_{i:04}");
                db.execute(
                    "INSERT INTO wechat_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
                     VALUES (?1, ?2, 'user', 'Other', 0, ?3)",
                    params![acct_id, cid, ts + 1000 + i],
                )
                .unwrap();
            }
            db.execute(
                "INSERT INTO wechat_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
                 VALUES (?1, ?2, 'user', 'VIP Client', 0, ?3)",
                params![acct_id, allowed_dm, ts],
            )
            .unwrap();
            // Multi-person room with is_group = 0 but chat_type != 'user' -> fail closed
            db.execute(
                "INSERT INTO wechat_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
                 VALUES (?1, 'room_non_user', 'room', 'Side Room', 0, ?2)",
                params![acct_id, ts],
            )
            .unwrap();

            // Verify fail-closed chat_is_group on canonical user, group, room, and unresolved target
            assert!(!chat_is_group(&db, acct_id, allowed_dm));
            assert!(!chat_is_group(&db, acct_id, other_dm));
            assert!(chat_is_group(&db, acct_id, group_chat));
            assert!(chat_is_group(&db, acct_id, "room_non_user"));
            assert!(chat_is_group(&db, acct_id, "unresolved_target"));

            // Seed messages for FTS5 + LIKE wildcard escaping + fail-closed search checks
            for (id, chat_id, body) in [
                ("m1", allowed_dm, "secretword 100% discount foo_bar 上海"),
                ("m2", allowed_dm, "1000 discount fooxbar"),
                ("m3", "room_non_user", "secretword 100% 上海 room"),
                ("m4", "orphan_chat", "secretword 100% 上海 orphan"),
            ] {
                db.execute(
                    "INSERT INTO wechat_messages (id, account_id, chat_id, sender_id, sender_name, from_me, body, timestamp_ms)
                     VALUES (?1, ?2, ?3, 'S1', 'Sender', 0, ?4, ?5)",
                    params![id, acct_id, chat_id, body, ts],
                )
                .unwrap();
            }

            let dm_only_grant = ResolvedGrant {
                account_id: acct_id.into(),
                account_label: "WeCom".into(),
                account_handle: None,
                account_display_name: None,
                allow_groups: false,
                chat_allowlist: Vec::new(),
            };

            let fts_hits =
                search_wechat_messages(&db, &dm_only_grant, None, "secretword", "secretword", 10)
                    .unwrap();
            let ids: Vec<&str> = fts_hits.iter().filter_map(|v| v["id"].as_str()).collect();
            assert_eq!(ids, vec!["m1"]);

            let cjk_hits = search_wechat_messages(
                &db,
                &dm_only_grant,
                None,
                "上海",
                "\"__no_fts_match__\"",
                10,
            )
            .unwrap();
            let ids: Vec<&str> = cjk_hits.iter().filter_map(|v| v["id"].as_str()).collect();
            assert_eq!(ids, vec!["m1"]);

            assert_eq!(escape_like_pattern("100%_\\x"), "100\\%\\_\\\\x");
            let pct_hits = search_wechat_messages(
                &db,
                &dm_only_grant,
                None,
                "100%",
                "\"__no_fts_match__\"",
                10,
            )
            .unwrap();
            let ids: Vec<&str> = pct_hits.iter().filter_map(|v| v["id"].as_str()).collect();
            assert_eq!(ids, vec!["m1"]);

            let underscore_hits = search_wechat_messages(
                &db,
                &dm_only_grant,
                None,
                "foo_bar",
                "\"__no_fts_match__\"",
                10,
            )
            .unwrap();
            let ids: Vec<&str> = underscore_hits
                .iter()
                .filter_map(|v| v["id"].as_str())
                .collect();
            assert_eq!(ids, vec!["m1"]);

            let all_grant = ResolvedGrant {
                allow_groups: true,
                ..dm_only_grant
            };
            let all_hits =
                search_wechat_messages(&db, &all_grant, None, "secretword", "secretword", 10)
                    .unwrap();
            assert_eq!(all_hits.len(), 3);
        }

        // LIMIT 1 must still return the older allowlisted chat (proves SQL pushdown)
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
                "UPDATE wechat_bot_grants SET chat_allowlist = NULL WHERE account_id = ?1",
                [acct_id],
            )
            .unwrap();
        }
        for blocked_target in [group_chat, "room_non_user", "unresolved_group_id"] {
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
    }

    #[tokio::test]
    async fn execute_claimed_draft_sets_in_flight_sentinel_and_cards_close_on_approve_reject() {
        let (_dir, history) = test_history();
        let bot = seed_bot(&history, "Jarvis");
        let hist_for_mock = history.clone();
        let saw_sentinel = Arc::new(AtomicUsize::new(0));
        let saw_sentinel_c = Arc::clone(&saw_sentinel);

        let app = AxumRouter::new()
            .route(
                "/cgi-bin/gettoken",
                axum_get(|| async {
                    Json(json!({
                        "errcode": 0,
                        "errmsg": "ok",
                        "access_token": "tok_inflight",
                        "expires_in": 7200
                    }))
                }),
            )
            .route(
                "/cgi-bin/message/send",
                axum_post(move || {
                    let h = hist_for_mock.clone();
                    let flag = Arc::clone(&saw_sentinel_c);
                    async move {
                        let db = h.db().unwrap();
                        let (st, err): (String, Option<String>) = db
                            .query_row(
                                "SELECT status, error FROM wechat_drafts WHERE id = 'draft_inflight'",
                                [],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .unwrap();
                        let ready = ready_approved_draft_ids(&db).unwrap();
                        if st == "approved"
                            && err.as_deref() == Some(IN_FLIGHT_ERROR)
                            && !ready.contains(&"draft_inflight".to_owned())
                        {
                            flag.fetch_add(1, Ordering::SeqCst);
                        }
                        Json(json!({
                            "errcode": 0,
                            "errmsg": "ok",
                            "msgid": "wecom_sent_1"
                        }))
                    }
                }),
            );
        let api_base = spawn_mock_server(app).await;
        let mgr = WeChatManager::new(history.clone(), &api_base, &api_base);

        let ts = now();
        let vault_key = vault_key_for_account("wx_inflight");
        save_account_secret(
            &history,
            None,
            &vault_key,
            &AccountSecret::Wecom {
                corp_id: "ww1234567890abcdef".into(),
                agent_id: 1000002,
                corp_secret: "wecom_secret_0123456789abcdef".into(),
                callback_token: None,
                encoding_aes_key: None,
            },
        )
        .unwrap();

        let (card1_id, card2_id) = {
            let mut db = history.db().unwrap();
            let tx = db.transaction().unwrap();
            tx.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, vault_token_key, status, enabled, created_ms, updated_ms)
                 VALUES ('wx_inflight', 'wecom', 'WeCom', 'ww1234567890abcdef', 1000002, ?1, 'connected', 1, ?2, ?2)",
                params![vault_key, ts],
            )
            .unwrap();
            let card1_text = format_wechat_draft_card_markdown(
                "wxid_alice_01",
                "Alice",
                "WeCom",
                "Hi Alice",
                None,
            );
            let c1 = create_approval_card_in_tx(
                &tx,
                &bot,
                None,
                "draft_inflight",
                &card1_text,
                ts,
            )
            .unwrap();
            let card2_text = format_wechat_draft_card_markdown(
                "wxid_bob_02",
                "Bob",
                "WeCom",
                "Hi Bob",
                None,
            );
            let c2 = create_approval_card_in_tx(
                &tx,
                &bot,
                None,
                "draft_reject_card",
                &card2_text,
                ts,
            )
            .unwrap();
            tx.execute(
                "INSERT INTO wechat_drafts (id, account_id, bot_name, chat_id, recipient_name, body, status, card_id, created_ms, updated_ms)
                 VALUES ('draft_inflight', 'wx_inflight', 'Jarvis', 'wxid_alice_01', 'Alice', 'Hi Alice', 'pending', ?1, ?2, ?2)",
                params![c1.to_string(), ts],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO wechat_drafts (id, account_id, bot_name, chat_id, recipient_name, body, status, card_id, created_ms, updated_ms)
                 VALUES ('draft_reject_card', 'wx_inflight', 'Jarvis', 'wxid_bob_02', 'Bob', 'Hi Bob', 'pending', ?1, ?2, ?2)",
                params![c2.to_string(), ts],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO wechat_drafts (id, account_id, bot_name, chat_id, recipient_name, body, status, error, created_ms, updated_ms)
                 VALUES ('draft_approved_no_err', 'wx_inflight', 'Jarvis', 'wxid_eve_03', 'Eve', 'In flight', 'approved', NULL, ?1, ?1)",
                [ts],
            )
            .unwrap();
            tx.commit().unwrap();
            (c1, c2)
        };

        // Approving draft sets IN_FLIGHT_ERROR before network call, sends, clears error, and closes card as 'answered'
        let sent = approve_draft(&history, None, &mgr, "draft_inflight")
            .await
            .unwrap();
        assert_eq!(saw_sentinel.load(Ordering::SeqCst), 1);
        assert_eq!(sent.status, "sent");
        assert!(sent.error.is_none());
        assert_eq!(sent.provider_msg_id.as_deref(), Some("wecom_sent_1"));
        {
            let db = history.db().unwrap();
            let state: String = db
                .query_row("SELECT state FROM bot_cards WHERE id = ?1", [card1_id], |r| r.get(0))
                .unwrap();
            assert_eq!(state, "answered");
        }

        // Rejecting draft closes its linked chat card as 'withdrawn'
        let rejected =
            reject_draft(&history, "draft_reject_card", Some("Not needed"), false).unwrap();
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
    async fn patch_account_http_validates_secrets_vault_key_and_bridge() {
        let (_dir, history) = test_history();
        let app = AxumRouter::new()
            .route(
                "/cgi-bin/gettoken",
                axum_get(|| async {
                    Json(json!({
                        "errcode": 0,
                        "errmsg": "ok",
                        "access_token": "tok_rotated",
                        "expires_in": 7200
                    }))
                }),
            )
            .route(
                "/sessions/{id}/status",
                axum_get(|| async {
                    Json(json!({
                        "status": "pairing",
                        "qr": "https://login.weixin.qq.com/l/PATCH_QR",
                        "qr_expires_ms": 9_999_999_999_i64
                    }))
                }),
            );
        let mock_base = spawn_mock_server(app).await;
        let mgr = WeChatManager::new(history.clone(), &mock_base, &mock_base);
        register_manager_for_test(&history, Arc::clone(&mgr));
        let ws = test_workspace(&history);
        let ts = now();

        // 1) Corrupt stored secret file -> patching bridge_token returns 500 and preserves file
        let corrupt_key = vault_key_for_account("wx_corrupt");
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
            .join("wechat-secrets")
            .join(format!("{corrupt_key}.enc"));
        std::fs::write(&secret_file, b"corrupt-ciphertext").unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, vault_token_key, status, enabled, created_ms, updated_ms)
                 VALUES ('wx_corrupt', 'browser_bridge', 'Corrupt', ?1, 'disconnected', 0, ?2, ?2)",
                params![corrupt_key, ts],
            )
            .unwrap();
        }
        let mut p1 = empty_patch();
        p1.bridge_token = Some("new_tok".into());
        let resp = patch_account_http(State(ws.clone()), Path("wx_corrupt".into()), Json(p1)).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(std::fs::read(&secret_file).unwrap(), b"corrupt-ciphertext");

        // 2) NULL vault_token_key is persisted when saving bridge_token; enabling without bridge_url returns 400
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, vault_token_key, bridge_config_json, status, enabled, created_ms, updated_ms)
                 VALUES ('wx_nullkey', 'browser_bridge', 'NullKey', NULL, '{\"bridge_url\":null,\"session_mode\":\"browser_box\",\"has_session\":false}', 'disconnected', 0, ?1, ?1)",
                [ts],
            )
            .unwrap();
        }
        let mut p2 = empty_patch();
        p2.bridge_token = Some("fresh_tok".into());
        let resp = patch_account_http(State(ws.clone()), Path("wx_nullkey".into()), Json(p2)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let db = history.db().unwrap();
            let stored_key: Option<String> = db
                .query_row(
                    "SELECT vault_token_key FROM wechat_accounts WHERE id = 'wx_nullkey'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                stored_key.as_deref(),
                Some(vault_key_for_account("wx_nullkey").as_str())
            );
        }

        if std::env::var("SWARMHUB_WECHAT_BRIDGE_URL").is_err() {
            mgr.set_builtin_bridge_enabled(false);
            let mut p_enable_no_url = empty_patch();
            p_enable_no_url.enabled = Some(true);
            let resp = patch_account_http(
                State(ws.clone()),
                Path("wx_nullkey".into()),
                Json(p_enable_no_url),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            mgr.set_builtin_bridge_enabled(true);
        }

        // SSRF bridge_url rejected with 400
        let mut p_bad_url = empty_patch();
        p_bad_url.bridge_url = Some("http://169.254.169.254/latest".into());
        let resp =
            patch_account_http(State(ws.clone()), Path("wx_nullkey".into()), Json(p_bad_url)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Enabling browser_bridge with valid bridge_url probes live status ('pairing', not blindly 'connected')
        let mut p_enable = empty_patch();
        p_enable.enabled = Some(true);
        p_enable.bridge_url = Some(mock_base.clone());
        let resp =
            patch_account_http(State(ws.clone()), Path("wx_nullkey".into()), Json(p_enable)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        mgr.stop_poller("wx_nullkey");
        {
            let db = history.db().unwrap();
            let (en, st): (i64, String) = db
                .query_row(
                    "SELECT enabled, status FROM wechat_accounts WHERE id = 'wx_nullkey'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(en, 1);
            assert_eq!(st, "pairing");
        }

        // 3) Disabled WeCom account stays 'disconnected' when rotating corp_secret
        let wecom_key = vault_key_for_account("wx_disabled_wecom");
        save_account_secret(
            &history,
            None,
            &wecom_key,
            &AccountSecret::Wecom {
                corp_id: "ww1234567890abcdef".into(),
                agent_id: 1000002,
                corp_secret: "old_corp_secret_1234567890".into(),
                callback_token: None,
                encoding_aes_key: None,
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, vault_token_key, status, enabled, created_ms, updated_ms)
                 VALUES ('wx_disabled_wecom', 'wecom', 'DisabledWeCom', 'ww1234567890abcdef', 1000002, ?1, 'disconnected', 0, ?2, ?2)",
                params![wecom_key, ts],
            )
            .unwrap();
        }
        let mut p_rot = empty_patch();
        p_rot.corp_secret = Some("rotated_corp_secret_1234567890".into());
        let resp = patch_account_http(
            State(ws.clone()),
            Path("wx_disabled_wecom".into()),
            Json(p_rot),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let db = history.db().unwrap();
            let (en, st): (i64, String) = db
                .query_row(
                    "SELECT enabled, status FROM wechat_accounts WHERE id = 'wx_disabled_wecom'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(en, 0);
            assert_eq!(st, "disconnected");
        }
    }

    #[tokio::test]
    async fn put_grants_http_propagates_revocation_delete_error() {
        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let ts = now();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, status, enabled, created_ms, updated_ms)
                 VALUES ('wx_grants_err', 'wecom', 'Grants', 'connected', 1, ?1, ?1)",
                [ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO wechat_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                 VALUES ('wx_grants_err', 'Jarvis', 'read', 0, ?1)",
                [ts],
            )
            .unwrap();
            db.execute(
                "CREATE TRIGGER fail_wechat_grant_delete BEFORE DELETE ON wechat_bot_grants
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated delete failure');
                 END",
                [],
            )
            .unwrap();
        }

        let resp = put_grants_http(
            State(ws.clone()),
            Path("wx_grants_err".into()),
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

        let resp2 = put_grants_http(
            State(ws.clone()),
            Path("wx_grants_err".into()),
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

        let count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM wechat_bot_grants WHERE account_id = 'wx_grants_err'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn parse_cli_covers_all_wechat_subcommands() {
        let parse = |line: &str| {
            let parts: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            parse_cli(&parts)
        };
        assert!(matches!(
            parse("chats --account wx1 --limit 10").unwrap(),
            Command::Chats { account_id: Some(ref a), limit: Some(10) } if a == "wx1"
        ));
        assert!(matches!(
            parse("search invoice --chat wxid_123 --limit 5").unwrap(),
            Command::Search { ref query, chat_id: Some(ref c), limit: Some(5), .. }
            if query == "invoice" && c == "wxid_123"
        ));
        assert!(matches!(
            parse("read wxid_123 --limit 20").unwrap(),
            Command::Read { ref chat_id, limit: Some(20), .. } if chat_id == "wxid_123"
        ));
        assert!(matches!(
            parse("draft wxid_123 Hello world --recipient Lin --reply-to msg1").unwrap(),
            Command::Draft { ref chat_id, ref body, recipient_name: Some(ref r), reply_to: Some(ref rt), .. }
            if chat_id == "wxid_123" && body == "Hello world" && r == "Lin" && rt == "msg1"
        ));
        assert!(matches!(
            parse("send wxid_123 Shipped --account wx1").unwrap(),
            Command::Send { account_id: Some(ref a), ref chat_id, ref body, .. }
            if a == "wx1" && chat_id == "wxid_123" && body == "Shipped"
        ));
        assert!(parse("approve d1").is_err());
    }

    #[tokio::test]
    async fn review25_credential_leakage_redacts_percent_encoded_and_strips_url() {
        let raw_secret = "sec+ret/with=special&chars%20!";
        let encoded_secret = "sec%2Bret%2Fwith%3Dspecial%26chars%2520%21";
        let sample = format!(
            "error sending request for url (https://qyapi.weixin.qq.com/cgi-bin/gettoken?corpsecret={encoded_secret}&raw={raw_secret}&lower={})",
            encoded_secret.to_ascii_lowercase()
        );
        let cleaned = crate::wechat_runtime::sanitize_api_error(&sample, &[raw_secret]);
        assert!(!cleaned.contains(raw_secret));
        assert!(!cleaned.contains(encoded_secret));
        assert!(!cleaned.contains(&encoded_secret.to_ascii_lowercase()));

        let (_dir, history) = test_history();
        // Port 1 on localhost fails immediately with connection refused; reqwest error must strip URL and redact secret.
        let mgr = WeChatManager::new(history.clone(), "http://127.0.0.1:1", "http://127.0.0.1:1");
        let err = mgr
            .wecom_fetch_access_token("ww_corp_test", raw_secret, true)
            .await
            .unwrap_err();
        assert!(!err.contains(raw_secret), "raw secret leaked: {err}");
        assert!(
            !err.contains(encoded_secret),
            "percent-encoded secret leaked: {err}"
        );
        assert!(
            !err.contains("/cgi-bin/gettoken"),
            "request URL leaked in error: {err}"
        );
    }

    #[tokio::test]
    async fn review25_group_access_control_blocks_is_group_false_spoofing() {
        // 1) JSON webhook parser must NOT allow `"is_group": false` to bypass `@chatroom` or non-`user` chat_type
        let spoofed_json = serde_json::to_vec(&json!({
            "messages": [
                {
                    "id": "m_spoof_room",
                    "FromUserName": "wxid_attacker",
                    "chat_id": "99999@chatroom",
                    "is_group": false,
                    "chat_type": "user",
                    "MsgType": "text",
                    "Content": "spoofed chatroom"
                },
                {
                    "id": "m_spoof_type",
                    "FromUserName": "wxid_attacker",
                    "chat_id": "opaque_room_42",
                    "is_group": false,
                    "chat_type": "Group",
                    "MsgType": "text",
                    "Content": "spoofed group type"
                },
                {
                    "id": "m_legit_dm",
                    "FromUserName": "wxid_alice",
                    "chat_id": "wxid_alice",
                    "is_group": false,
                    "chat_type": "user",
                    "MsgType": "text",
                    "Content": "legit dm"
                }
            ]
        }))
        .unwrap();
        let parsed = crate::wechat_runtime::parse_webhook_messages(&spoofed_json).unwrap();
        assert_eq!(parsed.messages.len(), 3);
        assert!(parsed.messages[0].is_group);
        assert_eq!(parsed.messages[0].chat_type, "group");
        assert!(parsed.messages[1].is_group);
        assert_eq!(parsed.messages[1].chat_type, "group");
        assert!(!parsed.messages[2].is_group);
        assert_eq!(parsed.messages[2].chat_type, "user");

        // 2) sync_bridge_once fails closed on uppercase/unknown chat_type and @chatroom even with is_group=false
        let (_dir, history) = test_history();
        let app = AxumRouter::new().route(
            "/sessions/{id}/sync",
            axum_post(|| async {
                Json(json!({
                    "messages": [
                        {
                            "id": "b_grp_upper",
                            "chat_id": "room_upper",
                            "chat_type": "Group",
                            "is_group": false,
                            "sender_id": "wxid_u1",
                            "body": "blocked uppercase group"
                        },
                        {
                            "id": "b_grp_channel",
                            "chat_id": "chan_01",
                            "chat_type": "channel",
                            "is_group": false,
                            "sender_id": "wxid_u2",
                            "body": "blocked non-user type"
                        },
                        {
                            "id": "b_grp_suffix",
                            "chat_id": "55555@chatroom",
                            "chat_type": "user",
                            "is_group": false,
                            "sender_id": "wxid_u3",
                            "body": "blocked chatroom"
                        },
                        {
                            "id": "b_dm_ok",
                            "chat_id": "wxid_bob",
                            "chat_type": "User",
                            "is_group": false,
                            "sender_id": "wxid_bob",
                            "body": "allowed dm"
                        }
                    ]
                }))
            }),
        );
        let mock_base = spawn_mock_server(app).await;
        let mgr = WeChatManager::new(history.clone(), &mock_base, &mock_base);
        let acct_id = "wx_bridge_grp_guard";
        let vk = vault_key_for_account(acct_id);
        save_account_secret(
            &history,
            None,
            &vk,
            &AccountSecret::BrowserBridge {
                bridge_token: None,
                session_token: None,
            },
        )
        .unwrap();
        let ts = now();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, vault_token_key, bridge_config_json, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'browser_bridge', 'Guard', ?2, ?3, 'connected', 1, 0, ?4, ?4)",
                params![
                    acct_id,
                    vk,
                    json!({"bridge_url": mock_base, "session_mode": "browser_box", "has_session": true}).to_string(),
                    ts
                ],
            )
            .unwrap();
        }
        let outcome = mgr.sync_bridge_once(acct_id, None).await.unwrap();
        assert_eq!(outcome.synced_messages, 1);
        let db = history.db().unwrap();
        let stored_ids: Vec<String> = db
            .prepare("SELECT id FROM wechat_messages WHERE account_id = ?1")
            .unwrap()
            .query_map([acct_id], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(stored_ids, vec!["b_dm_ok".to_owned()]);
    }

    #[tokio::test]
    async fn review25_webhook_signature_replay_encoding_aes_key_and_plain_success() {
        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let mgr = WeChatManager::new(history.clone(), "http://127.0.0.1:1", "http://127.0.0.1:1");
        register_manager_for_test(&history, Arc::clone(&mgr));
        let ts = now();

        // 1) Invalid encoding_aes_key is rejected with 400 on create & patch
        let wecom_err = connect_wecom_account(
            &history,
            None,
            &mgr,
            "ww1234567890abcdef",
            1000002,
            "corp_secret_1234567890",
            Some("cb_tok_123"),
            Some("too_short_invalid_key"),
            None,
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(wecom_err.0, StatusCode::BAD_REQUEST);
        assert!(wecom_err.1.contains("encoding_aes_key"));

        let oa_err = connect_official_account(
            &history,
            None,
            &mgr,
            "wx1234567890abcdef",
            "app_secret_1234567890",
            Some("cb_tok_123"),
            Some("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcde!@"),
            None,
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(oa_err.0, StatusCode::BAD_REQUEST);

        let acct_id = "wx_wh_sec";
        let cb_token = "tok_wh_security_99";
        let vk = vault_key_for_account(acct_id);
        save_account_secret(
            &history,
            None,
            &vk,
            &AccountSecret::Wecom {
                corp_id: "ww1234567890abcdef".into(),
                agent_id: 1000002,
                corp_secret: "corp_secret_1234567890".into(),
                callback_token: Some(cb_token.into()),
                encoding_aes_key: None,
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'wecom', 'Sec', 'ww1234567890abcdef', 1000002, ?2, 'connected', 1, 1, ?3, ?3)",
                params![acct_id, vk, ts],
            )
            .unwrap();
        }

        let mut p_aes = empty_patch();
        p_aes.encoding_aes_key = Some("invalid_aes_key".into());
        let resp_aes = patch_account_http(State(ws.clone()), Path(acct_id.into()), Json(p_aes)).await;
        assert_eq!(resp_aes.status(), StatusCode::BAD_REQUEST);

        let now_secs = now() / 1000;
        let fresh_ts = now_secs.to_string();
        let stale_ts = (now_secs - 301).to_string();
        let future_ts = (now_secs + 301).to_string();
        let nonce = "n_sec_1";

        // 2) Stale & far-future timestamps rejected on both verify_webhook_challenge and ingest_webhook_payload
        for bad_ts in [&stale_ts, &future_ts] {
            let sig = compute_callback_signature(cb_token, bad_ts, nonce, None);
            let ch_err = verify_webhook_challenge(
                &history,
                None,
                acct_id,
                &WebhookQuery {
                    signature: Some(sig.clone()),
                    msg_signature: None,
                    timestamp: Some(bad_ts.clone()),
                    nonce: Some(nonce.into()),
                    echostr: Some("echo1".into()),
                },
            )
            .unwrap_err();
            assert_eq!(ch_err.0, StatusCode::UNAUTHORIZED);

            let post_err = ingest_webhook_payload(
                &history,
                None,
                acct_id,
                &WebhookQuery {
                    signature: Some(sig),
                    msg_signature: None,
                    timestamp: Some(bad_ts.clone()),
                    nonce: Some(nonce.into()),
                    echostr: None,
                },
                b"{}",
            )
            .unwrap_err();
            assert_eq!(post_err.0, StatusCode::UNAUTHORIZED);
        }

        // 3) msg_signature supplied WITHOUT Encrypt field must be rejected with 401 (no silent fallback)
        let sig_no_enc = compute_callback_signature(cb_token, &fresh_ts, nonce, None);
        let plain_xml = br#"<xml>
            <FromUserName><![CDATA[wxid_u1]]></FromUserName>
            <CreateTime>1734400100</CreateTime>
            <MsgType><![CDATA[text]]></MsgType>
            <Content><![CDATA[forged]]></Content>
            <MsgId>m_forged</MsgId>
        </xml>"#;
        let fallback_err = ingest_webhook_payload(
            &history,
            None,
            acct_id,
            &WebhookQuery {
                signature: None,
                msg_signature: Some(sig_no_enc.clone()),
                timestamp: Some(fresh_ts.clone()),
                nonce: Some(nonce.into()),
                echostr: None,
            },
            plain_xml,
        )
        .unwrap_err();
        assert_eq!(fallback_err.0, StatusCode::UNAUTHORIZED);

        // 4) Encrypted-only envelope when encoding_aes_key is not configured returns 400 BAD_REQUEST
        let enc_cipher = "BASE64CIPHERTEXTPAYLOAD==";
        let enc_xml = format!("<xml><Encrypt><![CDATA[{enc_cipher}]]></Encrypt></xml>");
        let msg_sig_enc = compute_callback_signature(cb_token, &fresh_ts, nonce, Some(enc_cipher));
        let enc_err = ingest_webhook_payload(
            &history,
            None,
            acct_id,
            &WebhookQuery {
                signature: None,
                msg_signature: Some(msg_sig_enc),
                timestamp: Some(fresh_ts.clone()),
                nonce: Some(nonce.into()),
                echostr: None,
            },
            enc_xml.as_bytes(),
        )
        .unwrap_err();
        assert_eq!(enc_err.0, StatusCode::BAD_REQUEST);
        assert!(enc_err.1.contains("encoding_aes_key"));

        // 5) webhook_http returns HTTP 200 text/plain; charset=utf-8 with body "success"
        let resp = webhook_http(
            State(ws.clone()),
            Path(acct_id.into()),
            Query(WebhookQuery {
                signature: Some(sig_no_enc),
                msg_signature: None,
                timestamp: Some(fresh_ts),
                nonce: Some(nonce.into()),
                echostr: None,
            }),
            Bytes::from_static(plain_xml),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body_bytes[..], b"success");
    }

    #[tokio::test]
    async fn review25_wecom_group_send_uses_appchat_endpoint() {
        let (_dir, history) = test_history();
        let calls: Arc<std::sync::Mutex<Vec<(String, Value)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let c1 = Arc::clone(&calls);
        let c2 = Arc::clone(&calls);
        let app = AxumRouter::new()
            .route(
                "/cgi-bin/gettoken",
                axum_get(|| async {
                    Json(json!({
                        "errcode": 0,
                        "errmsg": "ok",
                        "access_token": "tok_wecom_grp",
                        "expires_in": 7200
                    }))
                }),
            )
            .route(
                "/cgi-bin/message/send",
                axum_post(move |Json(payload): Json<Value>| {
                    let c = Arc::clone(&c1);
                    async move {
                        c.lock().unwrap().push(("/cgi-bin/message/send".into(), payload));
                        Json(json!({ "errcode": 0, "errmsg": "ok", "msgid": "dm_msg_1" }))
                    }
                }),
            )
            .route(
                "/cgi-bin/appchat/send",
                axum_post(move |Json(payload): Json<Value>| {
                    let c = Arc::clone(&c2);
                    async move {
                        c.lock().unwrap().push(("/cgi-bin/appchat/send".into(), payload));
                        Json(json!({ "errcode": 0, "errmsg": "ok", "msgid": "grp_msg_1" }))
                    }
                }),
            );
        let mock_base = spawn_mock_server(app).await;
        let mgr = WeChatManager::new(history.clone(), &mock_base, &mock_base);
        let acct = connect_wecom_account(
            &history,
            None,
            &mgr,
            "ww1234567890abcdef",
            1000009,
            "corp_secret_1234567890",
            None,
            None,
            Some("WeCom Group Routing"),
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap();

        let ts = now();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
                 VALUES (?1, 'wr_team_group', 'group', 'Team Group', 1, ?2)",
                params![acct.id, ts],
            )
            .unwrap();
        }

        mgr.send_message_for_account(&acct.id, None, "wxid_dm_01", "hello dm", None)
            .await
            .unwrap();
        mgr.send_message_for_account(&acct.id, None, "88888@chatroom", "hello room", None)
            .await
            .unwrap();
        mgr.send_message_for_account(&acct.id, None, "wr_team_group", "hello team", None)
            .await
            .unwrap();

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].0, "/cgi-bin/message/send");
        assert_eq!(recorded[0].1["touser"], "wxid_dm_01");
        assert_eq!(recorded[0].1["agentid"], 1000009);

        assert_eq!(recorded[1].0, "/cgi-bin/appchat/send");
        assert_eq!(recorded[1].1["chatid"], "88888@chatroom");
        assert!(recorded[1].1.get("touser").is_none());

        assert_eq!(recorded[2].0, "/cgi-bin/appchat/send");
        assert_eq!(recorded[2].1["chatid"], "wr_team_group");
        assert!(recorded[2].1.get("touser").is_none());
    }

    #[tokio::test]
    async fn review25_patch_account_validation_enable_verify_poller_and_bridge_ready() {
        let (_dir, history) = test_history();
        let fail_token = Arc::new(AtomicBool::new(true));
        let ft = Arc::clone(&fail_token);
        let app = AxumRouter::new()
            .route(
                "/cgi-bin/gettoken",
                axum_get(move || {
                    let ft = Arc::clone(&ft);
                    async move {
                        if ft.load(Ordering::SeqCst) {
                            Json(json!({ "errcode": 40013, "errmsg": "invalid corpid" }))
                        } else {
                            Json(json!({
                                "errcode": 0,
                                "errmsg": "ok",
                                "access_token": "tok_ok",
                                "expires_in": 7200
                            }))
                        }
                    }
                }),
            )
            .route(
                "/sessions/{id}/status",
                axum_get(|| async { Json(json!({ "status": "connected" })) }),
            )
            .route(
                "/sessions/{id}/sync",
                axum_post(|| async { Json(json!({ "messages": [] })) }),
            );
        let mock_base = spawn_mock_server(app).await;
        let mgr = WeChatManager::new(history.clone(), &mock_base, &mock_base);
        register_manager_for_test(&history, Arc::clone(&mgr));
        let ws = test_workspace(&history);
        let ts = now();

        // 1) Invalid account_handle / display_name returns 400 and does NOT wipe existing values to NULL
        let wecom_id = "wx_patch_wecom";
        let wecom_key = vault_key_for_account(wecom_id);
        save_account_secret(
            &history,
            None,
            &wecom_key,
            &AccountSecret::Wecom {
                corp_id: "ww1234567890abcdef".into(),
                agent_id: 1000002,
                corp_secret: "corp_secret_1234567890".into(),
                callback_token: None,
                encoding_aes_key: None,
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, account_handle, display_name, vault_token_key, status, enabled, last_error, created_ms, updated_ms)
                 VALUES (?1, 'wecom', 'PatchWeCom', 'ww1234567890abcdef', 1000002, 'orig_handle', 'Orig Name', ?2, 'disconnected', 0, 'stale err', ?3, ?3)",
                params![wecom_id, wecom_key, ts],
            )
            .unwrap();
        }
        let mut p_bad_handle = empty_patch();
        p_bad_handle.account_handle = Some("bad\x07handle".into());
        let resp = patch_account_http(State(ws.clone()), Path(wecom_id.into()), Json(p_bad_handle)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let mut p_long_display = empty_patch();
        p_long_display.display_name = Some("x".repeat(129));
        let resp = patch_account_http(State(ws.clone()), Path(wecom_id.into()), Json(p_long_display)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        {
            let db = history.db().unwrap();
            let (h, d): (Option<String>, Option<String>) = db
                .query_row(
                    "SELECT account_handle, display_name FROM wechat_accounts WHERE id = ?1",
                    [wecom_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(h.as_deref(), Some("orig_handle"));
            assert_eq!(d.as_deref(), Some("Orig Name"));
        }

        // 2) Enabling disabled WeCom via PATCH verifies credentials:
        //    failing token -> status='error' with fresh last_error (not blindly 'connected')
        let mut p_en = empty_patch();
        p_en.enabled = Some(true);
        let resp = patch_account_http(State(ws.clone()), Path(wecom_id.into()), Json(p_en)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let db = history.db().unwrap();
            let (st, err): (String, Option<String>) = db
                .query_row(
                    "SELECT status, last_error FROM wechat_accounts WHERE id = ?1",
                    [wecom_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(st, "error");
            assert!(err.as_deref().unwrap_or("").contains("40013"));
        }
        //    healthy token -> status='connected' and clears last_error
        fail_token.store(false, Ordering::SeqCst);
        let mut p_en2 = empty_patch();
        p_en2.enabled = Some(true);
        let resp = patch_account_http(State(ws.clone()), Path(wecom_id.into()), Json(p_en2)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let db = history.db().unwrap();
            let (st, err): (String, Option<String>) = db
                .query_row(
                    "SELECT status, last_error FROM wechat_accounts WHERE id = ?1",
                    [wecom_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(st, "connected");
            assert_eq!(err, None);
        }

        // 3) Validation runs BEFORE mutating Vault: enabling browser_bridge without bridge_url
        //    while also passing bridge_token returns 400 and leaves stored secret unchanged
        let br_id = "wx_patch_bridge";
        let br_key = vault_key_for_account(br_id);
        save_account_secret(
            &history,
            None,
            &br_key,
            &AccountSecret::BrowserBridge {
                bridge_token: Some("original_tok".into()),
                session_token: Some("keep_sess".into()),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, vault_token_key, bridge_config_json, status, enabled, created_ms, updated_ms)
                 VALUES (?1, 'browser_bridge', 'PatchBridge', ?2, '{\"bridge_url\":null,\"session_mode\":\"browser_box\",\"has_session\":false}', 'disconnected', 0, ?3, ?3)",
                params![br_id, br_key, ts],
            )
            .unwrap();
        }
        if std::env::var("SWARMHUB_WECHAT_BRIDGE_URL").is_err() {
            mgr.set_builtin_bridge_enabled(false);
            let mut p_mut = empty_patch();
            p_mut.bridge_token = Some("should_not_persist".into());
            p_mut.enabled = Some(true);
            let resp = patch_account_http(State(ws.clone()), Path(br_id.into()), Json(p_mut)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let sec = load_account_secret(&history, None, &br_key).unwrap().unwrap();
            match sec {
                AccountSecret::BrowserBridge {
                    bridge_token,
                    session_token,
                } => {
                    assert_eq!(bridge_token.as_deref(), Some("original_tok"));
                    assert_eq!(session_token.as_deref(), Some("keep_sess"));
                }
                _ => panic!("unexpected secret variant"),
            }
            mgr.set_builtin_bridge_enabled(true);
        }

        // 4) Patching bridge_url on an ALREADY-enabled browser_bridge (without passing enabled)
        //    starts/restarts the poller
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE wechat_accounts SET enabled = 1, status = 'connected' WHERE id = ?1",
                [br_id],
            )
            .unwrap();
        }
        assert!(!mgr.has_active_poller(br_id));
        let mut p_url = empty_patch();
        p_url.bridge_url = Some(mock_base.clone());
        let resp = patch_account_http(State(ws.clone()), Path(br_id.into()), Json(p_url)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(mgr.has_active_poller(br_id));
        mgr.stop_poller(br_id);

        // 5) bridge_ready is true by default via built-in QR bridge; when disabled, reflects ONLY SWARMHUB_WECHAT_BRIDGE_URL
        {
            let resp = list_accounts_http(State(ws.clone())).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), 1024 * 64).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(parsed["bridge_ready"], json!(true));
            assert!(parsed["bridge_hint"].is_null());
        }
        if std::env::var("SWARMHUB_WECHAT_BRIDGE_URL").is_err() {
            mgr.set_builtin_bridge_enabled(false);
            let resp = list_accounts_http(State(ws.clone())).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), 1024 * 64).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(parsed["bridge_ready"], json!(false));
            assert!(parsed["bridge_hint"].as_str().is_some());
            mgr.set_builtin_bridge_enabled(true);
        }
    }

    #[tokio::test]
    async fn zero_config_builtin_wechat_bridge_end_to_end_connect_pair_sync_and_draft_send() {
        let (_dir, history) = test_history();
        let mock_base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let mbh = Arc::clone(&mock_base_holder);
        let poll_step = Arc::new(AtomicUsize::new(0));
        let ps = Arc::clone(&poll_step);
        let sent_texts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let st = Arc::clone(&sent_texts);

        let mock_app = AxumRouter::new()
            .route(
                "/jslogin",
                axum_get(|| async {
                    r#"window.QRLogin.code = 200; window.QRLogin.uuid = "E2E_UUID_9000";"#
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(move || {
                    let ps = Arc::clone(&ps);
                    let mbh = Arc::clone(&mbh);
                    async move {
                        if ps.fetch_add(1, Ordering::SeqCst) == 0 {
                            "window.code=201;".to_owned()
                        } else {
                            let base = mbh.lock().unwrap().clone();
                            format!(
                                r#"window.code=200;window.redirect_uri="{base}/cgi-bin/mmwebwx-bin/webwxnewloginpage?ticket=e2e";"#
                            )
                        }
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxnewloginpage",
                axum_get(|| async {
                    r#"<error><ret>0</ret><message></message><skey>@crypt_e2e</skey><wxsid>sid_e2e</wxsid><wxuin>55555</wxuin><pass_ticket>pt_e2e</pass_ticket></error>"#
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxinit",
                axum_post(|| async {
                    Json(json!({
                        "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                        "User": { "UserName": "@konrad_self", "NickName": "Konrad" },
                        "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 1 }] },
                        "ContactList": [
                            { "UserName": "@bob_wx", "NickName": "Bob", "RemarkName": "" }
                        ]
                    }))
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxstatusnotify",
                axum_post(|| async { Json(json!({ "BaseResponse": { "Ret": 0 } })) }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxgetcontact",
                axum_get(|| async {
                    Json(json!({ "BaseResponse": { "Ret": 0 }, "MemberList": [] }))
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsync",
                axum_post(|| async {
                    Json(json!({
                        "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                        "SyncCheckKey": { "Count": 1, "List": [{ "Key": 1, "Val": 2 }] },
                        "AddMsgList": [
                            {
                                "MsgId": "e2e_msg_1",
                                "MsgType": 1,
                                "FromUserName": "@bob_wx",
                                "ToUserName": "@konrad_self",
                                "Content": "Are we shipping today?",
                                "CreateTime": 1700001000
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsendmsg",
                axum_post(move |Json(val): Json<Value>| {
                    let st = Arc::clone(&st);
                    async move {
                        if let Some(content) = val["Msg"]["Content"].as_str() {
                            st.lock().unwrap().push(content.to_owned());
                        }
                        Json(json!({
                            "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                            "MsgID": "e2e_sent_1"
                        }))
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxlogout",
                axum_post(|| async { Json(json!({ "ok": true })) }),
            );

        let mock_base = spawn_mock_server(mock_app).await;
        *mock_base_holder.lock().unwrap() = mock_base.clone();

        let mgr = WeChatManager::with_upstream(
            history.clone(),
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            crate::wechat_bridge::WeChatUpstreamConfig::for_mock(&mock_base),
        );
        register_manager_for_test(&history, Arc::clone(&mgr));
        let ws = test_workspace(&history);

        // 1) list_accounts reports bridge_ready == true with zero manual config
        let list_resp = list_accounts_http(State(ws.clone())).await;
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_val: Value = serde_json::from_slice(
            &axum::body::to_bytes(list_resp.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_val["bridge_ready"], json!(true));
        assert!(list_val["bridge_hint"].is_null());

        // 2) Connect Personal account with bridge_url = None -> immediately returns live QR!
        let acct = connect_browser_bridge_account(
            &history,
            None,
            &mgr,
            Some("Zero-Config WeChat"),
            None,
            None,
            Some("browser_box"),
            None,
            true,
        )
        .await
        .unwrap();
        mgr.stop_poller(&acct.id);
        assert_eq!(acct.status, "pairing");
        assert!(acct.bridge_url.is_none());
        assert_eq!(
            acct.qr.as_deref(),
            Some("https://login.weixin.qq.com/l/E2E_UUID_9000")
        );

        // 3) Poll until built-in bridge transitions to connected
        for _ in 0..40 {
            let _ = mgr.poll_bridge_once(&acct.id, None).await;
            if mgr
                .live_state(&acct.id)
                .is_some_and(|s| s.status == "connected")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(
            mgr.live_state(&acct.id).map(|s| s.status).as_deref(),
            Some("connected")
        );

        // 4) Sync pulls message from built-in bridge into SQLite
        let synced = mgr.sync_bridge_once(&acct.id, None).await.unwrap();
        assert_eq!(synced.synced_messages, 1);

        // 5) Send delivers through built-in bridge
        let msg_id = mgr
            .send_message_for_account(&acct.id, None, "@bob_wx", "Yes, shipping now!", None)
            .await
            .unwrap();
        assert_eq!(msg_id, "e2e_sent_1");
        assert_eq!(sent_texts.lock().unwrap().as_slice(), &["Yes, shipping now!"]);

        // 6) Disconnect cleans up
        let disc = disconnect_account_http(State(ws.clone()), Path(acct.id.clone())).await;
        assert_eq!(disc.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn review25_http_handlers_propagate_sqlite_errors_as_500() {
        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let mgr = WeChatManager::new(history.clone(), "http://127.0.0.1:1", "http://127.0.0.1:1");
        register_manager_for_test(&history, Arc::clone(&mgr));

        // Drop wechat tables to force SQLite query errors (previously swallowed as 404 or 200 [])
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "DROP TABLE wechat_drafts;
                 DROP TABLE wechat_messages;
                 DROP TABLE wechat_chats;
                 DROP TABLE wechat_bot_grants;
                 DROP TABLE wechat_accounts;",
            )
            .unwrap();
        }

        assert_eq!(
            test_account_http(State(ws.clone()), Path("wx1".into()))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            sync_account_http(State(ws.clone()), Path("wx1".into()))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            connect_account_http(State(ws.clone()), Path("wx1".into()))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            disconnect_account_http(State(ws.clone()), Path("wx1".into()))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            get_grants_http(State(ws.clone()), Path("wx1".into()))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            list_chats_http(
                State(ws.clone()),
                Path("wx1".into()),
                Query(ChatsQuery { limit: None }),
            )
            .await
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            list_messages_http(
                State(ws.clone()),
                Path("wx1".into()),
                Query(MessagesQuery {
                    chat_id: "wxid_abc".into(),
                    limit: None,
                }),
            )
            .await
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            list_drafts_http(
                State(ws.clone()),
                Query(DraftsQuery { account_id: None }),
            )
            .await
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn encoding_aes_key_validation_accepts_43_alnum_and_rejects_invalid() {
        let tencent_doc_key = "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C";
        assert_eq!(
            validate_encoding_aes_key(&format!("  {tencent_doc_key}\n")).unwrap(),
            tencent_doc_key
        );
        let canonical_key = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg";
        assert_eq!(
            validate_encoding_aes_key(canonical_key).unwrap(),
            canonical_key
        );

        assert!(validate_encoding_aes_key("").is_err());
        assert!(validate_encoding_aes_key(&"a".repeat(42)).is_err());
        assert!(validate_encoding_aes_key(&"a".repeat(44)).is_err());
        assert!(validate_encoding_aes_key(&format!("{}+", "A".repeat(42))).is_err());
        assert!(validate_encoding_aes_key(&format!("{}/", "A".repeat(42))).is_err());
        assert!(validate_encoding_aes_key(&format!("{}-", "A".repeat(42))).is_err());
        assert!(validate_encoding_aes_key(&format!("{}_", "A".repeat(42))).is_err());
        assert!(validate_encoding_aes_key(&format!("{}=", "A".repeat(42))).is_err());
    }

    #[tokio::test]
    async fn wecom_encrypted_get_echostr_challenge_verification() {
        use crate::wechat_runtime::{aes256_cbc_encrypt, encrypt_wechat_callback};
        use base64::Engine as _;

        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let ts = now();
        let acct_id = "wx_wecom_enc_get";
        let corp_id = "ww_corp_enc_123456";
        let cb_token = "wecom_cb_token_xyz";
        let aes_key = "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C";
        let vk = vault_key_for_account(acct_id);

        save_account_secret(
            &history,
            None,
            &vk,
            &AccountSecret::Wecom {
                corp_id: corp_id.into(),
                agent_id: 1000002,
                corp_secret: "wecom_secret_1234567890".into(),
                callback_token: Some(cb_token.into()),
                encoding_aes_key: Some(aes_key.into()),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'wecom', 'WeCom Encrypted', ?2, 1000002, ?3, 'connected', 1, 1, ?4, ?4)",
                params![acct_id, corp_id, vk, ts],
            )
            .unwrap();
        }

        let now_secs = (now() / 1000).to_string();
        let nonce = "nonce_enc_get_1";
        let plain_echostr = "5845874298347598234";
        let enc_echostr =
            encrypt_wechat_callback(aes_key, plain_echostr, corp_id, *b"1234567890abcdef")
                .unwrap();
        let msg_sig = compute_callback_signature(cb_token, &now_secs, nonce, Some(&enc_echostr));

        // 1) Happy path via HTTP handler returns decrypted echostr as text/plain
        let resp = webhook_verify_http(
            State(ws.clone()),
            Path(acct_id.into()),
            Query(WebhookQuery {
                signature: None,
                msg_signature: Some(msg_sig.clone()),
                timestamp: Some(now_secs.clone()),
                nonce: Some(nonce.into()),
                echostr: Some(enc_echostr.clone()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(std::str::from_utf8(&body).unwrap(), plain_echostr);

        // 2) Wrong msg_signature rejected with 401
        let bad_sig_err = verify_webhook_challenge(
            &history,
            None,
            acct_id,
            &WebhookQuery {
                signature: None,
                msg_signature: Some("f".repeat(40)),
                timestamp: Some(now_secs.clone()),
                nonce: Some(nonce.into()),
                echostr: Some(enc_echostr),
            },
        )
        .unwrap_err();
        assert_eq!(bad_sig_err.0, StatusCode::UNAUTHORIZED);

        // 3) Wrong corp_id / receive_id inside encrypted payload rejected with 401
        let wrong_corp_enc = encrypt_wechat_callback(
            aes_key,
            plain_echostr,
            "ww_wrong_corp_id",
            *b"1234567890abcdef",
        )
        .unwrap();
        let wrong_corp_sig =
            compute_callback_signature(cb_token, &now_secs, nonce, Some(&wrong_corp_enc));
        let wrong_corp_err = verify_webhook_challenge(
            &history,
            None,
            acct_id,
            &WebhookQuery {
                signature: None,
                msg_signature: Some(wrong_corp_sig),
                timestamp: Some(now_secs.clone()),
                nonce: Some(nonce.into()),
                echostr: Some(wrong_corp_enc),
            },
        )
        .unwrap_err();
        assert_eq!(wrong_corp_err.0, StatusCode::UNAUTHORIZED);

        // 4) Bad PKCS#7 padding inside encrypted payload rejected with 400
        let raw_key = decode_encoding_aes_key(aes_key).unwrap();
        let iv: [u8; 16] = raw_key[..16].try_into().unwrap();
        let mut bad_pad_plain = vec![0x41u8; 32];
        bad_pad_plain[30] = 0x01;
        bad_pad_plain[31] = 0x05; // claims 5 bytes of 0x05, but byte 30 is 0x01
        let bad_pad_b64 = base64::engine::general_purpose::STANDARD
            .encode(aes256_cbc_encrypt(&raw_key, &iv, &bad_pad_plain));
        let bad_pad_sig =
            compute_callback_signature(cb_token, &now_secs, nonce, Some(&bad_pad_b64));
        let bad_pad_err = verify_webhook_challenge(
            &history,
            None,
            acct_id,
            &WebhookQuery {
                signature: None,
                msg_signature: Some(bad_pad_sig),
                timestamp: Some(now_secs),
                nonce: Some(nonce.into()),
                echostr: Some(bad_pad_b64),
            },
        )
        .unwrap_err();
        assert_eq!(bad_pad_err.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn wecom_encrypted_post_xml_inbound_ingestion_into_sqlite() {
        use crate::wechat_runtime::encrypt_wechat_callback;

        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let ts = now();
        let acct_id = "wx_wecom_enc_post";
        let corp_id = "ww_corp_inbound_99";
        let cb_token = "wecom_post_token_42";
        let aes_key = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg";
        let vk = vault_key_for_account(acct_id);

        save_account_secret(
            &history,
            None,
            &vk,
            &AccountSecret::Wecom {
                corp_id: corp_id.into(),
                agent_id: 1000002,
                corp_secret: "wecom_secret_1234567890".into(),
                callback_token: Some(cb_token.into()),
                encoding_aes_key: Some(aes_key.into()),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'wecom', 'WeCom Encrypted POST', ?2, 1000002, ?3, 'connected', 1, 1, ?4, ?4)",
                params![acct_id, corp_id, vk, ts],
            )
            .unwrap();
        }

        let now_secs = now() / 1000;
        let ts_str = now_secs.to_string();
        let nonce = "nonce_post_1";
        let inner_xml = format!(
            "<xml>\
                <ToUserName><![CDATA[{corp_id}]]></ToUserName>\
                <FromUserName><![CDATA[konrad_wecom]]></FromUserName>\
                <CreateTime>{now_secs}</CreateTime>\
                <MsgType><![CDATA[text]]></MsgType>\
                <Content><![CDATA[Hello encrypted WeCom! 你好]]></Content>\
                <MsgId>998877665544332211</MsgId>\
                <AgentID>1000002</AgentID>\
            </xml>"
        );
        let encrypted =
            encrypt_wechat_callback(aes_key, &inner_xml, corp_id, *b"fedcba9876543210").unwrap();
        let outer_xml = format!(
            "<xml>\
                <ToUserName><![CDATA[{corp_id}]]></ToUserName>\
                <Encrypt><![CDATA[{encrypted}]]></Encrypt>\
                <AgentID><![CDATA[1000002]]></AgentID>\
            </xml>"
        );
        let msg_sig = compute_callback_signature(cb_token, &ts_str, nonce, Some(&encrypted));

        let resp = webhook_http(
            State(ws.clone()),
            Path(acct_id.into()),
            Query(WebhookQuery {
                signature: None,
                msg_signature: Some(msg_sig),
                timestamp: Some(ts_str.clone()),
                nonce: Some(nonce.into()),
                echostr: None,
            }),
            Bytes::from(outer_xml),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"success");

        // Verify decrypted message is stored cleanly in SQLite (drop db guard before next call)
        {
            let db = history.db().unwrap();
            let (chat_id, sender_id, msg_body): (String, String, String) = db
                .query_row(
                    "SELECT chat_id, sender_id, body FROM wechat_messages WHERE account_id = ?1 AND id = ?2",
                    params![acct_id, "998877665544332211"],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(chat_id, "konrad_wecom");
            assert_eq!(sender_id, "konrad_wecom");
            assert_eq!(msg_body, "Hello encrypted WeCom! 你好");
        }

        // Wrong receive_id on POST is rejected with 401 and does not persist to SQLite
        let forged_enc =
            encrypt_wechat_callback(aes_key, &inner_xml, "ww_forged_corp", *b"fedcba9876543210")
                .unwrap();
        let forged_xml = format!("<xml><Encrypt><![CDATA[{forged_enc}]]></Encrypt></xml>");
        let forged_sig = compute_callback_signature(cb_token, &ts_str, nonce, Some(&forged_enc));
        let err = ingest_webhook_payload(
            &history,
            None,
            acct_id,
            &WebhookQuery {
                signature: None,
                msg_signature: Some(forged_sig),
                timestamp: Some(ts_str),
                nonce: Some(nonce.into()),
                echostr: None,
            },
            forged_xml.as_bytes(),
        )
        .unwrap_err();
        assert_eq!(err.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn plaintext_official_account_callback_regression() {
        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let ts = now();
        let acct_id = "wx_oa_plain_reg";
        let app_id = "wx1234567890plain";
        let cb_token = "oa_plain_token_88";
        let vk = vault_key_for_account(acct_id);

        save_account_secret(
            &history,
            None,
            &vk,
            &AccountSecret::OfficialAccount {
                app_id: app_id.into(),
                app_secret: "oa_secret_1234567890".into(),
                callback_token: Some(cb_token.into()),
                encoding_aes_key: None,
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, app_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'official_account', 'OA Plaintext', ?2, ?3, 'connected', 1, 1, ?4, ?4)",
                params![acct_id, app_id, vk, ts],
            )
            .unwrap();
        }

        let now_secs = now() / 1000;
        let ts_str = now_secs.to_string();
        let nonce = "oa_plain_nonce";
        let sig = compute_callback_signature(cb_token, &ts_str, nonce, None);

        // GET challenge works unchanged in plaintext mode
        let get_resp = webhook_verify_http(
            State(ws.clone()),
            Path(acct_id.into()),
            Query(WebhookQuery {
                signature: Some(sig.clone()),
                msg_signature: None,
                timestamp: Some(ts_str.clone()),
                nonce: Some(nonce.into()),
                echostr: Some("plain_oa_echo_777".into()),
            }),
        )
        .await;
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_body = axum::body::to_bytes(get_resp.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&get_body[..], b"plain_oa_echo_777");

        // POST plaintext XML works unchanged
        let plain_xml = format!(
            "<xml>\
                <ToUserName><![CDATA[gh_swarmhub_oa]]></ToUserName>\
                <FromUserName><![CDATA[openid_alice_01]]></FromUserName>\
                <CreateTime>{now_secs}</CreateTime>\
                <MsgType><![CDATA[text]]></MsgType>\
                <Content><![CDATA[Plaintext OA message still works]]></Content>\
                <MsgId>55443322110099</MsgId>\
            </xml>"
        );
        let post_resp = webhook_http(
            State(ws),
            Path(acct_id.into()),
            Query(WebhookQuery {
                signature: Some(sig),
                msg_signature: None,
                timestamp: Some(ts_str),
                nonce: Some(nonce.into()),
                echostr: None,
            }),
            Bytes::from(plain_xml),
        )
        .await;
        assert_eq!(post_resp.status(), StatusCode::OK);

        let db = history.db().unwrap();
        let body: String = db
            .query_row(
                "SELECT body FROM wechat_messages WHERE account_id = ?1 AND id = ?2",
                params![acct_id, "55443322110099"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(body, "Plaintext OA message still works");
    }

    #[tokio::test]
    async fn signature_only_post_rejected_when_encoding_aes_key_configured() {
        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let ts = now();
        let acct_id = "wx_wecom_no_downgrade";
        let corp_id = "ww_no_downgrade_corp";
        let cb_token = "cb_token_no_downgrade";
        let aes_key = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
        let vk = vault_key_for_account(acct_id);

        save_account_secret(
            &history,
            None,
            &vk,
            &AccountSecret::Wecom {
                corp_id: corp_id.into(),
                agent_id: 1000002,
                corp_secret: "secret_1234567890".into(),
                callback_token: Some(cb_token.into()),
                encoding_aes_key: Some(aes_key.into()),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'wecom', 'WeCom No Downgrade', ?2, 1000002, ?3, 'connected', 1, 1, ?4, ?4)",
                params![acct_id, corp_id, vk, ts],
            )
            .unwrap();
        }

        let now_secs = now() / 1000;
        let ts_str = now_secs.to_string();
        let nonce = "downgrade_nonce_1";
        let sig = compute_callback_signature(cb_token, &ts_str, nonce, None);
        let plaintext_xml = format!(
            "<xml>\
                <ToUserName><![CDATA[{corp_id}]]></ToUserName>\
                <FromUserName><![CDATA[attacker]]></FromUserName>\
                <CreateTime>{now_secs}</CreateTime>\
                <MsgType><![CDATA[text]]></MsgType>\
                <Content><![CDATA[Injected plaintext]]></Content>\
                <MsgId>112233445566778899</MsgId>\
            </xml>"
        );

        let resp = webhook_http(
            State(ws),
            Path(acct_id.into()),
            Query(WebhookQuery {
                signature: Some(sig),
                msg_signature: None,
                timestamp: Some(ts_str),
                nonce: Some(nonce.into()),
                echostr: None,
            }),
            Bytes::from(plaintext_xml),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let db = history.db().unwrap();
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM wechat_messages WHERE account_id = ?1",
                params![acct_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn signature_only_get_challenge_rejected_for_wecom_with_aes_key_but_allowed_for_oa() {
        let (_dir, history) = test_history();
        let ws = test_workspace(&history);
        let ts = now();
        let aes_key = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";

        // 1) WeCom with encoding_aes_key rejects signature-only GET challenge
        let wecom_id = "wx_wecom_get_strict";
        let wecom_token = "wecom_get_token";
        let wecom_vk = vault_key_for_account(wecom_id);
        save_account_secret(
            &history,
            None,
            &wecom_vk,
            &AccountSecret::Wecom {
                corp_id: "ww_strict_corp".into(),
                agent_id: 1000003,
                corp_secret: "secret_1234567890".into(),
                callback_token: Some(wecom_token.into()),
                encoding_aes_key: Some(aes_key.into()),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, corp_id, agent_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'wecom', 'WeCom Strict GET', 'ww_strict_corp', 1000003, ?2, 'connected', 1, 1, ?3, ?3)",
                params![wecom_id, wecom_vk, ts],
            )
            .unwrap();
        }

        let now_secs = now() / 1000;
        let ts_str = now_secs.to_string();
        let nonce = "get_strict_nonce";
        let wecom_sig = compute_callback_signature(wecom_token, &ts_str, nonce, None);
        let wecom_resp = webhook_verify_http(
            State(ws.clone()),
            Path(wecom_id.into()),
            Query(WebhookQuery {
                signature: Some(wecom_sig),
                msg_signature: None,
                timestamp: Some(ts_str.clone()),
                nonce: Some(nonce.into()),
                echostr: Some("wecom_plain_echo".into()),
            }),
        )
        .await;
        assert_eq!(wecom_resp.status(), StatusCode::UNAUTHORIZED);

        // 2) OfficialAccount with encoding_aes_key still accepts signature-only GET challenge
        let oa_id = "wx_oa_get_compat";
        let oa_token = "oa_get_token";
        let oa_vk = vault_key_for_account(oa_id);
        save_account_secret(
            &history,
            None,
            &oa_vk,
            &AccountSecret::OfficialAccount {
                app_id: "wx_oa_compat_app".into(),
                app_secret: "oa_secret_1234567890".into(),
                callback_token: Some(oa_token.into()),
                encoding_aes_key: Some(aes_key.into()),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO wechat_accounts (id, mode, label, app_id, vault_token_key, status, enabled, ingest_groups, created_ms, updated_ms)
                 VALUES (?1, 'official_account', 'OA Compat GET', 'wx_oa_compat_app', ?2, 'connected', 1, 1, ?3, ?3)",
                params![oa_id, oa_vk, ts],
            )
            .unwrap();
        }

        let oa_sig = compute_callback_signature(oa_token, &ts_str, nonce, None);
        let oa_resp = webhook_verify_http(
            State(ws),
            Path(oa_id.into()),
            Query(WebhookQuery {
                signature: Some(oa_sig),
                msg_signature: None,
                timestamp: Some(ts_str),
                nonce: Some(nonce.into()),
                echostr: Some("oa_plain_echo_ok".into()),
            }),
        )
        .await;
        assert_eq!(oa_resp.status(), StatusCode::OK);
        let oa_body = axum::body::to_bytes(oa_resp.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&oa_body[..], b"oa_plain_echo_ok");
    }
}
