//! Native Telegram Integration: operator REST API, Bot API & MTProto account management,
//! bot-callable MCP tools & CLI (`telegram_chats`, `telegram_search`, `telegram_read`,
//! `telegram_draft`, `telegram_send`), per-bot grant enforcement (with optional chat allowlists),
//! FTS5 message search, signed draft review cards, and direct send for `read_send`/`send_only` grants.

use crate::{
    Workspace, bots,
    helpers::{Action, cli as road},
    history::{History, now},
    telegram_runtime::{
        AccountSecret, IngestMessage, MTPROTO_BRIDGE_HINT, MtprotoConfig, SendError,
        TelegramManager, delete_account_secret, load_account_secret, manager_for, random_hex_id,
        save_account_secret, upsert_message_row, vault_key_for_account,
    },
    vault::Vault,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
};

const MAX_CHATS_LIMIT: usize = 50;
const DEFAULT_CHATS_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 30;
const DEFAULT_SEARCH_LIMIT: usize = 15;
const MAX_READ_LIMIT: usize = 50;
const DEFAULT_READ_LIMIT: usize = 25;
const MAX_DRAFT_BODY_CHARS: usize = 4096;
const MAX_DRAFT_BODY_BYTES: usize = 16 * 1024;
const MAX_LABEL_CHARS: usize = 80;
const MAX_CHAT_ALLOWLIST_LEN: usize = 200;
const DEDUP_WINDOW_MS: i64 = 10 * 60 * 1_000;
const RATE_LIMIT_WINDOW_MS: i64 = 60 * 60 * 1_000;
const RATE_LIMIT_TOTAL_PER_HOUR: i64 = 10;
const RATE_LIMIT_PER_CHAT_PER_HOUR: i64 = 3;
const BOT_NOTICE_TTL_MS: i64 = 6 * 60 * 60 * 1_000;
const UNCONFIRMED_ERROR: &str = "Delivery unconfirmed. Check Telegram before resending.";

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

pub(crate) const CLI_USAGE: &str = "Telegram:
  swarmhub-herdr telegram chats [--account ID] [--limit N]
  swarmhub-herdr telegram search QUERY [--account ID] [--chat CHAT_ID] [--limit N]
  swarmhub-herdr telegram read CHAT_ID [--account ID] [--limit N]
  swarmhub-herdr telegram draft CHAT_ID BODY [--account ID] [--recipient NAME] [--reply-to MSG_ID]
  swarmhub-herdr telegram send CHAT_ID BODY [--account ID] [--recipient NAME] [--reply-to MSG_ID]";

/// Bot-callable Telegram operations. Account management & operator draft approval are strictly excluded.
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
    pub bot_user_id: Option<i64>,
    pub username: Option<String>,
    pub phone_number: Option<String>,
    pub status: String,
    pub enabled: bool,
    pub ingest_groups: bool,
    pub update_offset: i64,
    pub last_connected_ms: Option<i64>,
    pub last_poll_ms: Option<i64>,
    pub last_error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub chat_count: i64,
    pub message_count: i64,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
    pub mtproto_api_id: Option<i64>,
    pub mtproto_bridge_url: Option<String>,
    pub mtproto_auth_method: Option<String>,
    pub mtproto_has_session: bool,
    pub grants: Vec<BotGrant>,
    pub pending_drafts: Vec<OutboundDraft>,
}

#[derive(Clone, Debug, Serialize)]
struct AccountsResponse {
    accounts: Vec<AccountSummary>,
    bots: Vec<String>,
    vault_configured: bool,
    bot_api_ready: bool,
    mtproto_ready: bool,
    mtproto_hint: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAccountBody {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    bot_token: Option<String>,
    #[serde(default)]
    phone_number: Option<String>,
    #[serde(default)]
    api_id: Option<i64>,
    #[serde(default)]
    api_hash: Option<String>,
    #[serde(default)]
    session_string: Option<String>,
    #[serde(default)]
    auth_method: Option<String>,
    #[serde(default)]
    bridge_url: Option<String>,
    #[serde(default)]
    bridge_token: Option<String>,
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
    bot_token: Option<String>,
    #[serde(default)]
    bridge_url: Option<String>,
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

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/api/integrations/telegram/accounts",
            get(list_accounts_http).post(create_account_http),
        )
        .route(
            "/api/integrations/telegram/accounts/{id}",
            patch(patch_account_http).delete(delete_account_http),
        )
        .route(
            "/api/integrations/telegram/accounts/{id}/test",
            post(test_account_http),
        )
        .route(
            "/api/integrations/telegram/accounts/{id}/sync",
            post(sync_account_http),
        )
        .route(
            "/api/integrations/telegram/accounts/{id}/connect",
            post(connect_account_http),
        )
        .route(
            "/api/integrations/telegram/accounts/{id}/disconnect",
            post(disconnect_account_http),
        )
        .route(
            "/api/integrations/telegram/accounts/{id}/grants",
            get(get_grants_http).put(put_grants_http),
        )
        .route(
            "/api/integrations/telegram/accounts/{id}/chats",
            get(list_chats_http),
        )
        .route(
            "/api/integrations/telegram/accounts/{id}/messages",
            get(list_messages_http),
        )
        .route("/api/integrations/telegram/drafts", get(list_drafts_http))
        .route(
            "/api/integrations/telegram/drafts/{id}/approve",
            post(approve_draft_http),
        )
        .route(
            "/api/integrations/telegram/drafts/{id}/reject",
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
        "bot_api" | "bot" => Ok("bot_api"),
        "mtproto" | "personal" => Ok("mtproto"),
        _ => Err("mode must be 'bot_api' or 'mtproto'.".into()),
    }
}

pub(crate) fn validate_access(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok("none"),
        "read" | "read_only" => Ok("read_only"),
        "read_draft" => Ok("read_draft"),
        "read_send" => Ok("read_send"),
        "send_only" => Ok("send_only"),
        _ => Err(
            "access must be 'none', 'read_only' (or 'read'), 'read_draft', 'read_send', or 'send_only'."
                .into(),
        ),
    }
}

fn access_allows_read(access: &str) -> bool {
    matches!(access, "read_only" | "read_draft" | "read_send")
}

fn access_allows_draft(access: &str) -> bool {
    matches!(access, "read_draft" | "read_send" | "send_only")
}

fn access_allows_direct_send(access: &str) -> bool {
    matches!(access, "read_send" | "send_only")
}

pub(crate) fn validate_bot_token(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let Some((id_part, secret_part)) = trimmed.split_once(':') else {
        return Err("Bot API token must match BotFather format '<bot_id>:<secret>'.".into());
    };
    let valid_id =
        !id_part.is_empty() && id_part.len() <= 20 && id_part.bytes().all(|b| b.is_ascii_digit());
    let valid_secret = secret_part.len() >= 10
        && secret_part.len() <= 128
        && secret_part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid_id || !valid_secret || trimmed.chars().any(char::is_whitespace) {
        return Err("Bot API token must match BotFather format '<bot_id>:<secret>'.".into());
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_chat_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if raw != trimmed || trimmed.is_empty() || trimmed.len() > 64 {
        return Err(
            "chat_id must be a Telegram numeric chat ID (e.g. 123456789 or -1001234567890) or @username."
                .into(),
        );
    }
    if let Some(username) = trimmed.strip_prefix('@') {
        let valid = username.len() >= 3
            && username.len() <= 63
            && username
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid {
            return Err("Telegram @username chat_id contains invalid characters.".into());
        }
        return Ok(trimmed.to_owned());
    }
    let digits = trimmed.strip_prefix('-').unwrap_or(trimmed);
    if digits.is_empty() || digits.len() > 24 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(
            "chat_id must be a Telegram numeric chat ID (e.g. 123456789 or -1001234567890) or @username."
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

fn validate_bridge_url(raw: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err("MTProto bridge_url must be a clean URL.".into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_whitespace) {
        return Err("MTProto bridge_url must be a clean URL.".into());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "MTProto bridge_url must be a valid https:// or loopback http:// URL.".to_owned())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("MTProto bridge_url must not contain credentials (userinfo).".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("MTProto bridge_url must not contain query parameters or fragments.".into());
    }
    let host = parsed.host_str().unwrap_or("");
    let allowed = match parsed.scheme() {
        "https" => !host.is_empty(),
        "http" => matches!(host, "localhost" | "127.0.0.1" | "[::1]"),
        _ => false,
    };
    if !allowed {
        return Err(
            "MTProto bridge_url must use https:// or loopback http://127.0.0.1 / http://localhost / http://[::1]."
                .into(),
        );
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

fn validate_phone(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 32
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b' ' | b'-' | b'(' | b')'))
    {
        return Err("phone_number must be a valid international phone number (e.g. +48123456789).".into());
    }
    Ok(trimmed.to_owned())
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
        || trimmed.len() > 24
        || !trimmed.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("reply_to must be a numeric Telegram message ID.".into());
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

fn encode_allowlist_json(list: &[String]) -> Option<String> {
    if list.is_empty() {
        None
    } else {
        serde_json::to_string(list).ok()
    }
}

// ---------------------------------------------------------------------------
// Account & Draft summaries
// ---------------------------------------------------------------------------

const DRAFT_SELECT_COLS: &str =
    "id, account_id, bot_name, chat_id, recipient_name, body, reply_to, status,
     card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms";

fn read_draft_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboundDraft> {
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

fn load_account_grants(db: &Connection, account_id: &str) -> rusqlite::Result<Vec<BotGrant>> {
    let mut stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, chat_allowlist, updated_ms
         FROM telegram_grants WHERE account_id = ?1 ORDER BY lower(bot_name) ASC",
    )?;
    let rows = stmt
        .query_map([account_id], |row| {
            Ok(BotGrant {
                bot_name: row.get(0)?,
                access: row.get(1)?,
                allow_groups: row.get::<_, i64>(2)? != 0,
                chat_allowlist: parse_allowlist_json(row.get(3)?),
                updated_ms: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn account_summary(
    db: &Connection,
    mgr: &TelegramManager,
    account_id: &str,
) -> rusqlite::Result<Option<AccountSummary>> {
    let row = db
        .query_row(
            "SELECT id, mode, label, bot_user_id, username, phone_number, mtproto_config_json,
                    update_offset, status, enabled, ingest_groups, last_connected_ms, last_poll_ms,
                    last_error, created_ms, updated_ms
             FROM telegram_accounts WHERE id = ?1",
            [account_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, i64>(9)? != 0,
                    row.get::<_, i64>(10)? != 0,
                    row.get::<_, Option<i64>>(11)?,
                    row.get::<_, Option<i64>>(12)?,
                    row.get::<_, Option<String>>(13)?,
                    row.get::<_, i64>(14)?,
                    row.get::<_, i64>(15)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        mode,
        label,
        bot_user_id,
        username,
        phone_number,
        mtproto_json,
        update_offset,
        mut status,
        enabled,
        ingest_groups,
        last_connected_ms,
        last_poll_ms,
        mut last_error,
        created_ms,
        updated_ms,
    )) = row
    else {
        return Ok(None);
    };

    let live = mgr.live_state(&id);
    if let Some(ref live_state) = live {
        if !live_state.status.is_empty() {
            status = live_state.status.clone();
        }
        if live_state.last_error.is_some() || status == "connected" {
            last_error = live_state.last_error.clone();
        }
    }

    let mtproto_cfg: Option<MtprotoConfig> = mtproto_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    let chat_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM telegram_chats WHERE account_id = ?1",
        [&id],
        |row| row.get(0),
    )?;
    let message_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM telegram_messages WHERE account_id = ?1",
        [&id],
        |row| row.get(0),
    )?;
    let grants = load_account_grants(db, &id)?;
    let mut draft_stmt = db.prepare(&format!(
        "SELECT {DRAFT_SELECT_COLS} FROM telegram_drafts
         WHERE account_id = ?1 AND status IN ('pending', 'approved')
         ORDER BY created_ms DESC"
    ))?;
    let pending_drafts = draft_stmt
        .query_map([&id], read_draft_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(Some(AccountSummary {
        id,
        mode,
        label,
        bot_user_id,
        username,
        phone_number,
        status,
        enabled,
        ingest_groups,
        update_offset,
        last_connected_ms,
        last_poll_ms,
        last_error,
        created_ms,
        updated_ms,
        chat_count,
        message_count,
        qr: live.as_ref().and_then(|l| l.qr.clone()),
        qr_expires_ms: live.as_ref().and_then(|l| l.qr_expires_ms),
        mtproto_api_id: mtproto_cfg.as_ref().and_then(|c| c.api_id),
        mtproto_bridge_url: mtproto_cfg.as_ref().and_then(|c| c.bridge_url.clone()),
        mtproto_auth_method: mtproto_cfg.as_ref().map(|c| c.auth_method.clone()),
        mtproto_has_session: mtproto_cfg.as_ref().is_some_and(|c| c.has_session),
        grants,
        pending_drafts,
    }))
}

fn list_account_summaries(
    db: &Connection,
    mgr: &TelegramManager,
) -> rusqlite::Result<Vec<AccountSummary>> {
    let mut stmt = db.prepare("SELECT id FROM telegram_accounts ORDER BY created_ms ASC, id ASC")?;
    let ids = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(summary) = account_summary(db, mgr, &id)? {
            out.push(summary);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Core account lifecycle operations (used by HTTP routes & unit tests)
// ---------------------------------------------------------------------------

pub(crate) async fn connect_bot_api_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<TelegramManager>,
    label: Option<&str>,
    bot_token: &str,
    ingest_groups: bool,
    start_background_poller: bool,
) -> Result<AccountSummary, (StatusCode, String)> {
    let token = validate_bot_token(bot_token).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let identity = mgr
        .bot_api_get_me(&token)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    let label = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_label(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => identity
            .username
            .as_deref()
            .map(|u| format!("@{u}"))
            .unwrap_or_else(|| {
                if identity.first_name.trim().is_empty() {
                    "Telegram Bot".to_owned()
                } else {
                    identity.first_name.trim().to_owned()
                }
            }),
    };
    let id = random_hex_id();
    let vault_key = vault_key_for_account(&id);
    let ts = now();

    save_account_secret(
        history,
        vault,
        &vault_key,
        &AccountSecret::BotApi { token },
    )
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let insert_res = history.db().and_then(|db| {
        db.execute(
            "INSERT INTO telegram_accounts
                (id, mode, label, bot_user_id, username, phone_number, vault_token_key,
                 mtproto_config_json, update_offset, status, enabled, ingest_groups,
                 last_connected_ms, last_poll_ms, last_error, created_ms, updated_ms)
             VALUES (?1, 'bot_api', ?2, ?3, ?4, NULL, ?5, NULL, 0, 'connected', 1, ?6, ?7, NULL, NULL, ?7, ?7)",
            params![
                id,
                label,
                identity.user_id,
                identity.username,
                vault_key,
                if ingest_groups { 1 } else { 0 },
                ts,
            ],
        )
        .map_err(Into::into)
    });
    if insert_res.is_err() {
        let _ = delete_account_secret(history, vault, &vault_key);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save Telegram account.".to_owned(),
        ));
    }
    history.notify_changed();
    if start_background_poller {
        mgr.start_poller(&id, vault.cloned());
    }
    let db = history.db().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.".to_owned(),
        )
    })?;
    account_summary(&db, mgr, &id)
        .ok()
        .flatten()
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Created Telegram account could not be loaded.".to_owned(),
            )
        })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn connect_mtproto_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<TelegramManager>,
    label: Option<&str>,
    phone_number: Option<&str>,
    api_id: Option<i64>,
    api_hash: Option<&str>,
    session_string: Option<&str>,
    auth_method: Option<&str>,
    bridge_url: Option<&str>,
    bridge_token: Option<&str>,
    ingest_groups: bool,
) -> Result<AccountSummary, (StatusCode, String)> {
    let clean_phone = match phone_number.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_phone(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
        None => None,
    };
    let clean_bridge = match bridge_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_bridge_url(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
        None => None,
    };
    if let Some(id) = api_id
        && id <= 0
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Telegram MTProto api_id must be a positive integer.".to_owned(),
        ));
    }
    let clean_api_hash = api_hash
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref h) = clean_api_hash
        && (h.len() < 8 || h.len() > 128 || h.chars().any(char::is_whitespace))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Telegram MTProto api_hash must be a clean non-empty credential string.".to_owned(),
        ));
    }
    let clean_session = session_string
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let clean_method = match auth_method
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if clean_session.is_some() {
            "session"
        } else if clean_phone.is_some() {
            "phone"
        } else {
            "qr"
        })
        .to_ascii_lowercase()
        .as_str()
    {
        "qr" => "qr".to_owned(),
        "phone" => "phone".to_owned(),
        "session" => "session".to_owned(),
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "auth_method must be 'qr', 'phone', or 'session'.".to_owned(),
            ));
        }
    };
    let label = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_label(raw).map_err(|e| (StatusCode::BAD_REQUEST, e))?,
        None => clean_phone
            .clone()
            .unwrap_or_else(|| "Telegram Personal".to_owned()),
    };

    let id = random_hex_id();
    let vault_key = vault_key_for_account(&id);
    let config = MtprotoConfig {
        api_id,
        bridge_url: clean_bridge,
        auth_method: clean_method,
        has_session: clean_session.is_some(),
    };
    let secret = AccountSecret::Mtproto {
        api_hash: clean_api_hash,
        session_string: clean_session,
        bridge_token: bridge_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };

    save_account_secret(history, vault, &vault_key, &secret)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let start = mgr
        .mtproto_start_session(&id, &config, clean_phone.as_deref(), &secret)
        .await;
    let config_json = serde_json::to_string(&config).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not serialize MTProto config.".to_owned(),
        )
    })?;
    let ts = now();
    let connected_ms = (start.status == "connected").then_some(ts);

    let insert_res = history.db().and_then(|db| {
        db.execute(
            "INSERT INTO telegram_accounts
                (id, mode, label, bot_user_id, username, phone_number, vault_token_key,
                 mtproto_config_json, update_offset, status, enabled, ingest_groups,
                 last_connected_ms, last_poll_ms, last_error, created_ms, updated_ms)
             VALUES (?1, 'mtproto', ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, 1, ?9, ?10, NULL, ?11, ?12, ?12)",
            params![
                id,
                label,
                start.user_id,
                start.username,
                clean_phone,
                vault_key,
                config_json,
                start.status,
                if ingest_groups { 1 } else { 0 },
                connected_ms,
                start.last_error,
                ts,
            ],
        )
        .map_err(Into::into)
    });
    if insert_res.is_err() {
        mgr.clear_live_state(&id);
        let _ = delete_account_secret(history, vault, &vault_key);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save Telegram MTProto account.".to_owned(),
        ));
    }
    history.notify_changed();
    let db = history.db().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.".to_owned(),
        )
    })?;
    account_summary(&db, mgr, &id)
        .ok()
        .flatten()
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Created Telegram account could not be loaded.".to_owned(),
            )
        })
}

pub(crate) async fn delete_account(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<TelegramManager>,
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
            "SELECT mode, vault_token_key, mtproto_config_json FROM telegram_accounts WHERE id = ?1",
            [account_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not inspect Telegram account.".to_owned(),
            )
        })?
    };
    let Some((mode, vault_key, mtproto_json)) = existing else {
        return Err((StatusCode::NOT_FOUND, "Telegram account not found.".to_owned()));
    };

    mgr.stop_poller(account_id);
    mgr.clear_live_state(account_id);

    if mode == "mtproto"
        && let Some(ref key) = vault_key
    {
        let bridge_token = load_account_secret(history, vault, key)
            .ok()
            .flatten()
            .and_then(|sec| match sec {
                AccountSecret::Mtproto { bridge_token, .. } => bridge_token,
                AccountSecret::BotApi { .. } => None,
            });
        let config: MtprotoConfig = mtproto_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        mgr.mtproto_logout_remote(account_id, &config, bridge_token.as_deref())
            .await;
    }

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
        db.execute("DELETE FROM telegram_accounts WHERE id = ?1", [account_id])
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not delete Telegram account.".to_owned(),
                )
            })?
            > 0
    };
    history.notify_changed();
    Ok(deleted)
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
    let accounts = match list_account_summaries(&db, &mgr) {
        Ok(list) => list,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load Telegram accounts.",
            );
        }
    };
    let bot_names: Vec<String> = bots::all(&db)
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.name)
        .collect();
    let mtproto_ready = TelegramManager::default_mtproto_bridge_url().is_some();
    Json(AccountsResponse {
        accounts,
        bots: bot_names,
        vault_configured: w.vault.is_some(),
        bot_api_ready: true,
        mtproto_ready,
        mtproto_hint: (!mtproto_ready).then(|| MTPROTO_BRIDGE_HINT.to_owned()),
    })
    .into_response()
}

async fn create_account_http(
    State(w): State<Workspace>,
    Json(body): Json<CreateAccountBody>,
) -> Response {
    let mode = match body.mode.as_deref() {
        Some(raw) => match validate_mode(raw) {
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => "bot_api",
    };
    let ingest_groups = body.ingest_groups.unwrap_or(true);
    let mgr = manager_for(&w.history);
    match mode {
        "bot_api" => {
            let Some(token) = body.bot_token.as_deref() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "bot_token is required when mode is 'bot_api'.",
                );
            };
            match connect_bot_api_account(
                &w.history,
                w.vault.as_ref(),
                &mgr,
                body.label.as_deref(),
                token,
                ingest_groups,
                true,
            )
            .await
            {
                Ok(summary) => (StatusCode::CREATED, Json(summary)).into_response(),
                Err((status, msg)) => json_error(status, msg),
            }
        }
        "mtproto" => {
            match connect_mtproto_account(
                &w.history,
                w.vault.as_ref(),
                &mgr,
                body.label.as_deref(),
                body.phone_number.as_deref(),
                body.api_id,
                body.api_hash.as_deref(),
                body.session_string.as_deref(),
                body.auth_method.as_deref(),
                body.bridge_url.as_deref(),
                body.bridge_token.as_deref(),
                ingest_groups,
            )
            .await
            {
                Ok(summary) => (StatusCode::CREATED, Json(summary)).into_response(),
                Err((status, msg)) => json_error(status, msg),
            }
        }
        _ => unreachable!(),
    }
}

async fn patch_account_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<PatchAccountBody>,
) -> Response {
    let validated_label = match body.label.as_deref() {
        Some(raw) => match validate_label(raw) {
            Ok(v) => Some(v),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };
    let validated_bridge = match body.bridge_url.as_deref() {
        Some(raw) => match validate_bridge_url(raw) {
            Ok(v) => Some(v),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };
    let mgr = manager_for(&w.history);
    let existing: Option<(String, Option<String>, Option<String>, bool)> = {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        db.query_row(
            "SELECT mode, vault_token_key, mtproto_config_json, enabled
             FROM telegram_accounts WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)),
        )
        .optional()
        .unwrap_or(None)
    };
    let Some((mode, vault_key, mtproto_json, prev_enabled)) = existing else {
        return json_error(StatusCode::NOT_FOUND, "Telegram account not found.");
    };

    // Validate all mode-dependent fields before performing any network call or writing secrets.
    let updated_mtproto_json = if let Some(ref new_bridge) = validated_bridge {
        if mode != "mtproto" {
            return json_error(
                StatusCode::BAD_REQUEST,
                "bridge_url can only be updated for mtproto accounts.",
            );
        }
        let mut cfg: MtprotoConfig = mtproto_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        cfg.bridge_url = Some(new_bridge.clone());
        match serde_json::to_string(&cfg) {
            Ok(serialized) => Some(serialized),
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not serialize MTProto config.",
                );
            }
        }
    } else {
        None
    };

    let validated_token = if let Some(ref raw_token) = body.bot_token {
        if mode != "bot_api" {
            return json_error(
                StatusCode::BAD_REQUEST,
                "bot_token can only be rotated for bot_api accounts.",
            );
        }
        match validate_bot_token(raw_token) {
            Ok(v) => Some(v),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        }
    } else {
        None
    };

    let mut rotated_identity: Option<(i64, Option<String>)> = None;
    let mut rotated_vault_key: Option<String> = None;
    if let Some(token) = validated_token {
        let identity = match mgr.bot_api_get_me(&token).await {
            Ok(ident) => ident,
            Err(err) => return json_error(StatusCode::BAD_GATEWAY, err),
        };
        let key = vault_key.unwrap_or_else(|| vault_key_for_account(&id));
        if let Err(err) =
            save_account_secret(&w.history, w.vault.as_ref(), &key, &AccountSecret::BotApi { token })
        {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
        }
        rotated_vault_key = Some(key);
        rotated_identity = Some((identity.user_id, identity.username));
    }

    let ts = now();
    let next_enabled = body.enabled.unwrap_or(prev_enabled);
    {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        let enabled_i = body.enabled.map(|v| if v { 1 } else { 0 });
        let ingest_i = body.ingest_groups.map(|v| if v { 1 } else { 0 });
        let next_status: Option<&str> = match body.enabled {
            Some(false) => Some("disconnected"),
            Some(true) if mode == "bot_api" => Some("connected"),
            _ => None,
        };
        let (rot_uid, rot_user) = match rotated_identity {
            Some((u, n)) => (Some(u), n),
            None => (None, None),
        };
        if db
            .execute(
                "UPDATE telegram_accounts
                 SET label = COALESCE(?2, label),
                     enabled = COALESCE(?3, enabled),
                     ingest_groups = COALESCE(?4, ingest_groups),
                     status = COALESCE(?5, status),
                     bot_user_id = COALESCE(?6, bot_user_id),
                     username = COALESCE(?7, username),
                     mtproto_config_json = COALESCE(?8, mtproto_config_json),
                     vault_token_key = COALESCE(?9, vault_token_key),
                     updated_ms = ?10
                 WHERE id = ?1",
                params![
                    id,
                    validated_label,
                    enabled_i,
                    ingest_i,
                    next_status,
                    rot_uid,
                    rot_user,
                    updated_mtproto_json,
                    rotated_vault_key,
                    ts
                ],
            )
            .is_err()
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update Telegram account.",
            );
        }
    }

    if mode == "bot_api" {
        if !next_enabled {
            mgr.stop_poller(&id);
            mgr.clear_live_state(&id);
        } else if body.enabled == Some(true) || body.bot_token.is_some() {
            mgr.start_poller(&id, w.vault.clone());
        }
    }
    w.history.notify_changed();

    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    match account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "Telegram account not found."),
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
    let row: Option<(String, Option<String>, Option<String>, Option<String>)> = {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        db.query_row(
            "SELECT mode, vault_token_key, mtproto_config_json, phone_number
             FROM telegram_accounts WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .unwrap_or(None)
    };
    let Some((mode, vault_key, mtproto_json, phone)) = row else {
        return json_error(StatusCode::NOT_FOUND, "Telegram account not found.");
    };
    let Some(key) = vault_key else {
        return Json(json!({ "ok": false, "mode": mode, "error": "No stored credentials." }))
            .into_response();
    };
    let secret = match load_account_secret(&w.history, w.vault.as_ref(), &key) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return Json(json!({ "ok": false, "mode": mode, "error": "Credentials missing from secure storage." }))
                .into_response();
        }
        Err(err) => {
            return Json(json!({ "ok": false, "mode": mode, "error": err })).into_response();
        }
    };
    let ts = now();
    match (mode.as_str(), secret) {
        ("bot_api", AccountSecret::BotApi { token }) => match mgr.bot_api_get_me(&token).await {
            Ok(ident) => {
                if let Ok(db) = w.history.db() {
                    let _ = db.execute(
                        "UPDATE telegram_accounts
                         SET bot_user_id = ?2, username = ?3, status = 'connected',
                             last_connected_ms = ?4, last_error = NULL, updated_ms = ?4
                         WHERE id = ?1",
                        params![id, ident.user_id, ident.username, ts],
                    );
                }
                w.history.notify_changed();
                Json(json!({
                    "ok": true,
                    "mode": "bot_api",
                    "bot_user_id": ident.user_id,
                    "username": ident.username,
                    "error": Value::Null,
                }))
                .into_response()
            }
            Err(err) => {
                if let Ok(db) = w.history.db() {
                    let _ = db.execute(
                        "UPDATE telegram_accounts SET status = 'error', last_error = ?2, updated_ms = ?3 WHERE id = ?1",
                        params![id, err, ts],
                    );
                }
                w.history.notify_changed();
                Json(json!({
                    "ok": false,
                    "mode": "bot_api",
                    "error": err,
                }))
                .into_response()
            }
        },
        ("mtproto", sec @ AccountSecret::Mtproto { .. }) => {
            let cfg: MtprotoConfig = mtproto_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let outcome = mgr
                .mtproto_start_session(&id, &cfg, phone.as_deref(), &sec)
                .await;
            let ok = outcome.status == "connected";
            if let Ok(db) = w.history.db() {
                let _ = db.execute(
                    "UPDATE telegram_accounts
                     SET status = ?2,
                         last_error = ?3,
                         bot_user_id = COALESCE(?4, bot_user_id),
                         username = COALESCE(?5, username),
                         last_connected_ms = CASE WHEN ?6 = 1 THEN ?7 ELSE last_connected_ms END,
                         updated_ms = ?7
                     WHERE id = ?1",
                    params![
                        id,
                        outcome.status,
                        outcome.last_error,
                        outcome.user_id,
                        outcome.username,
                        if ok { 1 } else { 0 },
                        ts
                    ],
                );
            }
            w.history.notify_changed();
            Json(json!({
                "ok": ok,
                "mode": "mtproto",
                "status": outcome.status,
                "user_id": outcome.user_id,
                "username": outcome.username,
                "error": outcome.last_error,
            }))
            .into_response()
        }
        _ => Json(json!({ "ok": false, "mode": mode, "error": "Mismatched credentials." }))
            .into_response(),
    }
}

async fn sync_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    match mgr.sync_bot_api_once(&id, w.vault.as_ref(), 0).await {
        Ok(outcome) => Json(json!({
            "ok": true,
            "account_id": id,
            "synced_messages": outcome.synced_messages,
            "update_offset": outcome.update_offset,
        }))
        .into_response(),
        Err(err) => {
            let status = if err.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_GATEWAY
            };
            json_error(status, err)
        }
    }
}

async fn connect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    let row: Option<(String, Option<String>, Option<String>, Option<String>)> = w
        .history
        .db()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT mode, vault_token_key, mtproto_config_json, phone_number
                 FROM telegram_accounts WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()
            .flatten()
        });
    let Some((mode, vault_key, mtproto_json, phone)) = row else {
        return json_error(StatusCode::NOT_FOUND, "Telegram account not found.");
    };
    let ts = now();
    if mode == "bot_api" {
        if let Ok(db) = w.history.db() {
            let _ = db.execute(
                "UPDATE telegram_accounts SET enabled = 1, status = 'connected', last_error = NULL, updated_ms = ?2 WHERE id = ?1",
                params![id, ts],
            );
        }
        mgr.start_poller(&id, w.vault.clone());
    } else if mode == "mtproto" {
        let Some(key) = vault_key else {
            return json_error(
                StatusCode::CONFLICT,
                "Telegram MTProto account has no stored credentials.",
            );
        };
        let secret = match load_account_secret(&w.history, w.vault.as_ref(), &key) {
            Ok(Some(sec @ AccountSecret::Mtproto { .. })) => sec,
            Ok(Some(AccountSecret::BotApi { .. })) => {
                return json_error(
                    StatusCode::CONFLICT,
                    "Stored credentials do not match MTProto account mode.",
                );
            }
            Ok(None) => {
                return json_error(
                    StatusCode::CONFLICT,
                    "Telegram MTProto credentials are missing from secure storage.",
                );
            }
            Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
        };
        let cfg: MtprotoConfig = mtproto_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let outcome = mgr
            .mtproto_start_session(&id, &cfg, phone.as_deref(), &secret)
            .await;
        let connected = outcome.status == "connected";
        if let Ok(db) = w.history.db() {
            let _ = db.execute(
                "UPDATE telegram_accounts
                 SET enabled = 1,
                     status = ?2,
                     last_error = ?3,
                     bot_user_id = COALESCE(?4, bot_user_id),
                     username = COALESCE(?5, username),
                     last_connected_ms = CASE WHEN ?6 = 1 THEN ?7 ELSE last_connected_ms END,
                     updated_ms = ?7
                 WHERE id = ?1",
                params![
                    id,
                    outcome.status,
                    outcome.last_error,
                    outcome.user_id,
                    outcome.username,
                    if connected { 1 } else { 0 },
                    ts
                ],
            );
        }
    } else if let Ok(db) = w.history.db() {
        let _ = db.execute(
            "UPDATE telegram_accounts SET enabled = 1, status = 'pairing', last_error = NULL, updated_ms = ?2 WHERE id = ?1",
            params![id, ts],
        );
    }
    w.history.notify_changed();
    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    match account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "Telegram account not found."),
    }
}

async fn disconnect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    mgr.stop_poller(&id);
    mgr.clear_live_state(&id);
    {
        let Ok(db) = w.history.db() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        };
        let changed = db
            .execute(
                "UPDATE telegram_accounts SET enabled = 0, status = 'disconnected', updated_ms = ?2 WHERE id = ?1",
                params![id, now()],
            )
            .unwrap_or(0);
        if changed == 0 {
            return json_error(StatusCode::NOT_FOUND, "Telegram account not found.");
        }
    }
    w.history.notify_changed();
    let Ok(db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    match account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "Telegram account not found."),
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
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM telegram_accounts WHERE id = ?1)",
            [&id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "Telegram account not found.");
    }
    match load_account_grants(&db, &id) {
        Ok(grants) => Json(json!({ "account_id": id, "grants": grants })).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not load Telegram grants.",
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
    if entries.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "Provide at least one bot grant.");
    }

    let mut normalized = Vec::with_capacity(entries.len());
    for entry in entries {
        let bot_name = entry.bot_name.trim().to_owned();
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
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        };
        normalized.push((bot_name, access, entry.allow_groups, allowlist));
    }

    let Ok(mut db) = w.history.db() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.",
        );
    };
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM telegram_accounts WHERE id = ?1)",
            [&id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "Telegram account not found.");
    }

    let ts = now();
    let Ok(tx) = db.transaction() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not start grant update transaction.",
        );
    };
    for (bot_name, access, allow_groups, allowlist) in normalized {
        if access == "none" {
            if tx
                .execute(
                    "DELETE FROM telegram_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                    params![id, bot_name],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not revoke bot grant.",
                );
            }
        } else {
            let _ = tx.execute(
                "DELETE FROM telegram_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2) AND bot_name != ?2",
                params![id, bot_name],
            );
            let encoded = encode_allowlist_json(&allowlist);
            if tx
                .execute(
                    "INSERT INTO telegram_grants
                        (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(account_id, bot_name) DO UPDATE SET
                        access = excluded.access,
                        allow_groups = excluded.allow_groups,
                        chat_allowlist = excluded.chat_allowlist,
                        updated_ms = excluded.updated_ms",
                    params![id, bot_name, access, if allow_groups { 1 } else { 0 }, encoded, ts],
                )
                .is_err()
            {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not save bot grant.",
                );
            }
        }
    }
    if tx.commit().is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit bot grants.",
        );
    }
    w.history.notify_changed();

    let mgr = manager_for(&w.history);
    match account_summary(&db, &mgr, &id) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "Telegram account not found."),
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
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM telegram_accounts WHERE id = ?1)",
            [&id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "Telegram account not found.");
    }
    let Ok(mut stmt) = db.prepare(
        "SELECT chat_id, chat_type, title, username, is_group, last_message_ms, unread_count
         FROM telegram_chats WHERE account_id = ?1
         ORDER BY COALESCE(last_message_ms, 0) DESC
         LIMIT ?2",
    ) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not query Telegram chats.",
        );
    };
    let chats: Vec<Value> = stmt
        .query_map(params![id, limit as i64], |r| {
            Ok(json!({
                "chat_id": r.get::<_, String>(0)?,
                "chat_type": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "username": r.get::<_, Option<String>>(3)?,
                "is_group": r.get::<_, i64>(4)? != 0,
                "last_message_ms": r.get::<_, Option<i64>>(5)?,
                "unread_count": r.get::<_, i64>(6)?,
            }))
        })
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    Json(json!({ "account_id": id, "chats": chats })).into_response()
}

async fn list_messages_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(query): Query<MessagesQuery>,
) -> Response {
    let chat_id = match validate_chat_id(&query.chat_id) {
        Ok(v) => v,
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
        "SELECT id, sender_id, sender_name, sender_username, from_me, body, media_type, reply_to_message_id, timestamp_ms
         FROM telegram_messages
         WHERE account_id = ?1 AND chat_id = ?2
         ORDER BY timestamp_ms DESC
         LIMIT ?3",
    ) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not query Telegram messages.",
        );
    };
    let mut messages: Vec<Value> = stmt
        .query_map(params![id, chat_id, limit as i64], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "sender_id": r.get::<_, String>(1)?,
                "sender_name": r.get::<_, String>(2)?,
                "sender_username": r.get::<_, Option<String>>(3)?,
                "from_me": r.get::<_, i64>(4)? != 0,
                "body": r.get::<_, String>(5)?,
                "media_type": r.get::<_, Option<String>>(6)?,
                "reply_to_message_id": r.get::<_, Option<String>>(7)?,
                "timestamp_ms": r.get::<_, i64>(8)?,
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
    let account_filter = query
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Ok(mut stmt) = db.prepare(&format!(
        "SELECT {DRAFT_SELECT_COLS} FROM telegram_drafts
         WHERE (?1 IS NULL OR account_id = ?1)
         ORDER BY created_ms DESC LIMIT 100"
    )) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not list Telegram drafts.",
        );
    };
    let drafts: Vec<OutboundDraft> = stmt
        .query_map([account_filter], read_draft_row)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    Json(json!({ "drafts": drafts })).into_response()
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
                "SELECT body FROM telegram_drafts
                 WHERE account_id = ?1 AND chat_id = ?2 AND id != ?3
                   AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
                   AND COALESCE(sent_ms, updated_ms) >= ?4",
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not check Telegram duplicate guard.".to_owned(),
                )
            })?;
        let recent = stmt
            .query_map(params![account_id, chat_id, draft_id, dedup_cutoff], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not query recent Telegram sends.".to_owned(),
                )
            })?;
        for item in recent {
            let prior = item.map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not decode recent Telegram sends.".to_owned(),
                )
            })?;
            if normalize_dedup_body(&prior) == target_norm {
                return Err((
                    StatusCode::CONFLICT,
                    "Duplicate Telegram message blocked: identical text was sent to this chat within the last 10 minutes."
                        .to_owned(),
                ));
            }
        }
    }

    let rate_cutoff = now_ms.saturating_sub(RATE_LIMIT_WINDOW_MS);
    let total_hour: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM telegram_drafts
             WHERE account_id = ?1 AND id != ?2
               AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
               AND COALESCE(sent_ms, updated_ms) >= ?3",
            params![account_id, draft_id, rate_cutoff],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check Telegram hourly rate limit.".to_owned(),
            )
        })?;
    if total_hour >= RATE_LIMIT_TOTAL_PER_HOUR {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "Telegram hourly rate limit exceeded ({RATE_LIMIT_TOTAL_PER_HOUR} messages/hour total)."
            ),
        ));
    }

    let chat_hour: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM telegram_drafts
             WHERE account_id = ?1 AND chat_id = ?2 AND id != ?3
               AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
               AND COALESCE(sent_ms, updated_ms) >= ?4",
            params![account_id, chat_id, draft_id, rate_cutoff],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check Telegram per-chat rate limit.".to_owned(),
            )
        })?;
    if chat_hour >= RATE_LIMIT_PER_CHAT_PER_HOUR {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "Telegram per-chat rate limit exceeded ({RATE_LIMIT_PER_CHAT_PER_HOUR} messages/hour to this chat)."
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
            "SELECT id, bot_name, chat_id FROM telegram_drafts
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
                "UPDATE telegram_drafts
                 SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                 WHERE id = ?1 AND status = 'pending'",
                params![draft_id, reason, now_ms],
            )?;
            let notice = format!(
                "[From SwarmHub] Telegram draft #{draft_id} to {chat_id} was NOT sent: {reason}"
            );
            notify_bot_draft_outcome(db, &bot_name, &notice, now_ms);
            return Ok(());
        }
        match validate_draft_body(raw_edited) {
            Ok(body) => Some(body),
            Err(reason) => {
                db.execute(
                    "UPDATE telegram_drafts
                     SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![draft_id, reason, now_ms],
                )?;
                let notice = format!(
                    "[From SwarmHub] Telegram draft #{draft_id} to {chat_id} was NOT sent: {reason}"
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
            "UPDATE telegram_drafts
             SET status = 'approved', body = ?2, decided_by = 'operator', error = NULL, updated_ms = ?3
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, final_body, now_ms],
        )?;
    } else {
        db.execute(
            "UPDATE telegram_drafts
             SET status = 'approved', decided_by = 'operator', error = NULL, updated_ms = ?2
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, now_ms],
        )?;
    }
    Ok(())
}

pub(crate) fn ready_approved_draft_ids(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT id FROM telegram_drafts
         WHERE status = 'approved' AND error IS NULL
         ORDER BY updated_ms ASC, created_ms ASC",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}

#[allow(clippy::too_many_arguments)]
async fn execute_claimed_draft(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<TelegramManager>,
    draft_id: &str,
    decided_by: &str,
    notify_bot: bool,
    claim_mode: DraftClaimMode,
) -> Result<OutboundDraft, (StatusCode, String)> {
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
                    "Could not open Telegram draft approval transaction.".to_owned(),
                )
            })?;
        let existing = tx
            .query_row(
                &format!("SELECT {DRAFT_SELECT_COLS} FROM telegram_drafts WHERE id = ?1"),
                [draft_id],
                read_draft_row,
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read Telegram draft.".to_owned(),
                )
            })?;
        let Some(existing) = existing else {
            return Err((StatusCode::NOT_FOUND, "Telegram draft not found.".to_owned()));
        };
        match claim_mode {
            DraftClaimMode::Pending => {
                if existing.status != "pending" {
                    return Err((
                        StatusCode::CONFLICT,
                        format!(
                            "Draft is already '{}' and cannot be approved again.",
                            existing.status
                        ),
                    ));
                }
            }
            DraftClaimMode::StagedApproved => {
                if existing.status != "approved" || existing.error.is_some() {
                    return Err((
                        StatusCode::CONFLICT,
                        format!(
                            "Draft is already '{}' and cannot be dispatched again.",
                            existing.status
                        ),
                    ));
                }
            }
        }
        validate_chat_id(&existing.chat_id).map_err(|e| (StatusCode::CONFLICT, e))?;
        let final_body =
            validate_draft_body(&existing.body).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        if let Some(ref reply_to) = existing.reply_to {
            validate_reply_to(reply_to).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        }
        let acct: Option<(Option<i64>, Option<String>, String)> = tx
            .query_row(
                "SELECT bot_user_id, username, label FROM telegram_accounts
                 WHERE id = ?1 AND enabled = 1 AND status = 'connected'",
                [&existing.account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not check Telegram sender account.".to_owned(),
                )
            })?;
        let Some((bot_uid, username, label)) = acct else {
            return Err((
                StatusCode::CONFLICT,
                "Connect and enable the Telegram account before sending.".to_owned(),
            ));
        };
        check_send_guards(
            &tx,
            &existing.account_id,
            &existing.chat_id,
            draft_id,
            &final_body,
            ts,
        )?;
        let is_group = lookup_chat_is_group(&tx, &existing.account_id, &existing.chat_id)
            .unwrap_or(false);
        let claimed = match claim_mode {
            DraftClaimMode::Pending => tx.execute(
                "UPDATE telegram_drafts
                 SET status = 'approved',
                     decided_by = ?2,
                     error = ?3,
                     updated_ms = ?4
                 WHERE id = ?1 AND status = 'pending'",
                params![draft_id, decided_by, UNCONFIRMED_ERROR, ts],
            ),
            DraftClaimMode::StagedApproved => tx.execute(
                "UPDATE telegram_drafts
                 SET decided_by = COALESCE(decided_by, ?2),
                     error = ?3,
                     updated_ms = ?4
                 WHERE id = ?1 AND status = 'approved' AND error IS NULL",
                params![draft_id, decided_by, UNCONFIRMED_ERROR, ts],
            ),
        }
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not mark Telegram draft approved.".to_owned(),
            )
        })?;
        if claimed == 0 {
            return Err((StatusCode::CONFLICT, "Draft was already acted on.".to_owned()));
        }
        if let Some(card_id) = existing.card_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
            let _ = bots::card_life::close_draft_card(&tx, ts, card_id, "answered", None);
        }
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit Telegram draft approval.".to_owned(),
            )
        })?;
        let sender_id = bot_uid.map(|n| n.to_string()).unwrap_or_default();
        let sender_name = username
            .map(|u| format!("@{u}"))
            .unwrap_or(label);
        (existing, sender_id, sender_name, final_body, is_group)
    };
    history.notify_changed();

    match mgr
        .send_message_for_account(
            &draft.account_id,
            vault,
            &draft.chat_id,
            &final_body,
            draft.reply_to.as_deref(),
        )
        .await
    {
        Ok(msg_id) => {
            let done_ms = now();
            let db = history.db().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Message sent, but could not record receipt in history.".to_owned(),
                )
            })?;
            if !matches!(
                db.execute(
                    "UPDATE telegram_drafts
                     SET status = 'sent', provider_msg_id = ?2, sent_ms = ?3, error = NULL, updated_ms = ?3
                     WHERE id = ?1 AND status IN ('approved', 'rejected')",
                    params![draft_id, msg_id, done_ms],
                ),
                Ok(1)
            ) {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "Telegram confirmed message {msg_id}, but the receipt could not be saved. Do not resend."
                    ),
                ));
            }
            let _ = upsert_message_row(
                &db,
                &draft.account_id,
                &IngestMessage {
                    id: msg_id.clone(),
                    chat_id: draft.chat_id.clone(),
                    chat_type: if is_group {
                        "group".into()
                    } else {
                        "private".into()
                    },
                    chat_title: if draft.recipient_name.is_empty() {
                        draft.chat_id.clone()
                    } else {
                        draft.recipient_name.clone()
                    },
                    chat_username: None,
                    is_group,
                    sender_id,
                    sender_name,
                    sender_username: None,
                    from_me: true,
                    body: final_body,
                    media_type: None,
                    reply_to_message_id: draft.reply_to.clone(),
                    timestamp_ms: done_ms,
                    raw_json: None,
                },
                true,
            );
            if notify_bot {
                let target =
                    if draft.recipient_name.is_empty() || draft.recipient_name == draft.chat_id {
                        draft.chat_id.clone()
                    } else {
                        format!("{} ({})", draft.recipient_name, draft.chat_id)
                    };
                let notice = format!(
                    "[From SwarmHub] Telegram draft #{draft_id} sent to {target}. Receipt: {msg_id} (decided_by={decided_by})."
                );
                notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ms);
            }
            history.notify_changed();
            db.query_row(
                &format!("SELECT {DRAFT_SELECT_COLS} FROM telegram_drafts WHERE id = ?1"),
                [draft_id],
                read_draft_row,
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not reload sent Telegram draft.".to_owned(),
                )
            })
        }
        Err(SendError::Unconfirmed(reason)) => {
            if notify_bot && let Ok(db) = history.db() {
                let notice = format!(
                    "[From SwarmHub] Telegram draft #{draft_id} to {} delivery is unconfirmed ({reason}). Check Telegram before resending.",
                    draft.chat_id
                );
                notify_bot_draft_outcome(&db, &draft.bot_name, &notice, now());
                history.notify_changed();
            }
            Err((
                StatusCode::BAD_GATEWAY,
                format!("Delivery unconfirmed ({reason}). Check Telegram before resending."),
            ))
        }
        Err(SendError::NotSent(reason)) => {
            let done_ms = now();
            if let Ok(db) = history.db() {
                if matches!(
                    db.execute(
                        "UPDATE telegram_drafts
                         SET status = 'failed', error = ?2, updated_ms = ?3
                         WHERE id = ?1 AND status IN ('approved', 'rejected')",
                        params![draft_id, reason, done_ms],
                    ),
                    Ok(1)
                ) && notify_bot
                {
                    let notice = format!(
                        "[From SwarmHub] Telegram draft #{draft_id} to {} was NOT sent: {reason}",
                        draft.chat_id
                    );
                    notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ms);
                }
                history.notify_changed();
            }
            Err((StatusCode::BAD_GATEWAY, reason))
        }
    }
}

pub(crate) async fn approve_draft(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<TelegramManager>,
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
    mgr: &Arc<TelegramManager>,
    draft_ids: Vec<String>,
) {
    for draft_id in draft_ids {
        let Some(_guard) = DraftDispatchGuard::acquire(&draft_id) else {
            continue;
        };
        let staged: Option<(String, String)> = history.db().ok().and_then(|db| {
            db.query_row(
                "SELECT bot_name, chat_id FROM telegram_drafts
                 WHERE id = ?1 AND status = 'approved' AND error IS NULL LIMIT 1",
                [&draft_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()
        });
        let Some((bot_name, chat_id)) = staged else {
            continue;
        };
        if let Err((_status, reason)) = execute_claimed_draft(
            history,
            vault.as_ref(),
            mgr,
            &draft_id,
            "operator",
            true,
            DraftClaimMode::StagedApproved,
        )
        .await
            && let Ok(db) = history.db()
        {
            let ts = now();
            if matches!(
                db.execute(
                    "UPDATE telegram_drafts
                     SET status = 'failed', decided_by = COALESCE(decided_by, 'operator'), error = ?2, updated_ms = ?3
                     WHERE id = ?1 AND status = 'approved' AND error IS NULL",
                    params![draft_id, reason, ts],
                ),
                Ok(1)
            ) {
                let notice = format!(
                    "[From SwarmHub] Telegram draft #{draft_id} to {chat_id} was NOT sent: {reason}"
                );
                notify_bot_draft_outcome(&db, &bot_name, &notice, ts);
                history.notify_changed();
            }
        }
    }
}

pub(crate) fn reject_draft(
    history: &History,
    draft_id: &str,
    reason: Option<&str>,
    dismiss_approved: bool,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let ts = now();
    let db = history.db().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.".to_owned(),
        )
    })?;
    let existing = db
        .query_row(
            "SELECT status, card_id FROM telegram_drafts WHERE id = ?1",
            [draft_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read Telegram draft.".to_owned(),
            )
        })?;
    let Some((status, card_id)) = existing else {
        return Err((StatusCode::NOT_FOUND, "Telegram draft not found.".to_owned()));
    };
    let expected = if dismiss_approved { "approved" } else { "pending" };
    if status != expected {
        return Err((
            StatusCode::CONFLICT,
            format!("Draft is already '{status}' and cannot be rejected."),
        ));
    }
    let clean_reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(240).collect::<String>());
    let changed = db
        .execute(
            "UPDATE telegram_drafts
             SET status = 'rejected',
                 decided_by = COALESCE(decided_by, 'operator'),
                 error = CASE WHEN status = 'approved' THEN error ELSE ?2 END,
                 updated_ms = ?3
             WHERE id = ?1 AND status = ?4",
            params![draft_id, clean_reason, ts, expected],
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reject Telegram draft.".to_owned(),
            )
        })?;
    if changed == 0 {
        return Err((StatusCode::CONFLICT, "Draft was already acted on.".to_owned()));
    }
    if let Some(cid) = card_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
        let note = clean_reason.as_deref().unwrap_or("Rejected by operator");
        let _ = bots::card_life::close_draft_card(&db, ts, cid, "withdrawn", Some(note));
    }
    history.notify_changed();
    db.query_row(
        &format!("SELECT {DRAFT_SELECT_COLS} FROM telegram_drafts WHERE id = ?1"),
        [draft_id],
        read_draft_row,
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload rejected Telegram draft.".to_owned(),
        )
    })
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
    let body = body.map(|Json(b)| b).unwrap_or_default();
    match reject_draft(&w.history, &id, body.reason.as_deref(), body.dismiss_approved) {
        Ok(draft) => Json(draft).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

// ---------------------------------------------------------------------------
// Bot-callable execution (MCP tools + CLI)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum RequiredCapability {
    Read,
    Draft,
    DirectSend,
}

#[derive(Clone, Debug)]
struct ResolvedGrant {
    account_id: String,
    account_label: String,
    account_username: Option<String>,
    account_phone: Option<String>,
    access: String,
    allow_groups: bool,
    chat_allowlist: Vec<String>,
}

impl ResolvedGrant {
    fn permits_chat(&self, chat_id: &str, username: Option<&str>) -> bool {
        if self.chat_allowlist.is_empty() {
            return true;
        }
        let norm_uname = username
            .map(str::trim)
            .map(|u| u.trim_start_matches('@'))
            .filter(|u| !u.is_empty());
        self.chat_allowlist.iter().any(|allowed| {
            allowed.eq_ignore_ascii_case(chat_id)
                || norm_uname.is_some_and(|u| {
                    allowed
                        .strip_prefix('@')
                        .is_some_and(|a| a.eq_ignore_ascii_case(u))
                })
        })
    }

    fn permits_chat_target(&self, db: &Connection, target: &str) -> bool {
        if self.chat_allowlist.is_empty() {
            return true;
        }
        if self.permits_chat(target, None) {
            return true;
        }
        if let Some((synced_id, synced_username)) =
            resolve_synced_chat(db, &self.account_id, target)
        {
            return self.permits_chat(&synced_id, synced_username.as_deref());
        }
        false
    }
}

fn resolve_bot_grant(
    db: &Connection,
    bot: &bots::Bot,
    requested_account: Option<&str>,
    capability: RequiredCapability,
) -> Result<ResolvedGrant, String> {
    let mut stmt = db
        .prepare(
            "SELECT a.id, a.label, a.username, a.phone_number, g.access, g.allow_groups, g.chat_allowlist
             FROM telegram_grants g
             JOIN telegram_accounts a ON a.id = g.account_id
             WHERE a.enabled = 1 AND a.status = 'connected'
               AND (lower(g.bot_name) = lower(?1) OR lower(g.bot_name) = lower(?2))
               AND g.access != 'none'
             ORDER BY a.created_ms ASC, a.id ASC",
        )
        .map_err(|_| "Could not check Telegram permissions.".to_owned())?;
    let granted: Vec<ResolvedGrant> = stmt
        .query_map(params![bot.name, bot.id], |row| {
            Ok(ResolvedGrant {
                account_id: row.get(0)?,
                account_label: row.get(1)?,
                account_username: row.get(2)?,
                account_phone: row.get(3)?,
                access: row.get(4)?,
                allow_groups: row.get::<_, i64>(5)? != 0,
                chat_allowlist: parse_allowlist_json(row.get(6)?),
            })
        })
        .map_err(|_| "Could not read Telegram grants.".to_owned())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Could not decode Telegram grants.".to_owned())?;

    let selected = if let Some(raw_id) = requested_account.map(str::trim).filter(|s| !s.is_empty()) {
        let stripped = raw_id.strip_prefix('@').unwrap_or(raw_id);
        let mut matches = granted.into_iter().filter(|g| {
            g.account_id == raw_id
                || g.account_label.eq_ignore_ascii_case(raw_id)
                || g.account_username
                    .as_deref()
                    .is_some_and(|u| u.eq_ignore_ascii_case(stripped))
        });
        let first = matches.next();
        if matches.next().is_some() {
            return Err("Ambiguous Telegram account. Specify a unique account ID.".into());
        }
        first.ok_or_else(|| {
            format!(
                "Permission denied: bot '{}' does not have Telegram access to account '{}'.",
                bot.name, raw_id
            )
        })?
    } else {
        match granted.len() {
            0 => {
                return Err(format!(
                    "Permission denied: bot '{}' has no granted Telegram account. Ask the operator to grant access in Integrations.",
                    bot.name
                ));
            }
            1 => granted.into_iter().next().unwrap(),
            _ => {
                let choices = granted
                    .iter()
                    .map(|g| format!("{} ({})", g.account_id, g.account_label))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "Multiple Telegram accounts are granted ({choices}). Specify `account_id`."
                ));
            }
        }
    };

    match capability {
        RequiredCapability::Read => {
            if !access_allows_read(&selected.access) {
                return Err(format!(
                    "Permission denied: bot '{}' has '{}' access on Telegram account '{}' (requires 'read_only', 'read_draft', or 'read_send' to read chats).",
                    bot.name, selected.access, selected.account_label
                ));
            }
        }
        RequiredCapability::Draft => {
            if !access_allows_draft(&selected.access) {
                return Err(format!(
                    "Permission denied: bot '{}' has '{}' access on Telegram account '{}' (requires 'read_draft', 'read_send', or 'send_only' to create drafts).",
                    bot.name, selected.access, selected.account_label
                ));
            }
        }
        RequiredCapability::DirectSend => {
            if !access_allows_direct_send(&selected.access) {
                return Err(format!(
                    "Permission denied: bot '{}' has '{}' access on Telegram account '{}' (requires 'read_send' or 'send_only' to send directly; use telegram_draft for human-reviewed drafts).",
                    bot.name, selected.access, selected.account_label
                ));
            }
        }
    }
    Ok(selected)
}

fn resolve_synced_chat(
    db: &Connection,
    account_id: &str,
    target: &str,
) -> Option<(String, Option<String>)> {
    if let Some(uname) = target.strip_prefix('@') {
        db.query_row(
            "SELECT chat_id, username FROM telegram_chats
             WHERE account_id = ?1
               AND (chat_id = ?2 OR ltrim(lower(COALESCE(username, '')), '@') = lower(?3))
             ORDER BY is_group DESC
             LIMIT 1",
            params![account_id, target, uname],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    } else {
        db.query_row(
            "SELECT chat_id, username FROM telegram_chats
             WHERE account_id = ?1 AND chat_id = ?2
             LIMIT 1",
            params![account_id, target],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    }
}

fn lookup_chat_is_group(db: &Connection, account_id: &str, chat_id: &str) -> Option<bool> {
    if chat_id.starts_with('-') {
        return Some(true);
    }
    if let Some(uname) = chat_id.strip_prefix('@') {
        return db
            .query_row(
                "SELECT is_group FROM telegram_chats
                 WHERE account_id = ?1
                   AND (chat_id = ?2 OR ltrim(lower(COALESCE(username, '')), '@') = lower(?3))
                 ORDER BY is_group DESC
                 LIMIT 1",
                params![account_id, chat_id, uname],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
            .map(|v| v != 0);
    }
    db.query_row(
        "SELECT is_group FROM telegram_chats WHERE account_id = ?1 AND chat_id = ?2",
        params![account_id, chat_id],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .map(|v| v != 0)
}

/// Returns true if `chat_id` is a known group/channel OR an unresolved `@username`
/// (since Telegram accepts `@username` for public groups/channels, unresolved handles
/// must fail closed when `allow_groups == false`).
fn chat_is_group(db: &Connection, account_id: &str, chat_id: &str) -> bool {
    match lookup_chat_is_group(db, account_id, chat_id) {
        Some(is_group) => is_group,
        None => chat_id.starts_with('@'),
    }
}

fn append_allowlist_sql(
    grant: &ResolvedGrant,
    chat_id_col: &str,
    username_col: &str,
    sql_params: &mut Vec<rusqlite::types::Value>,
) -> String {
    if grant.chat_allowlist.is_empty() {
        return String::new();
    }
    let mut id_placeholders = Vec::with_capacity(grant.chat_allowlist.len());
    let mut uname_placeholders = Vec::new();
    for allowed in &grant.chat_allowlist {
        let idx = sql_params.len() + 1;
        sql_params.push(rusqlite::types::Value::Text(allowed.to_ascii_lowercase()));
        id_placeholders.push(format!("?{idx}"));
        if let Some(uname) = allowed.strip_prefix('@') {
            let uidx = sql_params.len() + 1;
            sql_params.push(rusqlite::types::Value::Text(uname.to_ascii_lowercase()));
            uname_placeholders.push(format!("?{uidx}"));
        }
    }
    if uname_placeholders.is_empty() {
        format!(
            " AND lower({chat_id_col}) IN ({})",
            id_placeholders.join(", ")
        )
    } else {
        format!(
            " AND (lower({chat_id_col}) IN ({}) OR ltrim(lower(COALESCE({username_col}, '')), '@') IN ({}))",
            id_placeholders.join(", "),
            uname_placeholders.join(", ")
        )
    }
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

struct SearchHit {
    id: String,
    chat_id: String,
    chat_username: Option<String>,
    chat_title: String,
    is_group: bool,
    sender_id: String,
    sender_name: String,
    from_me: bool,
    body: String,
    media_type: Option<String>,
    timestamp_ms: i64,
}

impl SearchHit {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            chat_id: row.get(1)?,
            chat_title: row.get(2)?,
            is_group: row.get::<_, i64>(3)? != 0,
            sender_id: row.get(4)?,
            sender_name: row.get(5)?,
            from_me: row.get::<_, i64>(6)? != 0,
            body: row.get(7)?,
            media_type: row.get(8)?,
            timestamp_ms: row.get(9)?,
            chat_username: row.get(10)?,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "chat_id": self.chat_id,
            "chat_title": self.chat_title,
            "is_group": self.is_group,
            "sender_id": self.sender_id,
            "sender_name": self.sender_name,
            "from_me": self.from_me,
            "body": self.body,
            "media_type": self.media_type,
            "timestamp_ms": self.timestamp_ms,
        })
    }
}

fn search_telegram_messages(
    db: &Connection,
    grant: &ResolvedGrant,
    chat_filter: Option<&str>,
    raw_query: &str,
    fts_query: &str,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let allow_groups_i: i64 = if grant.allow_groups { 1 } else { 0 };
    let resolved_chat_filter = chat_filter.map(|cf| {
        resolve_synced_chat(db, &grant.account_id, cf)
            .map(|(cid, _)| cid)
            .unwrap_or_else(|| cf.to_owned())
    });
    let mut hits_by_key: HashMap<(String, String), SearchHit> = HashMap::new();

    // 1. FTS5 search over message body and sender_name (push chat_allowlist into SQL)
    {
        let mut sql_params: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Text(fts_query.to_owned()),
            rusqlite::types::Value::Text(grant.account_id.clone()),
            match resolved_chat_filter.as_ref() {
                Some(cf) => rusqlite::types::Value::Text(cf.clone()),
                None => rusqlite::types::Value::Null,
            },
            rusqlite::types::Value::Integer(allow_groups_i),
        ];
        let allowlist_clause =
            append_allowlist_sql(grant, "m.chat_id", "c.username", &mut sql_params);
        let limit_idx = sql_params.len() + 1;
        sql_params.push(rusqlite::types::Value::Integer(limit as i64));
        let sql = format!(
            "SELECT m.id, m.chat_id, COALESCE(c.title, m.chat_id), COALESCE(c.is_group, 0),
                    m.sender_id, m.sender_name, m.from_me, m.body, m.media_type, m.timestamp_ms,
                    c.username
             FROM telegram_messages_fts f
             JOIN telegram_messages m ON m.rowid = f.rowid
             LEFT JOIN telegram_chats c ON c.account_id = m.account_id AND c.chat_id = m.chat_id
             WHERE telegram_messages_fts MATCH ?1
               AND m.account_id = ?2
               AND (?3 IS NULL OR m.chat_id = ?3)
               AND (?4 = 1 OR (COALESCE(c.is_group, 0) = 0 AND m.chat_id NOT LIKE '-%'))
               {allowlist_clause}
             ORDER BY m.timestamp_ms DESC
             LIMIT ?{limit_idx}"
        );
        let mut stmt = db
            .prepare(&sql)
            .map_err(|e| format!("Could not prepare Telegram search: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(sql_params), SearchHit::from_row)
            .map_err(|e| format!("Telegram search failed: {e}"))?;
        for row in rows {
            let hit = row.map_err(|e| format!("Could not decode Telegram search results: {e}"))?;
            if grant.permits_chat(&hit.chat_id, hit.chat_username.as_deref()) {
                hits_by_key
                    .entry((hit.chat_id.clone(), hit.id.clone()))
                    .or_insert(hit);
            }
        }
    }

    // 2. Match accessible chats by title/username
    let query_tokens: Vec<String> = raw_query
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if !query_tokens.is_empty() {
        let mut chat_stmt = db
            .prepare(
                "SELECT chat_id, title, COALESCE(username, '')
                 FROM telegram_chats
                 WHERE account_id = ?1
                   AND (?2 IS NULL OR chat_id = ?2)
                   AND (?3 = 1 OR (is_group = 0 AND chat_id NOT LIKE '-%'))
                 ORDER BY COALESCE(last_message_ms, 0) DESC",
            )
            .map_err(|e| format!("Could not prepare Telegram chat search: {e}"))?;
        let matched_chat_ids: Vec<String> = chat_stmt
            .query_map(
                params![
                    grant.account_id,
                    resolved_chat_filter.as_deref(),
                    allow_groups_i
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .map_err(|e| format!("Telegram chat search failed: {e}"))?
            .flatten()
            .filter(|(cid, title, uname)| {
                grant.permits_chat(cid, (!uname.is_empty()).then_some(uname.as_str())) && {
                    let hay = format!("{} @{}", title.to_lowercase(), uname.to_lowercase());
                    query_tokens.iter().all(|tok| hay.contains(tok.as_str()))
                }
            })
            .map(|(cid, _, _)| cid)
            .take(50)
            .collect();

        if !matched_chat_ids.is_empty() {
            let placeholders = (0..matched_chat_ids.len())
                .map(|idx| format!("?{}", idx + 3))
                .collect::<Vec<_>>()
                .join(", ");
            let limit_param = matched_chat_ids.len() + 3;
            let sql = format!(
                "SELECT m.id, m.chat_id, COALESCE(c.title, m.chat_id), COALESCE(c.is_group, 0),
                        m.sender_id, m.sender_name, m.from_me, m.body, m.media_type, m.timestamp_ms,
                        c.username
                 FROM telegram_messages m
                 LEFT JOIN telegram_chats c ON c.account_id = m.account_id AND c.chat_id = m.chat_id
                 WHERE m.account_id = ?1
                   AND (?2 = 1 OR (COALESCE(c.is_group, 0) = 0 AND m.chat_id NOT LIKE '-%'))
                   AND m.chat_id IN ({placeholders})
                 ORDER BY m.timestamp_ms DESC
                 LIMIT ?{limit_param}"
            );
            let mut sql_params: Vec<rusqlite::types::Value> =
                Vec::with_capacity(matched_chat_ids.len() + 3);
            sql_params.push(rusqlite::types::Value::Text(grant.account_id.clone()));
            sql_params.push(rusqlite::types::Value::Integer(allow_groups_i));
            for cid in &matched_chat_ids {
                sql_params.push(rusqlite::types::Value::Text(cid.clone()));
            }
            sql_params.push(rusqlite::types::Value::Integer(limit as i64));
            let mut stmt = db
                .prepare(&sql)
                .map_err(|e| format!("Could not prepare Telegram chat-title query: {e}"))?;
            let rows = stmt
                .query_map(params_from_iter(sql_params), SearchHit::from_row)
                .map_err(|e| format!("Telegram chat-title query failed: {e}"))?;
            for row in rows {
                let hit = row.map_err(|e| format!("Could not decode Telegram results: {e}"))?;
                hits_by_key
                    .entry((hit.chat_id.clone(), hit.id.clone()))
                    .or_insert(hit);
            }
        }
    }

    let mut merged: Vec<SearchHit> = hits_by_key.into_values().collect();
    merged.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| b.id.cmp(&a.id))
            .then_with(|| b.chat_id.cmp(&a.chat_id))
    });
    merged.truncate(limit);
    Ok(merged.iter().map(SearchHit::to_json).collect())
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_telegram_draft_card_markdown(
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
    if let Some(msg_id) = reply_to {
        out.push_str(&format!("Telegram draft (replying to message {msg_id}):\n\n"));
    }
    out.push_str(&format!("{fence}draft\nchannel: Telegram\n"));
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
                     VALUES (?1, ?2, ?3, ?4, ?5, 'reply', 'received', ?6, 'telegram_draft', ?7)
                     RETURNING id",
                    params![key, core_id, address, created_ms, agent, card_text, ts],
                    |r| r.get(0),
                )
                .map_err(|_| "Could not post Telegram draft card to bot chat.".to_owned())?;
            (key, reply_id)
        } else {
            let fallback_key = launch_key
                .or(bot.noted_launch.as_deref())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("tg-draft-{draft_id}"));
            let reply_id: i64 = tx
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     VALUES (NULL, 'telegram', ?1, ?2, ?3, 'reply', 'received', ?4, 'telegram_draft', ?2)
                     RETURNING id",
                    params![bot.id, ts, bot.agent_name, card_text],
                    |r| r.get(0),
                )
                .map_err(|_| "Could not post Telegram draft card to bot chat.".to_owned())?;
            (fallback_key, reply_id)
        };

    bots::card_life::record_draft_for_reply(tx, bot, &resolved_key, reply_id, card_text, ts)
        .map_err(|_| "Could not record Telegram draft approval card.".to_owned())?
        .ok_or_else(|| "Could not parse Telegram draft approval card.".to_owned())
}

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
                    "Helpers cannot access Telegram tools directly. Report back to your parent bot."
                        .into(),
                );
            }
            bots::Who::Nobody => {
                return Err("This terminal is not registered to a SwarmHub bot.".into());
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
    mgr: &Arc<TelegramManager>,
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
            let allowlist_clause =
                append_allowlist_sql(&grant, "chat_id", "username", &mut sql_params);
            let limit_idx = sql_params.len() + 1;
            sql_params.push(rusqlite::types::Value::Integer(limit as i64));
            let sql = format!(
                "SELECT chat_id, chat_type, title, username, is_group, last_message_ms, unread_count
                 FROM telegram_chats
                 WHERE account_id = ?1
                   AND (?2 = 1 OR (is_group = 0 AND chat_id NOT LIKE '-%'))
                   {allowlist_clause}
                 ORDER BY COALESCE(last_message_ms, 0) DESC
                 LIMIT ?{limit_idx}"
            );
            let mut stmt = db
                .prepare(&sql)
                .map_err(|_| "Could not query Telegram chats.".to_owned())?;
            let rows: Vec<Value> = stmt
                .query_map(params_from_iter(sql_params), |row| {
                    let cid: String = row.get(0)?;
                    let username: Option<String> = row.get(3)?;
                    Ok((
                        cid.clone(),
                        username.clone(),
                        json!({
                            "chat_id": cid,
                            "chat_type": row.get::<_, String>(1)?,
                            "title": row.get::<_, String>(2)?,
                            "username": username,
                            "is_group": row.get::<_, i64>(4)? != 0,
                            "last_message_ms": row.get::<_, Option<i64>>(5)?,
                            "unread_count": row.get::<_, i64>(6)?,
                        }),
                    ))
                })
                .map_err(|_| "Could not list Telegram chats.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode Telegram chats.".to_owned())?
                .into_iter()
                .filter(|(cid, uname, _)| grant.permits_chat(cid, uname.as_deref()))
                .take(limit)
                .map(|(_, _, val)| val)
                .collect();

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
                if !grant.permits_chat_target(&db, cid) {
                    return Err(format!(
                        "Permission denied: chat '{cid}' is not in this bot's Telegram chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&db, &grant.account_id, cid) {
                    return Err(
                        "Permission denied: group chat access is disabled for this bot.".into(),
                    );
                }
            }
            let hits = search_telegram_messages(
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
            if !grant.permits_chat_target(&db, &chat_id) {
                return Err(format!(
                    "Permission denied: chat '{chat_id}' is not in this bot's Telegram chat allowlist."
                ));
            }
            if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_id) {
                return Err("Permission denied: group chat access is disabled for this bot.".into());
            }
            let query_chat_id = resolve_synced_chat(&db, &grant.account_id, &chat_id)
                .map(|(cid, _)| cid)
                .unwrap_or_else(|| chat_id.clone());
            let chat_title: String = db
                .query_row(
                    "SELECT title FROM telegram_chats WHERE account_id = ?1 AND chat_id = ?2",
                    params![grant.account_id, query_chat_id],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or_else(|| chat_id.clone());

            let mut stmt = db
                .prepare(
                    "SELECT id, sender_id, sender_name, sender_username, from_me, body, media_type, reply_to_message_id, timestamp_ms
                     FROM telegram_messages
                     WHERE account_id = ?1 AND chat_id = ?2
                     ORDER BY timestamp_ms DESC
                     LIMIT ?3",
                )
                .map_err(|_| "Could not read Telegram messages.".to_owned())?;
            let mut messages: Vec<Value> = stmt
                .query_map(params![grant.account_id, query_chat_id, limit as i64], |row| {
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "sender_id": row.get::<_, String>(1)?,
                        "sender_name": row.get::<_, String>(2)?,
                        "sender_username": row.get::<_, Option<String>>(3)?,
                        "from_me": row.get::<_, i64>(4)? != 0,
                        "body": row.get::<_, String>(5)?,
                        "media_type": row.get::<_, Option<String>>(6)?,
                        "reply_to_message_id": row.get::<_, Option<String>>(7)?,
                        "timestamp_ms": row.get::<_, i64>(8)?,
                    }))
                })
                .map_err(|_| "Could not query Telegram messages.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode Telegram messages.".to_owned())?;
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
                    .map_err(|_| "Could not start Telegram draft transaction.".to_owned())?;
                let grant =
                    resolve_bot_grant(&tx, bot, account_id.as_deref(), RequiredCapability::Draft)?;
                if !grant.permits_chat_target(&tx, &chat_id) {
                    return Err(format!(
                        "Permission denied: chat '{chat_id}' is not in this bot's Telegram chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_id) {
                    return Err(
                        "Permission denied: group chat drafting is disabled for this bot.".into(),
                    );
                }
                let lookup_cid = resolve_synced_chat(&tx, &grant.account_id, &chat_id)
                    .map(|(cid, _)| cid)
                    .unwrap_or_else(|| chat_id.clone());
                let recipient = tx
                    .query_row(
                        "SELECT title FROM telegram_chats WHERE account_id = ?1 AND chat_id = ?2",
                        params![grant.account_id, lookup_cid],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "Could not resolve Telegram chat.".to_owned())?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        recipient_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| chat_id.clone());

                let from_label = grant
                    .account_username
                    .as_deref()
                    .map(|u| format!("@{u}"))
                    .or_else(|| grant.account_phone.clone())
                    .unwrap_or_else(|| grant.account_label.clone());
                let card_text = format_telegram_draft_card_markdown(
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
                    "INSERT INTO telegram_drafts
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
                .map_err(|_| "Could not store Telegram draft.".to_owned())?;
                tx.commit()
                    .map_err(|_| "Could not commit Telegram draft.".to_owned())?;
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
                "note": "Draft approval card posted in chat. Click 'Send it' to deliver via Telegram.",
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
                    .map_err(|_| "Could not start Telegram send transaction.".to_owned())?;
                let grant = resolve_bot_grant(
                    &tx,
                    bot,
                    account_id.as_deref(),
                    RequiredCapability::DirectSend,
                )?;
                if !grant.permits_chat_target(&tx, &chat_id) {
                    return Err(format!(
                        "Permission denied: chat '{chat_id}' is not in this bot's Telegram chat allowlist."
                    ));
                }
                if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_id) {
                    return Err(
                        "Permission denied: group chat sending is disabled for this bot.".into(),
                    );
                }
                let lookup_cid = resolve_synced_chat(&tx, &grant.account_id, &chat_id)
                    .map(|(cid, _)| cid)
                    .unwrap_or_else(|| chat_id.clone());
                let recipient = tx
                    .query_row(
                        "SELECT title FROM telegram_chats WHERE account_id = ?1 AND chat_id = ?2",
                        params![grant.account_id, lookup_cid],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "Could not resolve Telegram chat.".to_owned())?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        recipient_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| chat_id.clone());

                tx.execute(
                    "INSERT INTO telegram_drafts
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
                .map_err(|_| "Could not store Telegram send audit record.".to_owned())?;
                tx.commit()
                    .map_err(|_| "Could not commit Telegram send audit record.".to_owned())?;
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
                            "UPDATE telegram_drafts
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

/// JSON-RPC MCP tool definitions for Telegram.
pub(crate) fn mcp_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "telegram_chats",
            "description": "List recent Telegram chats accessible to this bot (enforces per-bot access grants, group permissions, and chat allowlists).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional Telegram account ID, label, or @username when multiple accounts are granted." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of recent chats to return (default 20, max 50)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "telegram_search",
            "description": "Search Telegram messages in chats accessible to this bot by message body, sender name, or chat title.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search terms to match against message body, sender name, or chat title." },
                    "account_id": { "type": "string", "description": "Optional Telegram account ID, label, or @username." },
                    "chat_id": { "type": "string", "description": "Optional Telegram chat_id to scope the search to one conversation." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Maximum matching messages to return (default 15, max 30)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "telegram_read",
            "description": "Read recent messages in a specific Telegram chat_id (chronological order, bounded limit <= 50).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_id": { "type": "string", "description": "Telegram numeric chat_id (e.g. 123456789 or -1001234567890) or @username." },
                    "account_id": { "type": "string", "description": "Optional Telegram account ID, label, or @username." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum messages to read (default 25, max 50)." }
                },
                "required": ["chat_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "telegram_draft",
            "description": "Create an outbound plain-text Telegram draft linked to an actionable review card in this bot's chat. Requires 'read_draft', 'read_send', or 'send_only' access.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_id": { "type": "string", "description": "Destination Telegram chat_id or @username." },
                    "body": { "type": "string", "description": "Exact plain-text message body to draft." },
                    "recipient_name": { "type": "string", "description": "Optional human-readable recipient or group title." },
                    "reply_to": { "type": "string", "description": "Optional Telegram numeric message_id to reply to." },
                    "account_id": { "type": "string", "description": "Optional Telegram account ID, label, or @username." }
                },
                "required": ["chat_id", "body"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "telegram_send",
            "description": "Send a plain-text message directly via a connected Telegram account granted 'read_send' or 'send_only' to this bot (rate-limited, deduplicated, and audited). Bots with only 'read_draft' must use telegram_draft instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_id": { "type": "string", "description": "Destination Telegram chat_id or @username." },
                    "body": { "type": "string", "description": "Exact plain-text message body to send." },
                    "recipient_name": { "type": "string", "description": "Optional human-readable recipient or group title." },
                    "reply_to": { "type": "string", "description": "Optional Telegram numeric message_id to reply to." },
                    "account_id": { "type": "string", "description": "Optional Telegram account ID, label, or @username." }
                },
                "required": ["chat_id", "body"],
                "additionalProperties": false
            }
        }),
    ]
}

// ---------------------------------------------------------------------------
// CLI: `swarmhub-herdr telegram chats|search|read|draft|send`
// ---------------------------------------------------------------------------

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let command = parse_cli(&args)?;
    let said = road::ask(
        Action::Bot(bots::cli::Ask::Telegram { command }),
        std::time::Duration::from_secs(60),
    )
    .map_err(bots::cli::worded)?;
    println!("{}", said.text);
    Ok(())
}

pub(crate) fn parse_cli(args: &[String]) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(CLI_USAGE.into());
    };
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
                        account_id = Some(
                            rest.get(i)
                                .ok_or("Missing value after --account.")?
                                .clone(),
                        );
                    }
                    "--limit" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --limit.")?;
                        limit = Some(
                            v.parse::<usize>()
                                .map_err(|_| "--limit must be a positive integer.")?,
                        );
                    }
                    other => return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}")),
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
                        account_id = Some(
                            rest.get(i)
                                .ok_or("Missing value after --account.")?
                                .clone(),
                        );
                    }
                    "--chat" => {
                        i += 1;
                        chat_id = Some(rest.get(i).ok_or("Missing value after --chat.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --limit.")?;
                        limit = Some(
                            v.parse::<usize>()
                                .map_err(|_| "--limit must be a positive integer.")?,
                        );
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            let query = positional.join(" ").trim().to_owned();
            if query.is_empty() {
                return Err(format!("Provide a search query.\n{CLI_USAGE}"));
            }
            Ok(Command::Search {
                account_id,
                query,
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
                        account_id = Some(
                            rest.get(i)
                                .ok_or("Missing value after --account.")?
                                .clone(),
                        );
                    }
                    "--limit" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --limit.")?;
                        limit = Some(
                            v.parse::<usize>()
                                .map_err(|_| "--limit must be a positive integer.")?,
                        );
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            let Some(chat_id) = positional.into_iter().next() else {
                return Err(format!("Provide CHAT_ID.\n{CLI_USAGE}"));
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
                        account_id = Some(
                            rest.get(i)
                                .ok_or("Missing value after --account.")?
                                .clone(),
                        );
                    }
                    "--recipient" => {
                        i += 1;
                        recipient_name = Some(
                            rest.get(i)
                                .ok_or("Missing value after --recipient.")?
                                .clone(),
                        );
                    }
                    "--reply-to" => {
                        i += 1;
                        reply_to = Some(
                            rest.get(i)
                                .ok_or("Missing value after --reply-to.")?
                                .clone(),
                        );
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            if positional.len() < 2 {
                return Err(format!("Provide CHAT_ID and BODY.\n{CLI_USAGE}"));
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
        _ => Err(CLI_USAGE.into()),
    }
}

// ---------------------------------------------------------------------------
// Jarvis `bot_rights_show` / `bot_rights_set` integration
// ---------------------------------------------------------------------------

pub(crate) fn list_rights(
    db: &Connection,
    bot_filter: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id, mode, label, username, phone_number, status, enabled, ingest_groups
         FROM telegram_accounts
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
         FROM telegram_grants
         WHERE account_id = ?1
         ORDER BY lower(bot_name) ASC",
    )?;
    let mut out = Vec::with_capacity(accounts.len());
    for (id, mode, label, username, phone_number, status, enabled, ingest_groups) in accounts {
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
            "username": username,
            "phone_number": phone_number,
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
        "SELECT id, mode, label, username, phone_number, status, enabled
         FROM telegram_accounts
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
        return Ok(Err("No Telegram accounts are connected.".into()));
    }
    let targets = match account.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if accounts.len() == 1 {
                accounts
            } else {
                let labels: Vec<String> = accounts
                    .iter()
                    .map(|(id, _, label, username, _, _, _)| {
                        username
                            .as_deref()
                            .map(|u| format!("{id} ({label}, @{u})"))
                            .unwrap_or_else(|| format!("{id} ({label})"))
                    })
                    .collect();
                return Ok(Err(format!(
                    "Multiple Telegram accounts are connected ({}). Specify --account ID_OR_USERNAME_OR_LABEL or --account all.",
                    labels.join(", ")
                )));
            }
        }
        Some(req) if req.eq_ignore_ascii_case("all") => accounts,
        Some(req) => {
            let stripped = req.strip_prefix('@').unwrap_or(req);
            let matched: Vec<_> = accounts
                .into_iter()
                .filter(|(id, _, label, username, phone, _, _)| {
                    id == req
                        || label.eq_ignore_ascii_case(req)
                        || username
                            .as_deref()
                            .is_some_and(|u| u.eq_ignore_ascii_case(stripped))
                        || phone.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(req))
                })
                .collect();
            if matched.is_empty() {
                return Ok(Err(format!("No Telegram account matches \"{req}\".")));
            }
            if matched.len() > 1 {
                return Ok(Err(format!(
                    "Multiple Telegram accounts match \"{req}\". Use an exact account id."
                )));
            }
            matched
        }
    };

    if level != "none" {
        for (_, _, label, _, _, status, enabled) in &targets {
            if status != "connected" || !enabled {
                return Ok(Err(format!(
                    "Connect and enable Telegram account \"{label}\" before granting access."
                )));
            }
        }
    }

    let mut updated = Vec::with_capacity(targets.len());
    for (account_id, _, label, username, phone_number, _, _) in targets {
        let existing: Option<(String, bool, Option<String>)> = db
            .query_row(
                "SELECT access, allow_groups, chat_allowlist FROM telegram_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)
                 ORDER BY updated_ms DESC LIMIT 1",
                params![account_id, canonical_bot],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0, row.get(2)?)),
            )
            .optional()?;
        let (previous, prev_groups, prev_allowlist) =
            existing.unwrap_or_else(|| ("none".into(), false, None));
        let next_groups = if level == "none" {
            false
        } else {
            allow_groups.unwrap_or(prev_groups)
        };
        if level == "none" {
            db.execute(
                "DELETE FROM telegram_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![account_id, canonical_bot],
            )?;
        } else {
            db.execute(
                "DELETE FROM telegram_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2) AND bot_name != ?2",
                params![account_id, canonical_bot],
            )?;
            db.execute(
                "INSERT INTO telegram_grants
                    (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                    access = excluded.access,
                    allow_groups = excluded.allow_groups,
                    chat_allowlist = excluded.chat_allowlist,
                    updated_ms = excluded.updated_ms",
                params![
                    account_id,
                    canonical_bot,
                    level,
                    if next_groups { 1 } else { 0 },
                    prev_allowlist,
                    now_ms,
                ],
            )?;
        }
        updated.push(json!({
            "account_id": account_id,
            "label": label,
            "username": username,
            "phone_number": phone_number,
            "previous": previous,
            "access": level,
            "allow_groups": next_groups,
        }));
    }
    Ok(Ok(updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{self, testing};
    use axum::{Router as AxumRouter, routing::get as axum_get, routing::post as axum_post};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicI64, Ordering};
    use tokio::net::TcpListener;

    struct MockTgState {
        expected_token: String,
        bot_id: i64,
        bot_username: String,
        updates: Mutex<Vec<Value>>,
        sent_messages: Mutex<Vec<Value>>,
        next_msg_id: AtomicI64,
        fail_send: Mutex<Option<String>>,
    }

    async fn spawn_mock_telegram_server(
        token: &str,
        bot_username: &str,
    ) -> (String, Arc<MockTgState>) {
        let state = Arc::new(MockTgState {
            expected_token: token.to_owned(),
            bot_id: 900001,
            bot_username: bot_username.to_owned(),
            updates: Mutex::new(Vec::new()),
            sent_messages: Mutex::new(Vec::new()),
            next_msg_id: AtomicI64::new(500),
            fail_send: Mutex::new(None),
        });
        let st_me = Arc::clone(&state);
        let st_upd = Arc::clone(&state);
        let st_send = Arc::clone(&state);

        let app = AxumRouter::new()
            .route(
                "/{bot_path}/getMe",
                axum_get(move |Path(bot_path): Path<String>| {
                    let st = Arc::clone(&st_me);
                    async move {
                        if bot_path != format!("bot{}", st.expected_token) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({"ok": false, "error_code": 401, "description": "Unauthorized"})),
                            );
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "ok": true,
                                "result": {
                                    "id": st.bot_id,
                                    "is_bot": true,
                                    "first_name": "SwarmBot",
                                    "username": st.bot_username,
                                }
                            })),
                        )
                    }
                }),
            )
            .route(
                "/{bot_path}/getUpdates",
                axum_get(
                    move |Path(bot_path): Path<String>,
                          Query(q): Query<BTreeMap<String, String>>| {
                        let st = Arc::clone(&st_upd);
                        async move {
                            if bot_path != format!("bot{}", st.expected_token) {
                                return (
                                    StatusCode::UNAUTHORIZED,
                                    Json(json!({"ok": false, "error_code": 401, "description": "Unauthorized"})),
                                );
                            }
                            let offset: i64 = q
                                .get("offset")
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            let batch: Vec<Value> = st
                                .updates
                                .lock()
                                .unwrap()
                                .iter()
                                .filter(|u| u["update_id"].as_i64().unwrap_or(0) >= offset)
                                .cloned()
                                .collect();
                            (StatusCode::OK, Json(json!({ "ok": true, "result": batch })))
                        }
                    },
                ),
            )
            .route(
                "/{bot_path}/sendMessage",
                axum_post(
                    move |Path(bot_path): Path<String>, Json(body): Json<Value>| {
                        let st = Arc::clone(&st_send);
                        async move {
                            if bot_path != format!("bot{}", st.expected_token) {
                                return (
                                    StatusCode::UNAUTHORIZED,
                                    Json(json!({"ok": false, "error_code": 401, "description": "Unauthorized"})),
                                );
                            }
                            if let Some(err) = st.fail_send.lock().unwrap().clone() {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({"ok": false, "error_code": 400, "description": err})),
                                );
                            }
                            let msg_id = st.next_msg_id.fetch_add(1, Ordering::SeqCst);
                            st.sent_messages.lock().unwrap().push(body.clone());
                            let chat_id = body["chat_id"]
                                .as_i64()
                                .or_else(|| body["chat_id"].as_str().and_then(|s| s.parse().ok()))
                                .unwrap_or(111);
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "ok": true,
                                    "result": {
                                        "message_id": msg_id,
                                        "date": 1730000000,
                                        "chat": { "id": chat_id, "type": "private" },
                                        "text": body["text"],
                                    }
                                })),
                            )
                        }
                    },
                ),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), state)
    }

    #[test]
    fn migration_v161_creates_tables_fts_and_cascades() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let db = history.db().unwrap();

        let version: usize = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert!(version >= 161, "expected user_version >= 161, got {version}");

        let ts = now();
        db.execute(
            "INSERT INTO telegram_accounts (id, mode, label, status, created_ms, updated_ms)
             VALUES ('tg1', 'bot_api', 'Ops Bot', 'connected', ?1, ?1)",
            [ts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO telegram_chats (account_id, chat_id, chat_type, title, is_group, last_message_ms)
             VALUES ('tg1', '42', 'private', 'Alice', 0, ?1)",
            [ts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO telegram_messages (id, account_id, chat_id, sender_id, sender_name, body, timestamp_ms)
             VALUES ('1', 'tg1', '42', '42', 'Alice', 'Quarterly revenue report ready', ?1)",
            [ts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO telegram_grants (account_id, bot_name, access, allow_groups, updated_ms)
             VALUES ('tg1', 'Shop', 'read_send', 1, ?1)",
            [ts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO telegram_drafts (id, account_id, bot_name, chat_id, body, status, created_ms, updated_ms)
             VALUES ('d1', 'tg1', 'Shop', '42', 'Hello', 'pending', ?1, ?1)",
            [ts],
        )
        .unwrap();

        // FTS5 trigger indexed the message.
        let fts_hits: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM telegram_messages_fts WHERE telegram_messages_fts MATCH '\"quarterly\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_hits, 1);

        // Cascade delete removes chats, messages, grants, drafts, and FTS entries cleanly.
        db.execute("DELETE FROM telegram_accounts WHERE id = 'tg1'", [])
            .unwrap();
        let remaining: i64 = db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM telegram_chats)
                      + (SELECT COUNT(*) FROM telegram_messages)
                      + (SELECT COUNT(*) FROM telegram_grants)
                      + (SELECT COUNT(*) FROM telegram_drafts)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        let fts_after: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM telegram_messages_fts WHERE telegram_messages_fts MATCH '\"quarterly\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_after, 0);
    }

    #[tokio::test]
    async fn bot_api_connect_poll_search_draft_direct_send_and_clean_delete() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Reader", "Drafter", "Sender"]);
        let token = "123456789:ABCDEF_mock_bot_token_1234567890";
        let (base_url, mock) = spawn_mock_telegram_server(token, "swarm_ops_bot").await;
        let mgr = TelegramManager::new(history.clone(), base_url);

        // 1. Connect Bot API account via live mock getMe (without vault -> AES-256-GCM local encrypted file).
        let account = connect_bot_api_account(
            &history,
            None,
            &mgr,
            Some("Ops Telegram"),
            token,
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(account.mode, "bot_api");
        assert_eq!(account.username.as_deref(), Some("swarm_ops_bot"));
        assert_eq!(account.bot_user_id, Some(900001));
        assert_eq!(account.status, "connected");

        // Verify token is NOT stored in SQLite plaintext and IS encrypted on disk.
        {
            let db = history.db().unwrap();
            let raw_dump: String = db
                .query_row(
                    "SELECT COALESCE(vault_token_key,'') || '|' || COALESCE(mtproto_config_json,'') FROM telegram_accounts WHERE id = ?1",
                    [&account.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!raw_dump.contains(token), "token must never appear in SQLite");
        }
        let secret_path = history
            .file()
            .parent()
            .unwrap()
            .join("telegram-secrets")
            .join(format!("telegram_account_{}.enc", account.id));
        assert!(secret_path.exists());
        let cipher_bytes = std::fs::read(&secret_path).unwrap();
        assert!(
            !String::from_utf8_lossy(&cipher_bytes).contains(token),
            "encrypted secret file must not contain plaintext token"
        );

        // 2. Push mock updates (1 DM + 1 group message) and sync.
        mock.updates.lock().unwrap().extend([
            json!({
                "update_id": 1001,
                "message": {
                    "message_id": 10,
                    "date": 1730000100,
                    "chat": { "id": 55501, "type": "private", "first_name": "Konrad", "username": "konrad" },
                    "from": { "id": 55501, "is_bot": false, "first_name": "Konrad", "username": "konrad" },
                    "text": "Please ship Telegram phase one today"
                }
            }),
            json!({
                "update_id": 1002,
                "message": {
                    "message_id": 20,
                    "date": 1730000200,
                    "chat": { "id": -100777888, "type": "supergroup", "title": "Core Engineering" },
                    "from": { "id": 55502, "is_bot": false, "first_name": "Maya" },
                    "text": "Deployment checklist verified"
                }
            }),
        ]);
        let synced = mgr.sync_bot_api_once(&account.id, None, 0).await.unwrap();
        assert_eq!(synced.synced_messages, 2);
        assert_eq!(synced.update_offset, 1003);

        // Re-syncing at offset 1003 ingests 0 duplicate updates.
        let synced_again = mgr.sync_bot_api_once(&account.id, None, 0).await.unwrap();
        assert_eq!(synced_again.synced_messages, 0);

        // 3. Configure per-bot grants:
        //    - Reader: read_only, allow_groups=false, chat_allowlist=["55501"]
        //    - Drafter: read_draft, allow_groups=true
        //    - Sender: read_send, allow_groups=true
        {
            let db = history.db().unwrap();
            let ts = now();
            db.execute(
                "INSERT INTO telegram_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                 VALUES (?1, 'Reader', 'read_only', 0, '[\"55501\"]', ?2),
                        (?1, 'Drafter', 'read_draft', 1, NULL, ?2),
                        (?1, 'Sender', 'read_send', 1, NULL, ?2)",
                params![account.id, ts],
            )
            .unwrap();
        }

        let reader = testing::bot(&history, "Reader");
        let drafter = testing::bot(&history, "Drafter");
        let sender = testing::bot(&history, "Sender");

        // Reader sees ONLY private allowlisted chat 55501 (group filtered out).
        let chats_raw = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &reader,
            None,
            Command::Chats {
                account_id: None,
                limit: None,
            },
        )
        .await
        .unwrap();
        let chats_json: Value = serde_json::from_str(&chats_raw).unwrap();
        assert_eq!(chats_json["chats"].as_array().unwrap().len(), 1);
        assert_eq!(chats_json["chats"][0]["chat_id"], "55501");

        // Reader cannot read group or non-allowlisted chat.
        let group_err = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &reader,
            None,
            Command::Read {
                account_id: None,
                chat_id: "-100777888".into(),
                limit: None,
            },
        )
        .await
        .unwrap_err();
        assert!(group_err.contains("allowlist") || group_err.contains("group"));

        // Reader can FTS search inside allowlisted chat.
        let search_raw = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &reader,
            None,
            Command::Search {
                account_id: None,
                query: "phase one".into(),
                chat_id: None,
                limit: None,
            },
        )
        .await
        .unwrap();
        let search_json: Value = serde_json::from_str(&search_raw).unwrap();
        assert_eq!(search_json["matches"].as_array().unwrap().len(), 1);
        assert_eq!(search_json["matches"][0]["chat_id"], "55501");

        // Reader CANNOT draft or send.
        assert!(
            execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &reader,
                None,
                Command::Draft {
                    account_id: None,
                    chat_id: "55501".into(),
                    recipient_name: None,
                    body: "nope".into(),
                    reply_to: None,
                },
            )
            .await
            .is_err()
        );

        // Drafter CANNOT direct send (`telegram_send` fails closed with guidance to use `telegram_draft`).
        let draft_send_err = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &drafter,
            None,
            Command::Send {
                account_id: None,
                chat_id: "55501".into(),
                recipient_name: None,
                body: "unauthorized direct send".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap_err();
        assert!(draft_send_err.contains("telegram_draft"), "{draft_send_err}");

        // Drafter CAN create a pending draft with a signed review card, and operator approves -> delivers via Bot API!
        let draft_raw = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &drafter,
            None,
            Command::Draft {
                account_id: None,
                chat_id: "55501".into(),
                recipient_name: Some("Konrad".into()),
                body: "Draft reply awaiting approval".into(),
                reply_to: Some("10".into()),
            },
        )
        .await
        .unwrap();
        let draft_json: Value = serde_json::from_str(&draft_raw).unwrap();
        let draft_id = draft_json["draft_id"].as_str().unwrap().to_owned();
        assert_eq!(draft_json["status"], "pending");
        assert!(draft_json["card_id"].as_str().is_some());

        let approved = approve_draft(&history, None, &mgr, &draft_id).await.unwrap();
        assert_eq!(approved.status, "sent");
        assert_eq!(approved.provider_msg_id.as_deref(), Some("500"));

        // Sender with `read_send` CAN send directly via `telegram_send`!
        let direct_raw = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &sender,
            None,
            Command::Send {
                account_id: None,
                chat_id: "-100777888".into(),
                recipient_name: None,
                body: "Direct status update from Sender".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap();
        let direct_json: Value = serde_json::from_str(&direct_raw).unwrap();
        assert_eq!(direct_json["status"], "sent");
        assert_eq!(direct_json["decided_by"], "bot_direct_send");
        assert_eq!(direct_json["provider_msg_id"], "501");

        // Duplicate send of identical text within 10 minutes is blocked!
        let dup_err = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &sender,
            None,
            Command::Send {
                account_id: None,
                chat_id: "-100777888".into(),
                recipient_name: None,
                body: "Direct status update from Sender".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap_err();
        assert!(dup_err.contains("Duplicate"), "{dup_err}");

        assert_eq!(mock.sent_messages.lock().unwrap().len(), 2);

        // 4. Clean delete removes DB rows AND encrypted secret file!
        let deleted = delete_account(&history, None, &mgr, &account.id)
            .await
            .unwrap();
        assert!(deleted);
        assert!(
            !secret_path.exists(),
            "encrypted secret file must be removed on delete"
        );
        let remaining_accts: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM telegram_accounts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_accts, 0);
    }

    #[tokio::test]
    async fn mtproto_account_stores_encrypted_credentials_and_cleans_up() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let mgr = TelegramManager::new(history.clone(), "http://127.0.0.1:9");
        let api_hash = "super_secret_mtproto_hash_12345678";
        let session = "1BVtsOHwBu_mock_mtproto_session_payload";

        let summary = connect_mtproto_account(
            &history,
            None,
            &mgr,
            Some("Konrad Personal"),
            Some("+48123456789"),
            Some(2040),
            Some(api_hash),
            Some(session),
            Some("session"),
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(summary.mode, "mtproto");
        assert_eq!(summary.phone_number.as_deref(), Some("+48123456789"));
        assert_eq!(summary.mtproto_api_id, Some(2040));
        assert!(summary.mtproto_has_session);
        assert!(summary.last_error.as_deref().unwrap_or("").contains("MTProto"));

        // Neither api_hash nor session_string appears in SQLite.
        let cfg_col: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT COALESCE(mtproto_config_json,'') FROM telegram_accounts WHERE id = ?1",
                [&summary.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!cfg_col.contains(api_hash));
        assert!(!cfg_col.contains(session));

        // Round-trip decryption works, and delete removes it completely.
        let key = vault_key_for_account(&summary.id);
        let loaded = load_account_secret(&history, None, &key).unwrap().unwrap();
        match loaded {
            AccountSecret::Mtproto {
                api_hash: h,
                session_string: s,
                ..
            } => {
                assert_eq!(h.as_deref(), Some(api_hash));
                assert_eq!(s.as_deref(), Some(session));
            }
            _ => panic!("expected Mtproto secret"),
        }
        assert!(delete_account(&history, None, &mgr, &summary.id).await.unwrap());
        assert!(load_account_secret(&history, None, &key).unwrap().is_none());
    }

    #[test]
    fn send_only_bot_cannot_read_but_parse_cli_covers_all_subcommands() {
        assert_eq!(
            parse_cli(&["chats".into(), "--limit".into(), "10".into()]).unwrap(),
            Command::Chats {
                account_id: None,
                limit: Some(10)
            }
        );
        assert_eq!(
            parse_cli(&[
                "search".into(),
                "--chat".into(),
                "-100123".into(),
                "hello".into(),
                "world".into()
            ])
            .unwrap(),
            Command::Search {
                account_id: None,
                query: "hello world".into(),
                chat_id: Some("-100123".into()),
                limit: None,
            }
        );
        assert_eq!(
            parse_cli(&["read".into(), "42".into(), "--limit".into(), "5".into()]).unwrap(),
            Command::Read {
                account_id: None,
                chat_id: "42".into(),
                limit: Some(5)
            }
        );
        assert_eq!(
            parse_cli(&[
                "draft".into(),
                "42".into(),
                "Hi".into(),
                "there".into(),
                "--reply-to".into(),
                "7".into()
            ])
            .unwrap(),
            Command::Draft {
                account_id: None,
                chat_id: "42".into(),
                recipient_name: None,
                body: "Hi there".into(),
                reply_to: Some("7".into()),
            }
        );
        assert_eq!(
            parse_cli(&[
                "send".into(),
                "@konrad".into(),
                "Shipped!".into(),
                "--account".into(),
                "tg1".into()
            ])
            .unwrap(),
            Command::Send {
                account_id: Some("tg1".into()),
                chat_id: "@konrad".into(),
                recipient_name: None,
                body: "Shipped!".into(),
                reply_to: None,
            }
        );

        let (_scratch, history) = testing::journal(&["Jarvis", "Notifier"]);
        let db = history.db().unwrap();
        let ts = now();
        db.execute(
            "INSERT INTO telegram_accounts (id, mode, label, status, enabled, created_ms, updated_ms)
             VALUES ('tg1', 'bot_api', 'Alerts', 'connected', 1, ?1, ?1)",
            [ts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO telegram_grants (account_id, bot_name, access, allow_groups, updated_ms)
             VALUES ('tg1', 'Notifier', 'send_only', 0, ?1)",
            [ts],
        )
        .unwrap();
        let notifier = bots::one(&db, &testing::id_of("Notifier")).unwrap().unwrap();
        assert!(resolve_bot_grant(&db, &notifier, None, RequiredCapability::Read).is_err());
        assert!(resolve_bot_grant(&db, &notifier, None, RequiredCapability::Draft).is_ok());
        assert!(resolve_bot_grant(&db, &notifier, None, RequiredCapability::DirectSend).is_ok());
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

    #[test]
    fn validate_bridge_url_blocks_ssrf_and_plaintext_bypass() {
        // SSRF / prefix-spoofing / userinfo / query / fragment / plaintext non-loopback must fail
        for bad in [
            "http://localhost.evil.com",
            "http://localhost.evil.com:8080",
            "http://127.0.0.1.evil.com",
            "http://127.0.0.1@evil.com",
            "http://localhost@evil.com",
            "https://user:pass@bridge.example.com",
            "https://bridge.example.com?token=abc",
            "https://bridge.example.com#frag",
            "http://example.com",
            "http://127.0.0.2:8787",
            "https://bridge.example.com/has space",
            "http://127.0.0.1:8787\n",
            "ftp://127.0.0.1:8787",
            "",
        ] {
            assert!(
                validate_bridge_url(bad).is_err(),
                "expected validate_bridge_url to reject {bad:?}"
            );
        }

        // Valid loopback HTTP and HTTPS URLs must pass
        assert_eq!(
            validate_bridge_url("http://127.0.0.1:8787/").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            validate_bridge_url("http://localhost:8787").unwrap(),
            "http://localhost:8787"
        );
        assert_eq!(
            validate_bridge_url("http://[::1]:8787/").unwrap(),
            "http://[::1]:8787"
        );
        assert_eq!(
            validate_bridge_url("https://bridge.example.com/v1/").unwrap(),
            "https://bridge.example.com/v1"
        );
    }

    #[tokio::test]
    async fn allow_groups_false_and_username_allowlist_and_over_200_chats() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Scoped"]);
        let mgr = TelegramManager::new(history.clone(), "http://127.0.0.1:9");
        let ts = now();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO telegram_accounts (id, mode, label, status, enabled, created_ms, updated_ms)
                 VALUES ('tg1', 'bot_api', 'Main', 'connected', 1, ?1, ?1)",
                [ts],
            )
            .unwrap();
            // Seed a synced private chat (@alice) and a synced public group (@teamchat)
            upsert_message_row(
                &db,
                "tg1",
                &IngestMessage {
                    id: "m_alice".into(),
                    chat_id: "12345".into(),
                    chat_type: "private".into(),
                    chat_title: "Alice".into(),
                    chat_username: Some("alice".into()),
                    is_group: false,
                    sender_id: "12345".into(),
                    sender_name: "Alice".into(),
                    sender_username: Some("alice".into()),
                    from_me: false,
                    body: "secret needle for alice".into(),
                    media_type: None,
                    reply_to_message_id: None,
                    timestamp_ms: ts - 1_000_000,
                    raw_json: None,
                },
                true,
            )
            .unwrap();
            upsert_message_row(
                &db,
                "tg1",
                &IngestMessage {
                    id: "m_group".into(),
                    chat_id: "-100999".into(),
                    chat_type: "supergroup".into(),
                    chat_title: "Team Chat".into(),
                    chat_username: Some("TeamChat".into()),
                    is_group: true,
                    sender_id: "555".into(),
                    sender_name: "Bob".into(),
                    sender_username: Some("bob".into()),
                    from_me: false,
                    body: "group needle".into(),
                    media_type: None,
                    reply_to_message_id: None,
                    timestamp_ms: ts - 500,
                    raw_json: None,
                },
                true,
            )
            .unwrap();
            // Insert 215 newer non-allowlisted chats/messages so any premature LIMIT 200 would drop @alice
            for i in 0..215i64 {
                let cid = (50000 + i).to_string();
                upsert_message_row(
                    &db,
                    "tg1",
                    &IngestMessage {
                        id: format!("m_other_{i}"),
                        chat_id: cid.clone(),
                        chat_type: "private".into(),
                        chat_title: format!("Noise {i}"),
                        chat_username: Some(format!("noise_{i}")),
                        is_group: false,
                        sender_id: cid,
                        sender_name: format!("Noise {i}"),
                        sender_username: None,
                        from_me: false,
                        body: "secret needle noise".into(),
                        media_type: None,
                        reply_to_message_id: None,
                        timestamp_ms: ts + i,
                        raw_json: None,
                    },
                    true,
                )
                .unwrap();
            }

            // Verify chat_is_group resolves @username and fails closed on unresolved @username
            assert!(chat_is_group(&db, "tg1", "@teamchat"));
            assert!(chat_is_group(&db, "tg1", "@TeamChat"));
            assert!(chat_is_group(&db, "tg1", "@unresolved_public_channel"));
            assert!(!chat_is_group(&db, "tg1", "@alice"));
            assert!(!chat_is_group(&db, "tg1", "@Alice"));
            assert!(!chat_is_group(&db, "tg1", "12345"));

            // Grant Scoped bot allow_groups = false and allowlist = ["@Alice", "@TeamChat", "@unresolved_public_channel"]
            db.execute(
                "INSERT INTO telegram_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                 VALUES ('tg1', 'Scoped', 'read_draft', 0, '[\"@Alice\",\"@TeamChat\",\"@unresolved_public_channel\"]', ?1)",
                [ts],
            )
            .unwrap();
        }

        let db = history.db().unwrap();
        let scoped = bots::one(&db, &testing::id_of("Scoped")).unwrap().unwrap();
        drop(db);

        // 1. allow_groups = false rejects synced group by @username AND unresolved @username
        let err_group = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &scoped,
            None,
            Command::Draft {
                account_id: Some("tg1".into()),
                chat_id: "@teamchat".into(),
                recipient_name: None,
                body: "hello".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err_group.contains("group chat"));

        let err_unresolved = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &scoped,
            None,
            Command::Draft {
                account_id: Some("tg1".into()),
                chat_id: "@unresolved_public_channel".into(),
                recipient_name: None,
                body: "hello".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err_unresolved.contains("group chat"));

        // 2. Confirmed private @alice is allowed for Draft, Read (by numeric ID or @username), Chats, and Search
        let chats_json: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &scoped,
                None,
                Command::Chats {
                    account_id: Some("tg1".into()),
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let chats = chats_json["chats"].as_array().unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0]["chat_id"], "12345");
        assert_eq!(chats[0]["username"], "alice");

        let search_json: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &scoped,
                None,
                Command::Search {
                    account_id: Some("tg1".into()),
                    query: "needle".into(),
                    chat_id: None,
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let matches = search_json["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["chat_id"], "12345");
        assert_eq!(matches[0]["id"], "m_alice");

        // Reading by numeric chat_id succeeds when allowlist contains "@Alice"
        let read_by_id: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &scoped,
                None,
                Command::Read {
                    account_id: Some("tg1".into()),
                    chat_id: "12345".into(),
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_by_id["messages"].as_array().unwrap().len(), 1);

        // Reading by @alice resolves the synced numeric chat_id and returns messages
        let read_by_handle: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &scoped,
                None,
                Command::Read {
                    account_id: Some("tg1".into()),
                    chat_id: "@alice".into(),
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_by_handle["messages"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn upsert_edit_preserves_unread_and_sync_serializes_without_resurrection() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let token = "555555555:AAHserialTESTtoken1234567890";
        let in_flight = Arc::new(AtomicI64::new(0));
        let max_in_flight = Arc::new(AtomicI64::new(0));
        let call_count = Arc::new(AtomicI64::new(0));
        let in_flight_c = Arc::clone(&in_flight);
        let max_in_flight_c = Arc::clone(&max_in_flight);
        let call_count_c = Arc::clone(&call_count);

        let app = AxumRouter::new()
            .route(
                "/{bot_path}/getMe",
                axum_get(move || async move {
                    Json(json!({
                        "ok": true,
                        "result": { "id": 555555555, "is_bot": true, "first_name": "SerialBot", "username": "serial_bot" }
                    }))
                }),
            )
            .route(
                "/{bot_path}/getUpdates",
                axum_get(move || {
                    let inf = Arc::clone(&in_flight_c);
                    let max_inf = Arc::clone(&max_in_flight_c);
                    let calls = Arc::clone(&call_count_c);
                    async move {
                        let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
                        max_inf.fetch_max(cur, Ordering::SeqCst);
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                        inf.fetch_sub(1, Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({
                                "ok": true,
                                "result": [
                                    {
                                        "update_id": 10,
                                        "message": {
                                            "message_id": 42,
                                            "date": 1730000100,
                                            "chat": { "id": 700, "type": "private", "first_name": "Eva", "username": "eva" },
                                            "from": { "id": 700, "is_bot": false, "first_name": "Eva", "username": "eva" },
                                            "text": "initial text"
                                        }
                                    },
                                    {
                                        "update_id": 11,
                                        "edited_message": {
                                            "message_id": 42,
                                            "date": 1730000105,
                                            "chat": { "id": 700, "type": "private", "first_name": "Eva", "username": "eva" },
                                            "from": { "id": 700, "is_bot": false, "first_name": "Eva", "username": "eva" },
                                            "text": "edited text"
                                        }
                                    }
                                ]
                            }))
                        } else {
                            Json(json!({ "ok": true, "result": [] }))
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mgr = TelegramManager::new(history.clone(), format!("http://{addr}"));
        let acct =
            connect_bot_api_account(&history, None, &mgr, Some("Serial"), token, false, false)
                .await
                .unwrap();

        // Launch two concurrent syncs on the same account; per-account mutex must serialize them
        let m1 = Arc::clone(&mgr);
        let m2 = Arc::clone(&mgr);
        let id1 = acct.id.clone();
        let id2 = acct.id.clone();
        let (r1, r2) = tokio::join!(
            async move { m1.sync_bot_api_once(&id1, None, 0).await },
            async move { m2.sync_bot_api_once(&id2, None, 0).await },
        );
        r1.unwrap();
        r2.unwrap();
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);

        // Edited message must NOT double-increment unread_count
        let (unread, body): (i64, String) = {
            let db = history.db().unwrap();
            let u: i64 = db
                .query_row(
                    "SELECT unread_count FROM telegram_chats WHERE account_id = ?1 AND chat_id = '700'",
                    [&acct.id],
                    |r| r.get(0),
                )
                .unwrap();
            let b: String = db
                .query_row(
                    "SELECT body FROM telegram_messages WHERE account_id = ?1 AND chat_id = '700' AND id = '42'",
                    [&acct.id],
                    |r| r.get(0),
                )
                .unwrap();
            (u, b)
        };
        assert_eq!(unread, 1);
        assert_eq!(body, "edited text");

        // Disconnecting mid-sync must NOT resurrect status = 'connected' or live_state
        let mgr_sync = Arc::clone(&mgr);
        let id_sync = acct.id.clone();
        let sync_task = tokio::spawn(async move { mgr_sync.sync_bot_api_once(&id_sync, None, 0).await });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        mgr.clear_live_state(&acct.id);
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE telegram_accounts SET enabled = 0, status = 'disconnected' WHERE id = ?1",
                [&acct.id],
            )
            .unwrap();
        }
        let _ = sync_task.await.unwrap();
        let status: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT status FROM telegram_accounts WHERE id = ?1",
                [&acct.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "disconnected");
        assert!(mgr.live_state(&acct.id).is_none());
    }

    #[tokio::test]
    async fn mtproto_qr_connect_test_identity_and_5xx_unconfirmed() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let start_mode = Arc::new(Mutex::new("pairing".to_owned()));
        let send_status = Arc::new(Mutex::new(StatusCode::BAD_GATEWAY));

        let sm = Arc::clone(&start_mode);
        let ss = Arc::clone(&send_status);
        let bridge_app = AxumRouter::new()
            .route(
                "/sessions/{id}/start",
                axum_post(move || {
                    let sm = Arc::clone(&sm);
                    async move {
                        let mode = sm.lock().unwrap().clone();
                        if mode == "pairing" {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "status": "pairing",
                                    "qr": "tg://login?token=qr_test_123",
                                    "qr_expires_ms": 1893456000000i64
                                })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "status": "connected",
                                    "username": "konrad_personal",
                                    "user_id": 424242i64
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/sessions/{id}/send",
                axum_post(move || {
                    let ss = Arc::clone(&ss);
                    async move {
                        let code = *ss.lock().unwrap();
                        if code == StatusCode::OK {
                            (code, Json(json!({ "message_id": "9001" })))
                        } else {
                            (code, Json(json!({ "error": "bridge error" })))
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bridge_url = format!("http://{addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, bridge_app).await;
        });

        let mgr = TelegramManager::new(history.clone(), "http://127.0.0.1:9");
        crate::telegram_runtime::register_manager_for_test(&history, Arc::clone(&mgr));
        let w = test_workspace(&history);

        // 1. Initial MTProto start populates live_state QR & qr_expires_ms
        let summary = connect_mtproto_account(
            &history,
            None,
            &mgr,
            Some("Personal"),
            Some("+48123456789"),
            Some(123456),
            Some("0123456789abcdef0123456789abcdef"),
            None,
            Some("qr"),
            Some(&bridge_url),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(summary.status, "pairing");
        assert_eq!(summary.qr.as_deref(), Some("tg://login?token=qr_test_123"));
        assert_eq!(summary.qr_expires_ms, Some(1893456000000));

        // 2. connect_account_http invokes mtproto_start_session and transitions to connected
        *start_mode.lock().unwrap() = "connected".into();
        let resp = connect_account_http(State(w.clone()), Path(summary.id.clone())).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64).await.unwrap();
        let connected: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(connected["status"], "connected");
        assert_eq!(connected["username"], "konrad_personal");
        assert_eq!(connected["bot_user_id"], 424242);

        // 3. test_account_http persists username and user_id into telegram_accounts
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE telegram_accounts SET username = NULL, bot_user_id = NULL WHERE id = ?1",
                [&summary.id],
            )
            .unwrap();
        }
        let test_resp = test_account_http(State(w.clone()), Path(summary.id.clone())).await;
        assert_eq!(test_resp.status(), StatusCode::OK);
        let (persisted_uid, persisted_uname): (Option<i64>, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT bot_user_id, username FROM telegram_accounts WHERE id = ?1",
                [&summary.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(persisted_uid, Some(424242));
        assert_eq!(persisted_uname.as_deref(), Some("konrad_personal"));

        // 4. mtproto_send_message returns Unconfirmed on 5xx / 408 / 429 and NotSent on 4xx
        let cfg = MtprotoConfig {
            bridge_url: Some(bridge_url),
            ..Default::default()
        };
        for ambiguous in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            *send_status.lock().unwrap() = ambiguous;
            let err = mgr
                .mtproto_send_message(&summary.id, &cfg, None, "12345", "hi", None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, SendError::Unconfirmed(_)),
                "expected SendError::Unconfirmed for HTTP {ambiguous}, got {err:?}"
            );
        }
        for client_err in [StatusCode::BAD_REQUEST, StatusCode::FORBIDDEN] {
            *send_status.lock().unwrap() = client_err;
            let err = mgr
                .mtproto_send_message(&summary.id, &cfg, None, "12345", "hi", None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, SendError::NotSent(_)),
                "expected SendError::NotSent for HTTP {client_err}, got {err:?}"
            );
        }
        *send_status.lock().unwrap() = StatusCode::OK;
        let msg_id = mgr
            .mtproto_send_message(&summary.id, &cfg, None, "12345", "hi", None)
            .await
            .unwrap();
        assert_eq!(msg_id, "9001");
    }

    #[tokio::test]
    async fn patch_account_validates_before_writing_secret_and_persists_vault_key() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let old_token = "111111111:AAHoldTOKENsecret1234567890";
        let new_token = "222222222:AAHnewTOKENsecret0987654321";

        let app = AxumRouter::new().route(
            "/{bot_path}/getMe",
            axum_get(move |Path(bot_path): Path<String>| async move {
                if bot_path == format!("bot{old_token}") {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "ok": true,
                            "result": { "id": 111111111, "is_bot": true, "first_name": "OldBot", "username": "old_bot" }
                        })),
                    )
                } else if bot_path == format!("bot{new_token}") {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "ok": true,
                            "result": { "id": 222222222, "is_bot": true, "first_name": "NewBot", "username": "new_bot" }
                        })),
                    )
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "ok": false, "error_code": 401, "description": "Unauthorized" })),
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mgr = TelegramManager::new(history.clone(), format!("http://{addr}"));
        crate::telegram_runtime::register_manager_for_test(&history, Arc::clone(&mgr));
        let w = test_workspace(&history);

        let acct =
            connect_bot_api_account(&history, None, &mgr, Some("Bot"), old_token, false, false)
                .await
                .unwrap();
        let key = vault_key_for_account(&acct.id);

        // PATCH with both bot_token and invalid-for-mode bridge_url must fail 400 WITHOUT overwriting secret
        let bad_resp = patch_account_http(
            State(w.clone()),
            Path(acct.id.clone()),
            Json(PatchAccountBody {
                label: None,
                enabled: None,
                ingest_groups: None,
                bot_token: Some(new_token.into()),
                bridge_url: Some("http://127.0.0.1:8787".into()),
            }),
        )
        .await;
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
        match load_account_secret(&history, None, &key).unwrap().unwrap() {
            AccountSecret::BotApi { token } => assert_eq!(token, old_token),
            _ => panic!("expected BotApi secret"),
        }

        // Clearing vault_token_key in DB and rotating bot_token must persist vault_token_key
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE telegram_accounts SET vault_token_key = NULL WHERE id = ?1",
                [&acct.id],
            )
            .unwrap();
        }
        let ok_resp = patch_account_http(
            State(w.clone()),
            Path(acct.id.clone()),
            Json(PatchAccountBody {
                label: None,
                enabled: None,
                ingest_groups: None,
                bot_token: Some(new_token.into()),
                bridge_url: None,
            }),
        )
        .await;
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let persisted_key: Option<String> = history
            .db()
            .unwrap()
            .query_row(
                "SELECT vault_token_key FROM telegram_accounts WHERE id = ?1",
                [&acct.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(persisted_key.as_deref(), Some(key.as_str()));
        match load_account_secret(&history, None, &key).unwrap().unwrap() {
            AccountSecret::BotApi { token } => assert_eq!(token, new_token),
            _ => panic!("expected BotApi secret"),
        }
        mgr.stop_poller(&acct.id);
    }

    #[tokio::test]
    async fn concurrent_local_key_init_and_start_enabled_accounts_includes_error_status() {
        // 1. Concurrent first-time local key creation across threads succeeds cleanly
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let mut handles = Vec::new();
        for i in 0..8 {
            let h = history.clone();
            handles.push(std::thread::spawn(move || {
                let k = format!("telegram_account_race_{i}");
                let secret = AccountSecret::BotApi {
                    token: format!("{}:AAHraceTESTtoken1234567890", 100000 + i),
                };
                save_account_secret(&h, None, &k, &secret).unwrap();
                load_account_secret(&h, None, &k).unwrap().unwrap()
            }));
        }
        for (i, handle) in handles.into_iter().enumerate() {
            match handle.join().unwrap() {
                AccountSecret::BotApi { token } => {
                    assert_eq!(token, format!("{}:AAHraceTESTtoken1234567890", 100000 + i));
                }
                _ => panic!("expected BotApi secret"),
            }
        }

        // 2. start_enabled_accounts starts enabled bot_api accounts in status = 'error'
        let polled = Arc::new(AtomicI64::new(0));
        let polled_c = Arc::clone(&polled);
        let token = "333333333:AAHresumeERRORtoken1234567890";
        let app = AxumRouter::new().route(
            "/{bot_path}/getUpdates",
            axum_get(move || {
                let polled = Arc::clone(&polled_c);
                async move {
                    polled.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "ok": true, "result": [] }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ts = now();
        let err_key = vault_key_for_account("tg_err");
        save_account_secret(
            &history,
            None,
            &err_key,
            &AccountSecret::BotApi {
                token: token.into(),
            },
        )
        .unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO telegram_accounts
                    (id, mode, label, vault_token_key, status, enabled, created_ms, updated_ms)
                 VALUES ('tg_err', 'bot_api', 'TransientErr', ?1, 'error', 1, ?2, ?2)",
                params![err_key, ts],
            )
            .unwrap();
        }
        let mgr = TelegramManager::new(history.clone(), format!("http://{addr}"));
        mgr.start_enabled_accounts(None);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while polled.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        mgr.stop_poller("tg_err");
        assert!(
            polled.load(Ordering::SeqCst) >= 1,
            "expected start_enabled_accounts to start poller for status='error' account"
        );
    }
}
