//! Native Facebook Messenger Integration:
//! - REST routes under `/api/integrations/messenger/...` for account CRUD, Browser Box CDP
//!   connect/start/status/sync/logout, per-bot capability grants (default safe `read_draft`),
//!   chat & message browsing, and human-approved outbound draft cards.
//! - Bot MCP tools (`messenger_chats`, `messenger_search`, `messenger_read`, `messenger_draft`,
//!   `messenger_send`) and CLI subcommand (`swarmhub-herdr messenger ...`) enforcing per-bot
//!   grants, group permissions, chat allowlists, rate limits (10/hr total, 3/hr per chat),
//!   and 10-minute duplicate body dedup.
//! - Dynamic bot launch prompt hint (`prompt_hint_for_bot`) and `bot rights` admin hooks.

use crate::{
    Workspace,
    bots::{self, Bot},
    history::{History, now},
    messenger_bridge::normalize_thread_id,
    messenger_runtime::{
        AccountSecret, BROWSER_BRIDGE_HINT, BridgeConfig, DEFAULT_BRIDGE_POLL_INTERVAL_SECS,
        IngestMessage, LiveState, MAX_BRIDGE_POLL_INTERVAL_SECS, MIN_BRIDGE_POLL_INTERVAL_SECS,
        MessengerManager, SendError, delete_account_secret, load_account_secret, manager_for,
        random_hex_id, save_account_secret, upsert_message_row, vault_key_for_account,
    },
    helpers::{Action, cli as road},
    vault::Vault,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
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
const MAX_DRAFT_BODY_CHARS: usize = 5000;
const MAX_DRAFT_BODY_BYTES: usize = 20 * 1024;
const MAX_LABEL_CHARS: usize = 80;
const MAX_CHAT_ALLOWLIST_LEN: usize = 200;
const DEDUP_WINDOW_MS: i64 = 10 * 60 * 1_000;
const RATE_LIMIT_WINDOW_MS: i64 = 60 * 60 * 1_000;
const RATE_LIMIT_TOTAL_PER_HOUR: i64 = 10;
const RATE_LIMIT_PER_CHAT_PER_HOUR: i64 = 3;
const BOT_NOTICE_TTL_MS: i64 = 6 * 60 * 60 * 1_000;
const UNCONFIRMED_ERROR: &str = "Delivery unconfirmed. Check Messenger before resending.";
const IN_FLIGHT_ERROR: &str = "Delivery in flight; verify Messenger before retrying.";

static IN_FLIGHT_DRAFTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

struct DraftDispatchGuard(String);

impl DraftDispatchGuard {
    fn acquire(draft_id: &str) -> Option<Self> {
        let set = IN_FLIGHT_DRAFTS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        if guard.insert(draft_id.to_owned()) {
            Some(Self(draft_id.to_owned()))
        } else {
            None
        }
    }
}

impl Drop for DraftDispatchGuard {
    fn drop(&mut self) {
        if let Some(set) = IN_FLIGHT_DRAFTS.get() {
            let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&self.0);
        }
    }
}

pub(crate) const CLI_USAGE: &str = "Messenger:
  swarmhub-herdr messenger chats [--account ID] [--limit N]
  swarmhub-herdr messenger search QUERY [--account ID] [--chat CHAT_ID] [--limit N]
  swarmhub-herdr messenger read CHAT_ID [--account ID] [--limit N]
  swarmhub-herdr messenger draft --to CHAT_ID --body TEXT [--account ID] [--name RECIPIENT] [--reply-to MSG_ID]
  swarmhub-herdr messenger send --to CHAT_ID --body TEXT [--account ID] [--name RECIPIENT] [--reply-to MSG_ID]";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Command {
    Chats {
        account_id: Option<String>,
        limit: Option<usize>,
    },
    Search {
        account_id: Option<String>,
        query: String,
        chat_id: Option<String>,
        limit: Option<usize>,
    },
    Read {
        account_id: Option<String>,
        chat_id: String,
        limit: Option<usize>,
    },
    Draft {
        account_id: Option<String>,
        chat_id: String,
        recipient_name: Option<String>,
        body: String,
        reply_to: Option<String>,
    },
    Send {
        account_id: Option<String>,
        chat_id: String,
        recipient_name: Option<String>,
        body: String,
        reply_to: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Public API / Response models
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BotGrant {
    pub bot_name: String,
    pub access: String,
    pub allow_groups: bool,
    pub chat_allowlist: Vec<String>,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AccountSummary {
    pub id: String,
    pub mode: String,
    pub label: String,
    pub account_handle: Option<String>,
    pub display_name: Option<String>,
    pub page_id: Option<String>,
    pub browser_bot_id: Option<String>,
    pub bridge_url: Option<String>,
    pub cdp_url: Option<String>,
    pub poll_interval_secs: u64,
    pub status: String,
    pub needs_take_control: bool,
    pub status_message: Option<String>,
    pub enabled: bool,
    pub ingest_groups: bool,
    pub has_credentials: bool,
    pub bridge_ready: bool,
    pub last_connected_ms: Option<i64>,
    pub last_sync_ms: Option<i64>,
    pub last_error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub chat_count: i64,
    pub message_count: i64,
    pub grants: Vec<BotGrant>,
    pub pending_drafts: Vec<OutboundDraft>,
}

#[derive(Serialize)]
struct AccountsResponse {
    accounts: Vec<AccountSummary>,
    bots: Vec<String>,
    bridge_ready: bool,
    bridge_hint: &'static str,
}

#[derive(Deserialize)]
struct CreateAccountBody {
    #[serde(default = "default_mode_str")]
    mode: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    account_handle: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    page_id: Option<String>,
    #[serde(default)]
    browser_bot_id: Option<String>,
    #[serde(default)]
    bridge_url: Option<String>,
    #[serde(default)]
    cdp_url: Option<String>,
    #[serde(default)]
    bridge_token: Option<String>,
    #[serde(default)]
    page_access_token: Option<String>,
    #[serde(default)]
    app_secret: Option<String>,
    #[serde(default)]
    poll_interval_secs: Option<u64>,
    #[serde(default)]
    ingest_groups: Option<bool>,
}

fn default_mode_str() -> String {
    "browser_bridge".to_owned()
}

#[derive(Deserialize)]
struct PatchAccountBody {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    account_handle: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    browser_bot_id: Option<String>,
    #[serde(default)]
    bridge_url: Option<String>,
    #[serde(default)]
    cdp_url: Option<String>,
    #[serde(default)]
    bridge_token: Option<String>,
    #[serde(default)]
    page_access_token: Option<String>,
    #[serde(default)]
    poll_interval_secs: Option<u64>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    ingest_groups: Option<bool>,
}

#[derive(Deserialize)]
struct GrantEntryInput {
    bot_name: String,
    #[serde(default = "default_safe_access")]
    access: String,
    #[serde(default)]
    allow_groups: Option<bool>,
    #[serde(default)]
    chat_allowlist: Option<Vec<String>>,
}

fn default_safe_access() -> String {
    "read_draft".to_owned()
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PutGrantsBody {
    List { grants: Vec<GrantEntryInput> },
    Single(GrantEntryInput),
}

#[derive(Deserialize, Default)]
struct RejectDraftBody {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct ChatsQuery {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct MessagesQuery {
    chat_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct DraftsQuery {
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/api/integrations/messenger/accounts",
            get(list_accounts_http).post(create_account_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}",
            patch(patch_account_http).delete(delete_account_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/connect",
            post(connect_account_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/start",
            post(connect_account_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/status",
            get(status_account_http).post(status_account_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/sync",
            post(sync_account_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/disconnect",
            post(disconnect_account_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/logout",
            post(disconnect_account_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/grants",
            get(get_grants_http).put(put_grants_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/chats",
            get(list_chats_http),
        )
        .route(
            "/api/integrations/messenger/accounts/{id}/messages",
            get(list_messages_http),
        )
        .route("/api/integrations/messenger/drafts", get(list_drafts_http))
        .route(
            "/api/integrations/messenger/drafts/{id}/approve",
            post(approve_draft_http),
        )
        .route(
            "/api/integrations/messenger/drafts/{id}/reject",
            post(reject_draft_http),
        )
        .route(
            "/api/integrations/messenger/drafts/{id}/dismiss",
            post(dismiss_draft_http),
        )
}

// ---------------------------------------------------------------------------
// Validators & helpers
// ---------------------------------------------------------------------------

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

pub(crate) fn validate_label(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_LABEL_CHARS {
        return Err(format!("Label must be 1 to {MAX_LABEL_CHARS} characters."));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Label cannot contain control characters.".to_owned());
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_mode(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "browser_bridge" => Ok("browser_bridge"),
        "page_api" => Ok("page_api"),
        _ => Err("Mode must be 'browser_bridge' or 'page_api'.".to_owned()),
    }
}

pub(crate) fn validate_access(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok("none"),
        "read" => Ok("read"),
        "read_only" => Ok("read_only"),
        "read_draft" => Ok("read_draft"),
        "read_send" => Ok("read_send"),
        "send_only" => Ok("send_only"),
        _ => Err(
            "Access must be one of: none, read, read_only, read_draft, read_send, send_only."
                .to_owned(),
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

pub(crate) fn validate_bridge_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "Bridge URL must be a valid http(s):// URL.".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Bridge URL must use http:// or https://.".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Bridge URL cannot contain embedded credentials.".to_owned());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "Bridge URL must include a host.".to_owned())?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    if parsed.scheme() == "http" && !is_loopback {
        return Err("Non-loopback Bridge URL must use https://.".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn validate_chat_allowlist(raw: Option<Vec<String>>) -> Result<Vec<String>, String> {
    let Some(items) = raw else {
        return Ok(Vec::new());
    };
    if items.len() > MAX_CHAT_ALLOWLIST_LEN {
        return Err(format!(
            "chat_allowlist cannot contain more than {MAX_CHAT_ALLOWLIST_LEN} entries."
        ));
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cid = normalize_thread_id(trimmed)?;
        let key = cid.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(cid);
        }
    }
    Ok(out)
}

fn validate_draft_body(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Message body cannot be empty.".to_owned());
    }
    if trimmed.chars().count() > MAX_DRAFT_BODY_CHARS || trimmed.len() > MAX_DRAFT_BODY_BYTES {
        return Err(format!(
            "Message body exceeds maximum length ({MAX_DRAFT_BODY_CHARS} chars)."
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err("Message body cannot contain control characters.".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn validate_reply_to(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 160 || trimmed.chars().any(char::is_control) {
        return Err("reply_to must be 1 to 160 plain characters.".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn normalize_dedup_body(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_allowlist_json(raw: Option<String>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

fn serialize_allowlist_json(items: &[String]) -> Option<String> {
    if items.is_empty() {
        None
    } else {
        serde_json::to_string(items).ok()
    }
}

fn load_account_grants(db: &Connection, account_id: &str) -> rusqlite::Result<Vec<BotGrant>> {
    let mut stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, chat_allowlist, updated_ms
         FROM messenger_bot_grants
         WHERE account_id = ?1
         ORDER BY lower(bot_name) ASC",
    )?;
    let rows = stmt.query_map([account_id], |r| {
        Ok(BotGrant {
            bot_name: r.get(0)?,
            access: r.get(1)?,
            allow_groups: r.get::<_, i64>(2)? != 0,
            chat_allowlist: parse_allowlist_json(r.get(3)?),
            updated_ms: r.get(4)?,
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
         FROM messenger_drafts
         WHERE account_id = ?1 AND status IN ('pending', 'approved')
         ORDER BY created_ms DESC
         LIMIT 50",
    )?;
    let rows = stmt.query_map([account_id], load_draft_row)?;
    rows.collect()
}

fn load_account_summary(
    db: &Connection,
    mgr: &MessengerManager,
    account_id: &str,
) -> rusqlite::Result<Option<AccountSummary>> {
    let row = db
        .query_row(
            "SELECT id, mode, label, account_handle, display_name, page_id, browser_bot_id,
                    bridge_url, bridge_config_json, vault_token_key, status, enabled, ingest_groups,
                    last_connected_ms, last_sync_ms, last_error, created_ms, updated_ms
             FROM messenger_accounts WHERE id = ?1",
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
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, i64>(11)? != 0,
                    r.get::<_, i64>(12)? != 0,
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
        account_handle,
        display_name,
        page_id,
        browser_bot_id,
        bridge_url_col,
        bridge_json,
        vault_token_key,
        db_status,
        enabled,
        ingest_groups,
        last_connected_ms,
        last_sync_ms,
        db_last_error,
        created_ms,
        updated_ms,
    )) = row
    else {
        return Ok(None);
    };

    let cfg: BridgeConfig = bridge_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let live = mgr.live_state(&id);
    let status = live
        .as_ref()
        .map(|l| l.status.clone())
        .unwrap_or(db_status);
    let last_error = live
        .as_ref()
        .and_then(|l| l.last_error.clone())
        .or(db_last_error);
    let needs_take_control = live
        .as_ref()
        .map(|l| l.needs_take_control)
        .unwrap_or_else(|| matches!(status.as_str(), "needs_login" | "needs_pin"));
    let status_message = live.as_ref().and_then(|l| l.message.clone());

    let chat_count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM messenger_chats WHERE account_id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let message_count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM messenger_messages WHERE account_id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let grants = load_account_grants(db, &id)?;
    let pending_drafts = load_pending_drafts(db, &id)?;

    Ok(Some(AccountSummary {
        id,
        mode,
        label,
        account_handle,
        display_name,
        page_id,
        browser_bot_id: browser_bot_id.or(cfg.browser_bot_id),
        bridge_url: bridge_url_col.or(cfg.bridge_url),
        cdp_url: cfg.cdp_url,
        poll_interval_secs: cfg.poll_interval_secs
            .clamp(MIN_BRIDGE_POLL_INTERVAL_SECS, MAX_BRIDGE_POLL_INTERVAL_SECS),
        status,
        needs_take_control,
        status_message,
        enabled,
        ingest_groups,
        has_credentials: vault_token_key.is_some(),
        bridge_ready: mgr.bridge_ready(),
        last_connected_ms,
        last_sync_ms,
        last_error,
        created_ms,
        updated_ms,
        chat_count,
        message_count,
        grants,
        pending_drafts,
    }))
}

fn list_all_accounts(
    db: &Connection,
    mgr: &MessengerManager,
) -> rusqlite::Result<Vec<AccountSummary>> {
    let mut stmt =
        db.prepare("SELECT id FROM messenger_accounts ORDER BY created_ms ASC, id ASC")?;
    let ids: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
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
    db.prepare("SELECT name FROM bots ORDER BY lower(name) ASC")
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Account HTTP handlers
// ---------------------------------------------------------------------------

async fn list_accounts_http(State(w): State<Workspace>) -> Response {
    let mgr = manager_for(&w.history);
    let db = match w.history.db() {
        Ok(db) => db,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        }
    };
    let accounts = match list_all_accounts(&db, &mgr) {
        Ok(list) => list,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not list Messenger accounts.",
            );
        }
    };
    let bots = list_workspace_bots(&db);
    (
        StatusCode::OK,
        Json(AccountsResponse {
            accounts,
            bots,
            bridge_ready: mgr.bridge_ready(),
            bridge_hint: BROWSER_BRIDGE_HINT,
        }),
    )
        .into_response()
}

async fn create_account_http(
    State(w): State<Workspace>,
    Json(body): Json<CreateAccountBody>,
) -> Response {
    let mode = match validate_mode(&body.mode) {
        Ok(m) => m,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };
    let label = match validate_label(body.label.as_deref().unwrap_or("Messenger")) {
        Ok(l) => l,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };
    let bridge_url = match body
        .bridge_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_bridge_url(raw) {
            Ok(u) => Some(u),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };
    let cdp_url = match body
        .cdp_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_bridge_url(raw) {
            Ok(u) => Some(u),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };
    let browser_bot_id = body
        .browser_bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let poll_interval_secs = body
        .poll_interval_secs
        .unwrap_or(DEFAULT_BRIDGE_POLL_INTERVAL_SECS)
        .clamp(MIN_BRIDGE_POLL_INTERVAL_SECS, MAX_BRIDGE_POLL_INTERVAL_SECS);
    let ingest_groups = body.ingest_groups.unwrap_or(true);

    let id = format!("fb_{}", &random_hex_id()[..16]);
    let vault_key = vault_key_for_account(&id);

    let secret = match mode {
        "browser_bridge" => AccountSecret::BrowserBridge {
            bridge_token: body
                .bridge_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            session_token: None,
        },
        "page_api" => {
            let Some(token) = body
                .page_access_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "page_access_token is required for page_api mode.",
                );
            };
            AccountSecret::PageApi {
                page_access_token: token.to_owned(),
                app_secret: body
                    .app_secret
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            }
        }
        _ => unreachable!(),
    };

    if let Err(err) = save_account_secret(&w.history, w.vault.as_ref(), &vault_key, &secret) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let cfg = BridgeConfig {
        bridge_url: bridge_url.clone(),
        cdp_url,
        browser_bot_id: browser_bot_id.clone(),
        session_mode: "browser_box".to_owned(),
        poll_interval_secs,
        has_session: false,
    };
    let cfg_json = serde_json::to_string(&cfg).ok();
    let ts = now();
    let initial_status = if mode == "page_api" {
        "connected"
    } else {
        "disconnected"
    };

    let mgr = manager_for(&w.history);
    let summary = {
        let db = match w.history.db() {
            Ok(db) => db,
            Err(_) => {
                let _ = delete_account_secret(&w.history, w.vault.as_ref(), &vault_key);
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            }
        };
        if let Err(err) = db.execute(
            "INSERT INTO messenger_accounts
                (id, mode, label, account_handle, display_name, page_id, browser_bot_id,
                 bridge_url, bridge_config_json, vault_token_key, status, enabled,
                 ingest_groups, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12, ?13, ?13)",
            params![
                id,
                mode,
                label,
                body.account_handle.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                body.display_name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                body.page_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                browser_bot_id,
                bridge_url,
                cfg_json,
                vault_key,
                initial_status,
                if ingest_groups { 1 } else { 0 },
                ts,
            ],
        ) {
            let _ = delete_account_secret(&w.history, w.vault.as_ref(), &vault_key);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not create Messenger account: {err}"),
            );
        }
        load_account_summary(&db, &mgr, &id).ok().flatten()
    };

    w.history.notify_changed();
    match summary {
        Some(acc) => (StatusCode::CREATED, Json(json!({ "account": acc }))).into_response(),
        None => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Messenger account created but could not be reloaded.",
        ),
    }
}

async fn patch_account_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<PatchAccountBody>,
) -> Response {
    let mgr = manager_for(&w.history);
    let ts = now();
    let existing = {
        let db = match w.history.db() {
            Ok(db) => db,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            }
        };
        match db
            .query_row(
                "SELECT mode, label, account_handle, display_name, browser_bot_id, bridge_url,
                        bridge_config_json, vault_token_key, status, enabled, ingest_groups
                 FROM messenger_accounts WHERE id = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, i64>(9)? != 0,
                        r.get::<_, i64>(10)? != 0,
                    ))
                },
            )
            .optional()
        {
            Ok(row) => row,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not load Messenger account.",
                );
            }
        }
    };
    let Some((
        mode,
        cur_label,
        cur_handle,
        cur_display,
        cur_bot_id,
        cur_bridge_url,
        cur_cfg_json,
        vault_key,
        cur_status,
        cur_enabled,
        cur_ingest_groups,
    )) = existing
    else {
        return json_error(StatusCode::NOT_FOUND, "Messenger account not found.");
    };

    let mut cfg: BridgeConfig = cur_cfg_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let prev_bot_id = cur_bot_id.clone().or_else(|| cfg.browser_bot_id.clone());
    let prev_bridge_url = cur_bridge_url.clone().or_else(|| cfg.bridge_url.clone());
    let prev_cdp_url = cfg.cdp_url.clone();

    let next_label = match body.label {
        Some(raw) => match validate_label(&raw) {
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => cur_label,
    };
    let next_handle = match body.account_handle {
        Some(raw) => Some(raw.trim().to_owned()).filter(|s| !s.is_empty()),
        None => cur_handle,
    };
    let next_display = match body.display_name {
        Some(raw) => Some(raw.trim().to_owned()).filter(|s| !s.is_empty()),
        None => cur_display,
    };
    let next_bot_id = match body.browser_bot_id {
        Some(raw) => Some(raw.trim().to_owned()).filter(|s| !s.is_empty()),
        None => prev_bot_id.clone(),
    };
    let next_bridge_url = match body.bridge_url {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => match validate_bridge_url(&raw) {
            Ok(v) => Some(v),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => prev_bridge_url.clone(),
    };
    cfg.bridge_url = next_bridge_url.clone();
    cfg.browser_bot_id = next_bot_id.clone();
    if let Some(raw_cdp) = body.cdp_url {
        if raw_cdp.trim().is_empty() {
            cfg.cdp_url = None;
        } else {
            match validate_bridge_url(&raw_cdp) {
                Ok(v) => cfg.cdp_url = Some(v),
                Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
            }
        }
    }
    if let Some(secs) = body.poll_interval_secs {
        cfg.poll_interval_secs =
            secs.clamp(MIN_BRIDGE_POLL_INTERVAL_SECS, MAX_BRIDGE_POLL_INTERVAL_SECS);
    }

    let mut updated_bridge_token: Option<Option<String>> = None;
    if let Some(ref key) = vault_key {
        if mode == "browser_bridge" && body.bridge_token.is_some() {
            let new_tok = body
                .bridge_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let cur_session_tok = match load_account_secret(&w.history, w.vault.as_ref(), key) {
                Ok(existing_secret) => existing_secret.and_then(|s| match s {
                    AccountSecret::BrowserBridge { session_token, .. } => session_token,
                    _ => None,
                }),
                Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
            };
            if let Err(err) = save_account_secret(
                &w.history,
                w.vault.as_ref(),
                key,
                &AccountSecret::BrowserBridge {
                    bridge_token: new_tok.clone(),
                    session_token: cur_session_tok,
                },
            ) {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
            }
            updated_bridge_token = Some(new_tok);
        } else if mode == "page_api"
            && let Some(new_pat) = body
                .page_access_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let cur_app_secret = match load_account_secret(&w.history, w.vault.as_ref(), key) {
                Ok(existing_secret) => existing_secret.and_then(|s| match s {
                    AccountSecret::PageApi { app_secret, .. } => app_secret,
                    _ => None,
                }),
                Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
            };
            if let Err(err) = save_account_secret(
                &w.history,
                w.vault.as_ref(),
                key,
                &AccountSecret::PageApi {
                    page_access_token: new_pat.to_owned(),
                    app_secret: cur_app_secret,
                },
            ) {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
            }
        }
    }

    let next_enabled = body.enabled.unwrap_or(cur_enabled);
    let next_ingest_groups = body.ingest_groups.unwrap_or(cur_ingest_groups);
    let bridge_endpoint_changed = prev_bot_id != next_bot_id
        || prev_cdp_url != cfg.cdp_url
        || prev_bridge_url != next_bridge_url
        || updated_bridge_token.is_some();

    {
        let db = match w.history.db() {
            Ok(db) => db,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            }
        };
        let cfg_json = match serde_json::to_string(&cfg) {
            Ok(s) => s,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not serialize Messenger bridge config.",
                );
            }
        };
        if let Err(err) = db.execute(
            "UPDATE messenger_accounts
             SET label = ?2, account_handle = ?3, display_name = ?4, browser_bot_id = ?5,
                 bridge_url = ?6, bridge_config_json = ?7, enabled = ?8, ingest_groups = ?9,
                 updated_ms = ?10
             WHERE id = ?1",
            params![
                id,
                next_label,
                next_handle,
                next_display,
                next_bot_id,
                next_bridge_url,
                cfg_json,
                if next_enabled { 1 } else { 0 },
                if next_ingest_groups { 1 } else { 0 },
                ts,
            ],
        ) {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not update Messenger account: {err}"),
            );
        }
    }

    if !next_enabled {
        mgr.stop_poller(&id);
    } else if mode == "browser_bridge" {
        let session_active = cur_status != "disconnected"
            || mgr.live_state(&id).is_some()
            || mgr.has_poller(&id);
        if bridge_endpoint_changed && session_active {
            let token = match updated_bridge_token {
                Some(tok) => tok,
                None => match vault_key.as_deref() {
                    Some(k) => load_account_secret(&w.history, w.vault.as_ref(), k)
                        .ok()
                        .flatten()
                        .and_then(|sec| match sec {
                            AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                            _ => None,
                        }),
                    None => None,
                },
            };
            let refresh_ts = now();
            match mgr.bridge_start(&id, &cfg, token.as_deref()).await {
                Ok(outcome) => {
                    if let Ok(db) = w.history.db() {
                        if let Err(err) = db.execute(
                            "UPDATE messenger_accounts
                             SET status = ?2,
                                 display_name = COALESCE(?3, display_name),
                                 account_handle = COALESCE(?4, account_handle),
                                 last_connected_ms = CASE WHEN ?2 = 'connected' THEN ?5 ELSE last_connected_ms END,
                                 last_error = ?6,
                                 updated_ms = ?5
                             WHERE id = ?1",
                            params![
                                id,
                                outcome.status,
                                outcome.display_name,
                                outcome.account_handle,
                                refresh_ts,
                                outcome.last_error,
                            ],
                        ) {
                            return json_error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("Could not update Messenger session status: {err}"),
                            );
                        }
                    }
                }
                Err(err) => {
                    mgr.set_live_state(
                        &id,
                        LiveState {
                            status: "error".into(),
                            last_error: Some(err.clone()),
                            needs_take_control: false,
                            message: Some(err.clone()),
                        },
                    );
                    if let Ok(db) = w.history.db() {
                        let _ = db.execute(
                            "UPDATE messenger_accounts
                             SET status = 'error', last_error = ?2, updated_ms = ?3
                             WHERE id = ?1",
                            params![id, err, refresh_ts],
                        );
                    }
                }
            }
        }
        if (!cur_enabled && next_enabled) || (bridge_endpoint_changed && session_active) {
            mgr.start_poller(&id, w.vault.clone());
        }
    }

    let summary = {
        let db = match w.history.db() {
            Ok(db) => db,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            }
        };
        match load_account_summary(&db, &mgr, &id) {
            Ok(acc) => acc,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not reload Messenger account.",
                );
            }
        }
    };

    w.history.notify_changed();
    match summary {
        Some(acc) => (StatusCode::OK, Json(json!({ "account": acc }))).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "Messenger account not found."),
    }
}

async fn delete_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);

    let meta = {
        let db = match w.history.db() {
            Ok(db) => db,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            }
        };
        match db
            .query_row(
                "SELECT mode, vault_token_key, bridge_url, browser_bot_id, bridge_config_json
                 FROM messenger_accounts WHERE id = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()
        {
            Ok(row) => row,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not load Messenger account.",
                );
            }
        }
    };
    let Some((mode, vault_key, burl, bbot, bjson)) = meta else {
        return json_error(StatusCode::NOT_FOUND, "Messenger account not found.");
    };

    mgr.stop_poller(&id);
    mgr.clear_live_state(&id);

    if mode == "browser_bridge" {
        let mut cfg: BridgeConfig = bjson
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        if cfg.bridge_url.is_none() {
            cfg.bridge_url = burl;
        }
        if cfg.browser_bot_id.is_none() {
            cfg.browser_bot_id = bbot;
        }
        let token = vault_key.as_deref().and_then(|k| {
            load_account_secret(&w.history, w.vault.as_ref(), k)
                .ok()
                .flatten()
                .and_then(|sec| match sec {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    _ => None,
                })
        });
        mgr.bridge_logout_remote(&id, &cfg, token.as_deref()).await;
    }

    if let Some(ref key) = vault_key
        && let Err(err) = delete_account_secret(&w.history, w.vault.as_ref(), key)
    {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let db = match w.history.db() {
        Ok(db) => db,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        }
    };
    if let Err(err) = db.execute("DELETE FROM messenger_accounts WHERE id = ?1", [&id]) {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not delete Messenger account: {err}"),
        );
    }
    w.history.notify_changed();
    (StatusCode::OK, Json(json!({ "ok": true, "deleted_id": id }))).into_response()
}

async fn connect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    let row = {
        let db = match w.history.db() {
            Ok(db) => db,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            }
        };
        db.query_row(
            "SELECT mode, vault_token_key, bridge_url, browser_bot_id, bridge_config_json
             FROM messenger_accounts WHERE id = ?1",
            [&id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
    };
    let Some((mode, vault_key, burl, bbot, bjson)) = row else {
        return json_error(StatusCode::NOT_FOUND, "Messenger account not found.");
    };
    if mode != "browser_bridge" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Connect is only needed for browser_bridge accounts.",
        );
    }

    let mut cfg: BridgeConfig = bjson
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    if cfg.bridge_url.is_none() {
        cfg.bridge_url = burl;
    }
    if cfg.browser_bot_id.is_none() {
        cfg.browser_bot_id = bbot;
    }
    let token = vault_key.as_deref().and_then(|k| {
        load_account_secret(&w.history, w.vault.as_ref(), k)
            .ok()
            .flatten()
            .and_then(|sec| match sec {
                AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                _ => None,
            })
    });

    match mgr.bridge_start(&id, &cfg, token.as_deref()).await {
        Ok(outcome) => {
            let ts = now();
            let summary = if let Ok(db) = w.history.db() {
                let _ = db.execute(
                    "UPDATE messenger_accounts
                     SET enabled = 1, status = ?2,
                         display_name = COALESCE(?3, display_name),
                         account_handle = COALESCE(?4, account_handle),
                         last_connected_ms = CASE WHEN ?2 = 'connected' THEN ?5 ELSE last_connected_ms END,
                         last_error = ?6,
                         updated_ms = ?5
                     WHERE id = ?1",
                    params![
                        id,
                        outcome.status,
                        outcome.display_name,
                        outcome.account_handle,
                        ts,
                        outcome.last_error,
                    ],
                );
                load_account_summary(&db, &mgr, &id).ok().flatten()
            } else {
                None
            };
            mgr.start_poller(&id, w.vault.clone());
            w.history.notify_changed();
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "status": outcome.status,
                    "needs_take_control": outcome.needs_take_control,
                    "message": outcome.message,
                    "account": summary,
                })),
            )
                .into_response()
        }
        Err(err) => {
            let ts = now();
            if let Ok(db) = w.history.db() {
                let _ = db.execute(
                    "UPDATE messenger_accounts SET status = 'error', last_error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![id, err, ts],
                );
            }
            json_error(StatusCode::BAD_GATEWAY, err)
        }
    }
}

async fn status_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    let _ = mgr.poll_bridge_once(&id, w.vault.as_ref()).await;
    let db = match w.history.db() {
        Ok(db) => db,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        }
    };
    match load_account_summary(&db, &mgr, &id) {
        Ok(Some(acc)) => (StatusCode::OK, Json(json!({ "account": acc }))).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "Messenger account not found."),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not load Messenger account status.",
        ),
    }
}

async fn sync_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    match mgr.sync_bridge_once(&id, w.vault.as_ref()).await {
        Ok(outcome) => {
            let summary = w
                .history
                .db()
                .ok()
                .and_then(|db| load_account_summary(&db, &mgr, &id).ok().flatten());
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "synced_chats": outcome.synced_chats,
                    "synced_messages": outcome.synced_messages,
                    "triggered_events": outcome.triggered_events,
                    "account": summary,
                })),
            )
                .into_response()
        }
        Err(err) => {
            let status_code = if err.contains("not found") {
                StatusCode::NOT_FOUND
            } else if err.contains("PIN") || err.contains("login") || err.contains("sign in") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_GATEWAY
            };
            json_error(status_code, err)
        }
    }
}

async fn disconnect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    mgr.stop_poller(&id);
    mgr.clear_live_state(&id);

    let meta = {
        let db = match w.history.db() {
            Ok(db) => db,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open workspace history.",
                );
            }
        };
        db.query_row(
            "SELECT mode, vault_token_key, bridge_url, browser_bot_id, bridge_config_json
             FROM messenger_accounts WHERE id = ?1",
            [&id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
    };
    let Some((mode, vault_key, burl, bbot, bjson)) = meta else {
        return json_error(StatusCode::NOT_FOUND, "Messenger account not found.");
    };

    if mode == "browser_bridge" {
        let mut cfg: BridgeConfig = bjson
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        if cfg.bridge_url.is_none() {
            cfg.bridge_url = burl;
        }
        if cfg.browser_bot_id.is_none() {
            cfg.browser_bot_id = bbot;
        }
        let token = vault_key.as_deref().and_then(|k| {
            load_account_secret(&w.history, w.vault.as_ref(), k)
                .ok()
                .flatten()
                .and_then(|sec| match sec {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    _ => None,
                })
        });
        mgr.bridge_logout_remote(&id, &cfg, token.as_deref()).await;
    }

    let ts = now();
    let summary = if let Ok(db) = w.history.db() {
        let _ = db.execute(
            "UPDATE messenger_accounts
             SET enabled = 0, status = 'disconnected', last_error = NULL, updated_ms = ?2
             WHERE id = ?1",
            params![id, ts],
        );
        load_account_summary(&db, &mgr, &id).ok().flatten()
    } else {
        None
    };
    w.history.notify_changed();
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "status": "disconnected", "account": summary })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Grants, Chats, Messages, Drafts HTTP handlers
// ---------------------------------------------------------------------------

async fn get_grants_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let db = match w.history.db() {
        Ok(db) => db,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        }
    };
    let exists: bool = db
        .query_row("SELECT 1 FROM messenger_accounts WHERE id = ?1", [&id], |_| {
            Ok(())
        })
        .optional()
        .ok()
        .flatten()
        .is_some();
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "Messenger account not found.");
    }
    match load_account_grants(&db, &id) {
        Ok(grants) => (StatusCode::OK, Json(json!({ "grants": grants }))).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not load Messenger grants.",
        ),
    }
}

async fn put_grants_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<PutGrantsBody>,
) -> Response {
    let entries = match body {
        PutGrantsBody::List { grants } => grants,
        PutGrantsBody::Single(one) => vec![one],
    };
    let ts = now();
    let mut db = match w.history.db() {
        Ok(db) => db,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        }
    };
    let tx = match db.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not start grants transaction.",
            );
        }
    };
    let exists: bool = match tx
        .query_row("SELECT 1 FROM messenger_accounts WHERE id = ?1", [&id], |_| {
            Ok(())
        })
        .optional()
    {
        Ok(opt) => opt.is_some(),
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not verify Messenger account.",
            );
        }
    };
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "Messenger account not found.");
    }

    for entry in entries {
        let bot_name = entry.bot_name.trim();
        if bot_name.is_empty() || bot_name.chars().count() > 80 || bot_name.chars().any(char::is_control) {
            return json_error(
                StatusCode::BAD_REQUEST,
                "bot_name must be 1 to 80 plain characters.",
            );
        }
        let access = match validate_access(&entry.access) {
            Ok(a) => a,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        };
        let allowlist = match validate_chat_allowlist(entry.chat_allowlist) {
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        };
        let allow_groups = entry.allow_groups.unwrap_or(false);
        if access == "none" {
            if let Err(err) = tx.execute(
                "DELETE FROM messenger_bot_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![id, bot_name],
            ) {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not remove Messenger grant: {err}"),
                );
            }
        } else {
            let allowlist_json = serialize_allowlist_json(&allowlist);
            if let Err(err) = tx.execute(
                "DELETE FROM messenger_bot_grants WHERE account_id = ?1 AND lower(bot_name) = lower(?2) AND bot_name != ?2",
                params![id, bot_name],
            ) {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not normalize Messenger grant: {err}"),
                );
            }
            if let Err(err) = tx.execute(
                "INSERT INTO messenger_bot_grants (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                    access = excluded.access,
                    allow_groups = excluded.allow_groups,
                    chat_allowlist = excluded.chat_allowlist,
                    updated_ms = excluded.updated_ms",
                params![
                    id,
                    bot_name,
                    access,
                    if allow_groups { 1 } else { 0 },
                    allowlist_json,
                    ts,
                ],
            ) {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not save Messenger grant: {err}"),
                );
            }
        }
    }
    if tx.commit().is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit Messenger grants.",
        );
    }
    w.history.notify_changed();
    let grants = match load_account_grants(&db, &id) {
        Ok(g) => g,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reload Messenger grants.",
            );
        }
    };
    (StatusCode::OK, Json(json!({ "grants": grants }))).into_response()
}

async fn list_chats_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(q): Query<ChatsQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(DEFAULT_CHATS_LIMIT).clamp(1, MAX_CHATS_LIMIT) as i64;
    let db = match w.history.db() {
        Ok(db) => db,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        }
    };
    let mut stmt = match db.prepare(
        "SELECT chat_id, chat_type, title, is_group, last_message_ms, last_inbound_ms, unread_count
         FROM messenger_chats
         WHERE account_id = ?1
         ORDER BY COALESCE(last_message_ms, 0) DESC, chat_id ASC
         LIMIT ?2",
    ) {
        Ok(s) => s,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not query Messenger chats.",
            );
        }
    };
    let chats: Vec<Value> = stmt
        .query_map(params![id, limit], |r| {
            Ok(json!({
                "chat_id": r.get::<_, String>(0)?,
                "chat_type": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "is_group": r.get::<_, i64>(3)? != 0,
                "last_message_ms": r.get::<_, Option<i64>>(4)?,
                "last_inbound_ms": r.get::<_, Option<i64>>(5)?,
                "unread_count": r.get::<_, i64>(6)?,
            }))
        })
        .and_then(|rows| rows.collect())
        .unwrap_or_default();
    (StatusCode::OK, Json(json!({ "chats": chats }))).into_response()
}

async fn list_messages_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(q): Query<MessagesQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(DEFAULT_READ_LIMIT).clamp(1, MAX_READ_LIMIT) as i64;
    let db = match w.history.db() {
        Ok(db) => db,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        }
    };
    let messages: Vec<Value> = if let Some(chat_id) = q.chat_id.as_deref().filter(|s| !s.trim().is_empty()) {
        db.prepare(
            "SELECT id, chat_id, sender_id, sender_name, from_me, body, media_type, reply_to_message_id, timestamp_ms
             FROM messenger_messages
             WHERE account_id = ?1 AND chat_id = ?2
             ORDER BY timestamp_ms DESC
             LIMIT ?3",
        )
        .and_then(|mut s| {
            s.query_map(params![id, chat_id, limit], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "chat_id": r.get::<_, String>(1)?,
                    "sender_id": r.get::<_, String>(2)?,
                    "sender_name": r.get::<_, String>(3)?,
                    "from_me": r.get::<_, i64>(4)? != 0,
                    "body": r.get::<_, String>(5)?,
                    "media_type": r.get::<_, Option<String>>(6)?,
                    "reply_to_message_id": r.get::<_, Option<String>>(7)?,
                    "timestamp_ms": r.get::<_, i64>(8)?,
                }))
            })?
            .collect()
        })
        .unwrap_or_default()
    } else {
        db.prepare(
            "SELECT id, chat_id, sender_id, sender_name, from_me, body, media_type, reply_to_message_id, timestamp_ms
             FROM messenger_messages
             WHERE account_id = ?1
             ORDER BY timestamp_ms DESC
             LIMIT ?2",
        )
        .and_then(|mut s| {
            s.query_map(params![id, limit], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "chat_id": r.get::<_, String>(1)?,
                    "sender_id": r.get::<_, String>(2)?,
                    "sender_name": r.get::<_, String>(3)?,
                    "from_me": r.get::<_, i64>(4)? != 0,
                    "body": r.get::<_, String>(5)?,
                    "media_type": r.get::<_, Option<String>>(6)?,
                    "reply_to_message_id": r.get::<_, Option<String>>(7)?,
                    "timestamp_ms": r.get::<_, i64>(8)?,
                }))
            })?
            .collect()
        })
        .unwrap_or_default()
    };
    (StatusCode::OK, Json(json!({ "messages": messages }))).into_response()
}

async fn list_drafts_http(
    State(w): State<Workspace>,
    Query(q): Query<DraftsQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 200) as i64;
    let db = match w.history.db() {
        Ok(db) => db,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.",
            );
        }
    };
    let mut sql = String::from(
        "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
         FROM messenger_drafts WHERE 1=1",
    );
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(acc) = q.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        sql.push_str(" AND account_id = ?");
        args.push(rusqlite::types::Value::Text(acc.to_owned()));
    }
    if let Some(st) = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        sql.push_str(" AND status = ?");
        args.push(rusqlite::types::Value::Text(st.to_owned()));
    }
    sql.push_str(" ORDER BY created_ms DESC LIMIT ?");
    args.push(rusqlite::types::Value::Integer(limit));

    let drafts: Vec<OutboundDraft> = db
        .prepare(&sql)
        .and_then(|mut s| {
            s.query_map(rusqlite::params_from_iter(args), load_draft_row)?
                .collect()
        })
        .unwrap_or_default();
    (StatusCode::OK, Json(json!({ "drafts": drafts }))).into_response()
}

async fn approve_draft_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let mgr = manager_for(&w.history);
    match approve_draft(&w.history, w.vault.as_ref(), &mgr, &id).await {
        Ok(draft) => (StatusCode::OK, Json(json!({ "draft": draft }))).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn reject_draft_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Option<Json<RejectDraftBody>>,
) -> Response {
    let reason = body.and_then(|Json(b)| b.reason);
    match reject_draft(&w.history, &id, reason.as_deref(), false) {
        Ok(draft) => (StatusCode::OK, Json(json!({ "draft": draft }))).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn dismiss_draft_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Option<Json<RejectDraftBody>>,
) -> Response {
    let reason = body.and_then(|Json(b)| b.reason);
    match reject_draft(&w.history, &id, reason.as_deref(), true) {
        Ok(draft) => (StatusCode::OK, Json(json!({ "draft": draft }))).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

// ---------------------------------------------------------------------------
// Outbound send guards (10/hr total, 3/hr per chat, 10m dedup) & Draft lifecycle
// ---------------------------------------------------------------------------

fn check_send_guards(
    db: &Connection,
    account_id: &str,
    chat_id: &str,
    body: &str,
    now_ms: i64,
    exclude_draft_id: Option<&str>,
) -> Result<(), String> {
    let rate_since = now_ms.saturating_sub(RATE_LIMIT_WINDOW_MS);
    let total_sent: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM messenger_drafts
             WHERE account_id = ?1 AND status = 'sent' AND sent_ms >= ?2",
            params![account_id, rate_since],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if total_sent >= RATE_LIMIT_TOTAL_PER_HOUR {
        return Err(format!(
            "Messenger rate limit reached ({RATE_LIMIT_TOTAL_PER_HOUR} messages/hour per account). Try again later."
        ));
    }

    let chat_sent: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM messenger_drafts
             WHERE account_id = ?1 AND chat_id = ?2 AND status = 'sent' AND sent_ms >= ?3",
            params![account_id, chat_id, rate_since],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if chat_sent >= RATE_LIMIT_PER_CHAT_PER_HOUR {
        return Err(format!(
            "Messenger per-chat rate limit reached ({RATE_LIMIT_PER_CHAT_PER_HOUR} messages/hour to this chat). Try again later."
        ));
    }

    let dedup_since = now_ms.saturating_sub(DEDUP_WINDOW_MS);
    let norm = normalize_dedup_body(body);
    let mut stmt = db
        .prepare(
            "SELECT id, body FROM messenger_drafts
             WHERE account_id = ?1 AND chat_id = ?2
               AND status IN ('pending', 'approved', 'sent')
               AND COALESCE(sent_ms, created_ms) >= ?3",
        )
        .map_err(|_| "Could not check Messenger duplicate send guard.".to_owned())?;
    let rows = stmt
        .query_map(params![account_id, chat_id, dedup_since], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|_| "Could not read Messenger recent drafts.".to_owned())?;
    for row in rows.flatten() {
        if exclude_draft_id.is_some_and(|ex| ex == row.0) {
            continue;
        }
        if normalize_dedup_body(&row.1) == norm {
            return Err(
                "Duplicate Messenger message to this chat within the last 10 minutes was blocked."
                    .to_owned(),
            );
        }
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
            "SELECT id, bot_name, chat_id FROM messenger_drafts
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
                "UPDATE messenger_drafts
                 SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                 WHERE id = ?1 AND status = 'pending'",
                params![draft_id, reason, now_ms],
            )?;
            let notice = format!(
                "[From SwarmHub] Messenger draft #{draft_id} to {chat_id} was NOT sent: {reason}"
            );
            notify_bot_draft_outcome(db, &bot_name, &notice, now_ms);
            return Ok(());
        }
        match validate_draft_body(raw_edited) {
            Ok(body) => Some(body),
            Err(reason) => {
                db.execute(
                    "UPDATE messenger_drafts
                     SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![draft_id, reason, now_ms],
                )?;
                let notice = format!(
                    "[From SwarmHub] Messenger draft #{draft_id} to {chat_id} was NOT sent: {reason}"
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
            "UPDATE messenger_drafts
             SET status = 'approved', body = ?2, decided_by = 'operator', error = NULL, updated_ms = ?3
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, final_body, now_ms],
        )?;
    } else {
        db.execute(
            "UPDATE messenger_drafts
             SET status = 'approved', decided_by = 'operator', error = NULL, updated_ms = ?2
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, now_ms],
        )?;
    }
    Ok(())
}

pub(crate) fn ready_approved_draft_ids(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT id FROM messenger_drafts
         WHERE status = 'approved' AND error IS NULL
         ORDER BY updated_ms ASC, created_ms ASC",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}

async fn execute_claimed_draft(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<MessengerManager>,
    draft_id: &str,
    decided_by: &str,
    close_card: bool,
    claim_mode: DraftClaimMode,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let dispatch_guard = DraftDispatchGuard::acquire(draft_id).ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "Messenger draft is already being dispatched.".to_owned(),
        )
    })?;

    let ts = now();
    let draft: OutboundDraft = {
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
                    "Could not start Messenger draft approval transaction.".to_owned(),
                )
            })?;
        let found: Option<OutboundDraft> = tx
            .query_row(
                "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                        status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
                 FROM messenger_drafts WHERE id = ?1",
                [draft_id],
                load_draft_row,
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read Messenger draft.".to_owned(),
                )
            })?;
        let Some(draft) = found else {
            return Err((StatusCode::NOT_FOUND, "Messenger draft not found.".to_owned()));
        };

        let expected_status = match claim_mode {
            DraftClaimMode::Pending => "pending",
            DraftClaimMode::StagedApproved => "approved",
        };
        if draft.status != expected_status {
            return Err((
                StatusCode::CONFLICT,
                format!("Messenger draft is '{}' and cannot be approved.", draft.status),
            ));
        }
        if claim_mode == DraftClaimMode::StagedApproved
            && draft.error.as_deref().is_some_and(|e| !e.trim().is_empty())
        {
            return Err((
                StatusCode::CONFLICT,
                "Messenger draft is already in flight or needs manual review.".to_owned(),
            ));
        }

        if let Err(guard_err) = check_send_guards(
            &tx,
            &draft.account_id,
            &draft.chat_id,
            &draft.body,
            ts,
            Some(&draft.id),
        ) {
            if claim_mode == DraftClaimMode::StagedApproved {
                let _ = tx.execute(
                    "UPDATE messenger_drafts SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![draft.id, guard_err, ts],
                );
                let notice = format!(
                    "[From SwarmHub] Messenger draft #{} to {} was NOT sent: {guard_err}",
                    draft.id, draft.chat_id
                );
                notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, ts);
                let _ = tx.commit();
            }
            return Err((StatusCode::TOO_MANY_REQUESTS, guard_err));
        }

        let changed = tx
            .execute(
                "UPDATE messenger_drafts
                 SET status = 'approved', decided_by = ?2, error = ?3, updated_ms = ?4
                 WHERE id = ?1 AND status = ?5",
                params![draft.id, decided_by, IN_FLIGHT_ERROR, ts, expected_status],
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not claim Messenger draft.".to_owned(),
                )
            })?;
        if changed != 1 {
            return Err((
                StatusCode::CONFLICT,
                "Messenger draft state changed concurrently.".to_owned(),
            ));
        }
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit Messenger draft claim.".to_owned(),
            )
        })?;
        draft
    };

    dispatch_claimed_draft(dispatch_guard, history, vault, mgr, draft, close_card).await
}

async fn dispatch_claimed_draft(
    _dispatch_guard: DraftDispatchGuard,
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<MessengerManager>,
    draft: OutboundDraft,
    close_card: bool,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let send_res = mgr
        .send_message_for_account(
            &draft.account_id,
            vault,
            &draft.chat_id,
            &draft.body,
            draft.reply_to.as_deref(),
        )
        .await;

    let done_ts = now();
    let updated: OutboundDraft = {
        let mut db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history after send.".to_owned(),
            )
        })?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not record Messenger send result.".to_owned(),
                )
            })?;
        match send_res {
            Ok(provider_msg_id) => {
                let _ = tx.execute(
                    "UPDATE messenger_drafts
                     SET status = 'sent', provider_msg_id = ?2, sent_ms = ?3, error = NULL, updated_ms = ?3
                     WHERE id = ?1",
                    params![draft.id, provider_msg_id, done_ts],
                );
                let _ = upsert_message_row(
                    &tx,
                    &draft.account_id,
                    &IngestMessage {
                        id: provider_msg_id.clone(),
                        chat_id: draft.chat_id.clone(),
                        chat_type: if chat_is_group(&tx, &draft.account_id, &draft.chat_id) {
                            "group".to_owned()
                        } else {
                            "user".to_owned()
                        },
                        chat_title: if draft.recipient_name.is_empty() {
                            draft.chat_id.clone()
                        } else {
                            draft.recipient_name.clone()
                        },
                        is_group: chat_is_group(&tx, &draft.account_id, &draft.chat_id),
                        sender_id: "me".to_owned(),
                        sender_name: "You".to_owned(),
                        from_me: true,
                        body: draft.body.clone(),
                        media_type: None,
                        reply_to_message_id: draft.reply_to.clone(),
                        timestamp_ms: done_ts,
                        raw_json: None,
                    },
                    true,
                );
                if close_card
                    && let Some(card_id) = draft.card_id.as_deref().and_then(|s| s.parse::<i64>().ok())
                {
                    let _ = bots::card_life::close_draft_card(
                        &tx,
                        done_ts,
                        card_id,
                        "answered",
                        Some("Sent via Messenger"),
                    );
                }
                let notice = format!(
                    "[From SwarmHub] Messenger draft #{} to {} was sent (message_id: {provider_msg_id}).",
                    draft.id, draft.chat_id
                );
                notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, done_ts);
            }
            Err(SendError::NotSent(reason)) => {
                let _ = tx.execute(
                    "UPDATE messenger_drafts
                     SET status = 'failed', error = ?2, updated_ms = ?3
                     WHERE id = ?1",
                    params![draft.id, reason, done_ts],
                );
                if close_card
                    && let Some(card_id) = draft.card_id.as_deref().and_then(|s| s.parse::<i64>().ok())
                {
                    let _ = bots::card_life::close_draft_card(
                        &tx,
                        done_ts,
                        card_id,
                        "cancelled",
                        Some(&reason),
                    );
                }
                let notice = format!(
                    "[From SwarmHub] Messenger draft #{} to {} failed: {reason}",
                    draft.id, draft.chat_id
                );
                notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, done_ts);
                let _ = tx.commit();
                history.notify_changed();
                return Err((StatusCode::BAD_GATEWAY, reason));
            }
            Err(SendError::Unconfirmed(reason)) => {
                let err_msg = format!("{UNCONFIRMED_ERROR} ({reason})");
                let _ = tx.execute(
                    "UPDATE messenger_drafts
                     SET status = 'approved', error = ?2, updated_ms = ?3
                     WHERE id = ?1",
                    params![draft.id, err_msg, done_ts],
                );
                let notice = format!(
                    "[From SwarmHub] Messenger draft #{} to {}: {err_msg}",
                    draft.id, draft.chat_id
                );
                notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, done_ts);
                let _ = tx.commit();
                history.notify_changed();
                return Err((StatusCode::BAD_GATEWAY, err_msg));
            }
        }
        let reloaded = tx
            .query_row(
                "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                        status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
                 FROM messenger_drafts WHERE id = ?1",
                [&draft.id],
                load_draft_row,
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not reload sent Messenger draft.".to_owned(),
                )
            })?;
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit Messenger send result.".to_owned(),
            )
        })?;
        reloaded
    };

    history.notify_changed();
    bots::desk::kick();
    Ok(updated)
}

pub(crate) async fn approve_draft(
    history: &History,
    vault: Option<&Vault>,
    mgr: &Arc<MessengerManager>,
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
    mgr: &Arc<MessengerManager>,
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
            "Messenger draft is already being dispatched.".to_owned(),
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
                "Could not start Messenger draft rejection transaction.".to_owned(),
            )
        })?;
    let draft: Option<OutboundDraft> = tx
        .query_row(
            "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                    status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
             FROM messenger_drafts WHERE id = ?1",
            [draft_id],
            load_draft_row,
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read Messenger draft.".to_owned(),
            )
        })?;
    let Some(draft) = draft else {
        return Err((StatusCode::NOT_FOUND, "Messenger draft not found.".to_owned()));
    };
    let has_error = draft.error.as_deref().is_some_and(|e| !e.trim().is_empty());
    let can_transition = draft.status == "pending"
        || (dismiss_approved && draft.status == "approved" && has_error);
    if !can_transition {
        return Err((
            StatusCode::CONFLICT,
            format!("Messenger draft is '{}' and cannot be rejected.", draft.status),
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
    tx.execute(
        "UPDATE messenger_drafts
         SET status = ?2, decided_by = 'operator', error = COALESCE(?3, error), updated_ms = ?4
         WHERE id = ?1 AND status = ?5",
        params![draft.id, next_status, note, ts, draft.status],
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not update Messenger draft.".to_owned(),
        )
    })?;
    if let Some(card_id) = draft.card_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
        let _ = bots::card_life::close_draft_card(
            &tx,
            ts,
            card_id,
            "cancelled",
            note.as_deref().or(Some("Rejected by operator")),
        );
    }
    let notice = match note {
        Some(ref r) => format!(
            "[From SwarmHub] Messenger draft #{} to {} was {next_status}: {r}",
            draft.id, draft.chat_id
        ),
        None => format!(
            "[From SwarmHub] Messenger draft #{} to {} was {next_status}.",
            draft.id, draft.chat_id
        ),
    };
    notify_bot_draft_outcome(&tx, &draft.bot_name, &notice, ts);
    let updated = tx
        .query_row(
            "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                    status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
             FROM messenger_drafts WHERE id = ?1",
            [&draft.id],
            load_draft_row,
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reload Messenger draft.".to_owned(),
            )
        })?;
    tx.commit().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not commit Messenger draft rejection.".to_owned(),
        )
    })?;
    history.notify_changed();
    bots::desk::kick();
    Ok(updated)
}

// ---------------------------------------------------------------------------
// Bot grant resolution, search, and approval card creation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequiredCapability {
    Read,
    Draft,
    DirectSend,
}

#[derive(Clone, Debug)]
struct ResolvedGrant {
    account_id: String,
    account_label: String,
    access: String,
    allow_groups: bool,
    chat_allowlist: Vec<String>,
}

impl ResolvedGrant {
    fn chat_allowed(&self, chat_id: &str, is_group: bool) -> Result<(), String> {
        if is_group && !self.allow_groups {
            return Err("Group Messenger chats are not permitted for this bot.".to_owned());
        }
        if !self.chat_allowlist.is_empty()
            && !self
                .chat_allowlist
                .iter()
                .any(|c| c.eq_ignore_ascii_case(chat_id))
        {
            return Err(format!(
                "Messenger chat `{chat_id}` is not in this bot's chat allowlist."
            ));
        }
        Ok(())
    }
}

fn bot_grant_match_rank(
    grant_bot: &str,
    bot_name: &str,
    bot_id: Option<&str>,
    bot_agent_name: Option<&str>,
) -> Option<u8> {
    if grant_bot.eq_ignore_ascii_case(bot_name) {
        Some(0)
    } else if bot_id.is_some_and(|id| !id.is_empty() && grant_bot.eq_ignore_ascii_case(id)) {
        Some(1)
    } else if bot_agent_name
        .is_some_and(|a| !a.is_empty() && grant_bot.eq_ignore_ascii_case(a))
    {
        Some(2)
    } else {
        None
    }
}

fn resolve_bot_grant(
    db: &Connection,
    bot: &Bot,
    requested_account: Option<&str>,
    required: RequiredCapability,
) -> Result<ResolvedGrant, String> {
    let mut stmt = db
        .prepare(
            "SELECT a.id, a.label, a.account_handle, a.display_name, a.page_id,
                    g.bot_name, g.access, g.allow_groups, g.chat_allowlist
             FROM messenger_bot_grants g
             JOIN messenger_accounts a ON a.id = g.account_id
             WHERE a.enabled = 1
               AND (
                   lower(g.bot_name) = lower(?1)
                   OR lower(g.bot_name) = lower(?2)
                   OR lower(g.bot_name) = lower(?3)
               )
             ORDER BY a.created_ms ASC, a.id ASC",
        )
        .map_err(|_| "Could not query Messenger bot grants.".to_owned())?;

    let raw_rows: Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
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
                r.get(6)?,
                r.get::<_, i64>(7)? != 0,
                parse_allowlist_json(r.get(8)?),
            ))
        })
        .map_err(|_| "Could not read Messenger bot grants.".to_owned())?
        .collect::<rusqlite::Result<_>>()
        .map_err(|_| "Could not read Messenger bot grants.".to_owned())?;

    let mut dedup: HashMap<String, (u8, ResolvedGrant, Vec<String>)> = HashMap::new();
    for (id, label, handle, display, page_id, gbot, access, allow_groups, allowlist) in raw_rows {
        let Some(rank) = bot_grant_match_rank(&gbot, &bot.name, Some(&bot.id), Some(&bot.agent_name))
        else {
            continue;
        };
        let aliases: Vec<String> = [Some(id.clone()), Some(label.clone()), handle, display, page_id]
            .into_iter()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .collect();
        let grant = ResolvedGrant {
            account_id: id.clone(),
            account_label: label,
            access,
            allow_groups,
            chat_allowlist: allowlist,
        };
        match dedup.get(&id) {
            Some((prev_rank, _, _)) if *prev_rank <= rank => {}
            _ => {
                dedup.insert(id, (rank, grant, aliases));
            }
        }
    }

    let mut matching: Vec<ResolvedGrant> = dedup
        .into_values()
        .filter(|(_, g, aliases)| {
            let cap_ok = match required {
                RequiredCapability::Read => access_allows_read(&g.access),
                RequiredCapability::Draft => access_allows_draft(&g.access),
                RequiredCapability::DirectSend => access_allows_direct_send(&g.access),
            };
            if !cap_ok {
                return false;
            }
            if let Some(wanted) = requested_account.map(str::trim).filter(|s| !s.is_empty()) {
                aliases.iter().any(|a| a.eq_ignore_ascii_case(wanted))
            } else {
                true
            }
        })
        .map(|(_, g, _)| g)
        .collect();
    matching.sort_by(|a, b| a.account_id.cmp(&b.account_id));

    match matching.len() {
        0 => {
            let action = match required {
                RequiredCapability::Read => "read",
                RequiredCapability::Draft => "draft",
                RequiredCapability::DirectSend => "send directly on",
            };
            Err(format!(
                "Bot `{}` does not have permission to {action} Messenger messages.",
                bot.name
            ))
        }
        1 => Ok(matching.remove(0)),
        _ => {
            let ids: Vec<String> = matching
                .iter()
                .map(|g| format!("{} ({})", g.account_label, g.account_id))
                .collect();
            Err(format!(
                "Multiple Messenger accounts match ({}). Specify `account_id`.",
                ids.join(", ")
            ))
        }
    }
}

pub(crate) fn chat_is_group(db: &Connection, account_id: &str, chat_id: &str) -> bool {
    db.query_row(
        "SELECT is_group, chat_type FROM messenger_chats WHERE account_id = ?1 AND chat_id = ?2",
        params![account_id, chat_id],
        |r| Ok(r.get::<_, i64>(0)? != 0 || !r.get::<_, String>(1)?.eq_ignore_ascii_case("user")),
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or(false)
}

fn build_fts_query(raw: &str) -> Result<String, String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-'))
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if tokens.is_empty() {
        return Err("Search query must contain at least one word.".to_owned());
    }
    Ok(tokens.join(" AND "))
}

fn escape_like_pattern(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn search_messenger_messages(
    db: &Connection,
    grant: &ResolvedGrant,
    query: &str,
    chat_filter: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("Search query cannot be empty.".to_owned());
    }
    if let Some(cid) = chat_filter {
        let is_grp = chat_is_group(db, &grant.account_id, cid);
        grant.chat_allowed(cid, is_grp)?;
    }

    let fetch_rows = |use_fts: bool| -> Result<Vec<Value>, String> {
        let mut sql = if use_fts {
            String::from(
                "SELECT m.id, m.chat_id, COALESCE(c.title, m.chat_id), COALESCE(c.is_group, 0),
                        m.sender_name, m.from_me, m.body, m.timestamp_ms
                 FROM messenger_messages_fts f
                 JOIN messenger_messages m ON m.rowid = f.rowid
                 LEFT JOIN messenger_chats c ON c.account_id = m.account_id AND c.chat_id = m.chat_id
                 WHERE m.account_id = ? AND messenger_messages_fts MATCH ?",
            )
        } else {
            String::from(
                "SELECT m.id, m.chat_id, COALESCE(c.title, m.chat_id), COALESCE(c.is_group, 0),
                        m.sender_name, m.from_me, m.body, m.timestamp_ms
                 FROM messenger_messages m
                 LEFT JOIN messenger_chats c ON c.account_id = m.account_id AND c.chat_id = m.chat_id
                 WHERE m.account_id = ?
                   AND (lower(m.body) LIKE lower(?) ESCAPE '\\' OR lower(m.sender_name) LIKE lower(?) ESCAPE '\\')",
            )
        };
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(grant.account_id.clone())];
        if use_fts {
            let fts_q = build_fts_query(trimmed)?;
            args.push(rusqlite::types::Value::Text(fts_q));
        } else {
            let like = format!("%{}%", escape_like_pattern(trimmed));
            args.push(rusqlite::types::Value::Text(like.clone()));
            args.push(rusqlite::types::Value::Text(like));
        }
        if !grant.allow_groups {
            sql.push_str(" AND COALESCE(c.is_group, 0) = 0");
        }
        if let Some(cid) = chat_filter {
            sql.push_str(" AND m.chat_id = ?");
            args.push(rusqlite::types::Value::Text(cid.to_owned()));
        }
        if !grant.chat_allowlist.is_empty() {
            let placeholders = vec!["lower(?)"; grant.chat_allowlist.len()].join(", ");
            sql.push_str(&format!(" AND lower(m.chat_id) IN ({placeholders})"));
            for allowed in &grant.chat_allowlist {
                args.push(rusqlite::types::Value::Text(allowed.clone()));
            }
        }
        sql.push_str(" ORDER BY m.timestamp_ms DESC LIMIT ?");
        args.push(rusqlite::types::Value::Integer(limit as i64));

        let mut stmt = db
            .prepare(&sql)
            .map_err(|_| "Could not prepare Messenger search query.".to_owned())?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "chat_id": r.get::<_, String>(1)?,
                    "chat_title": r.get::<_, String>(2)?,
                    "is_group": r.get::<_, i64>(3)? != 0,
                    "sender_name": r.get::<_, String>(4)?,
                    "from_me": r.get::<_, i64>(5)? != 0,
                    "body": r.get::<_, String>(6)?,
                    "timestamp_ms": r.get::<_, i64>(7)?,
                }))
            })
            .map_err(|_| "Could not execute Messenger search.".to_owned())?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| "Could not read Messenger search results.".to_owned())
    };

    let fts_hits = fetch_rows(true).unwrap_or_default();
    if !fts_hits.is_empty() {
        return Ok(fts_hits);
    }
    fetch_rows(false)
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn format_messenger_draft_card_markdown(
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
        out.push_str(&format!("Messenger draft (replying to {tok}):\n\n"));
    }
    out.push_str(&format!("{fence}draft\nchannel: Messenger\n"));
    if !safe_from.is_empty() {
        out.push_str(&format!("from: {safe_from}\n"));
    }
    out.push_str(&format!("to: {to_header}\n\n{body}\n{fence}"));
    out
}

fn create_approval_card_in_tx(
    tx: &Transaction<'_>,
    bot: &Bot,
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
                     VALUES (?1, ?2, ?3, ?4, ?5, 'reply', 'received', ?6, 'messenger_draft', ?7)
                     RETURNING id",
                    params![key, core_id, address, created_ms, agent, card_text, ts],
                    |r| r.get(0),
                )
                .map_err(|_| "Could not post Messenger draft card to bot chat.".to_owned())?;
            (key, reply_id)
        } else {
            let fallback_key = launch_key
                .or(bot.noted_launch.as_deref())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("fb-draft-{draft_id}"));
            let reply_id: i64 = tx
                .query_row(
                    "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                     VALUES (NULL, 'messenger', ?1, ?2, ?3, 'reply', 'received', ?4, 'messenger_draft', ?2)
                     RETURNING id",
                    params![bot.id, ts, bot.agent_name, card_text],
                    |r| r.get(0),
                )
                .map_err(|_| "Could not post Messenger draft card to bot chat.".to_owned())?;
            (fallback_key, reply_id)
        };

    bots::card_life::record_draft_for_reply(tx, bot, &resolved_key, reply_id, card_text, ts)
        .map_err(|_| "Could not record Messenger draft approval card.".to_owned())?
        .ok_or_else(|| "Could not parse Messenger draft approval card.".to_owned())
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
                    "Helpers cannot access Facebook Messenger tools directly. Report back to your parent bot."
                        .into(),
                );
            }
            bots::Who::Nobody => {
                return Err("Only registered SwarmHub bots can use Facebook Messenger tools.".into());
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
    mgr: &Arc<MessengerManager>,
    bot: &Bot,
    launch_key: Option<&str>,
    command: Command,
) -> Result<String, String> {
    match command {
        Command::Chats { account_id, limit } => {
            let lim = limit
                .unwrap_or(DEFAULT_CHATS_LIMIT)
                .clamp(1, MAX_CHATS_LIMIT) as i64;
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(
                &db,
                bot,
                account_id.as_deref(),
                RequiredCapability::Read,
            )?;
            let mut sql = String::from(
                "SELECT chat_id, chat_type, title, is_group, last_message_ms, last_inbound_ms, unread_count
                 FROM messenger_chats WHERE account_id = ?",
            );
            let mut args: Vec<rusqlite::types::Value> =
                vec![rusqlite::types::Value::Text(grant.account_id.clone())];
            if !grant.allow_groups {
                sql.push_str(" AND is_group = 0");
            }
            if !grant.chat_allowlist.is_empty() {
                let ph = vec!["lower(?)"; grant.chat_allowlist.len()].join(", ");
                sql.push_str(&format!(" AND lower(chat_id) IN ({ph})"));
                for cid in &grant.chat_allowlist {
                    args.push(rusqlite::types::Value::Text(cid.clone()));
                }
            }
            sql.push_str(" ORDER BY COALESCE(last_message_ms, 0) DESC, chat_id ASC LIMIT ?");
            args.push(rusqlite::types::Value::Integer(lim));

            let mut stmt = db
                .prepare(&sql)
                .map_err(|_| "Could not query Messenger chats.".to_owned())?;
            let chats: Vec<Value> = stmt
                .query_map(rusqlite::params_from_iter(args), |r| {
                    Ok(json!({
                        "chat_id": r.get::<_, String>(0)?,
                        "chat_type": r.get::<_, String>(1)?,
                        "title": r.get::<_, String>(2)?,
                        "is_group": r.get::<_, i64>(3)? != 0,
                        "last_message_ms": r.get::<_, Option<i64>>(4)?,
                        "last_inbound_ms": r.get::<_, Option<i64>>(5)?,
                        "unread_count": r.get::<_, i64>(6)?,
                    }))
                })
                .map_err(|_| "Could not list Messenger chats.".to_owned())?
                .collect::<rusqlite::Result<_>>()
                .map_err(|_| "Could not read Messenger chats.".to_owned())?;
            Ok(serde_json::to_string_pretty(&json!({
                "account_id": grant.account_id,
                "account_label": grant.account_label,
                "chats": chats,
            }))
            .unwrap_or_default())
        }
        Command::Search {
            account_id,
            query,
            chat_id,
            limit,
        } => {
            let lim = limit
                .unwrap_or(DEFAULT_SEARCH_LIMIT)
                .clamp(1, MAX_SEARCH_LIMIT);
            let normalized_chat = match chat_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                Some(raw) => Some(normalize_thread_id(raw)?),
                None => None,
            };
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(
                &db,
                bot,
                account_id.as_deref(),
                RequiredCapability::Read,
            )?;
            let matches =
                search_messenger_messages(&db, &grant, &query, normalized_chat.as_deref(), lim)?;
            Ok(serde_json::to_string_pretty(&json!({
                "account_id": grant.account_id,
                "query": query,
                "matches": matches,
            }))
            .unwrap_or_default())
        }
        Command::Read {
            account_id,
            chat_id,
            limit,
        } => {
            let chat_id = normalize_thread_id(&chat_id)?;
            let lim = limit
                .unwrap_or(DEFAULT_READ_LIMIT)
                .clamp(1, MAX_READ_LIMIT) as i64;
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(
                &db,
                bot,
                account_id.as_deref(),
                RequiredCapability::Read,
            )?;
            let is_group = chat_is_group(&db, &grant.account_id, &chat_id);
            grant.chat_allowed(&chat_id, is_group)?;

            let title: String = db
                .query_row(
                    "SELECT title FROM messenger_chats WHERE account_id = ?1 AND chat_id = ?2",
                    params![grant.account_id, chat_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten()
                .filter(|s: &String| !s.trim().is_empty())
                .unwrap_or_else(|| chat_id.clone());

            let mut stmt = db
                .prepare(
                    "SELECT id, sender_id, sender_name, from_me, body, media_type, reply_to_message_id, timestamp_ms
                     FROM messenger_messages
                     WHERE account_id = ?1 AND chat_id = ?2
                     ORDER BY timestamp_ms DESC
                     LIMIT ?3",
                )
                .map_err(|_| "Could not query Messenger messages.".to_owned())?;
            let mut msgs: Vec<Value> = stmt
                .query_map(params![grant.account_id, chat_id, lim], |r| {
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
                .map_err(|_| "Could not read Messenger messages.".to_owned())?
                .collect::<rusqlite::Result<_>>()
                .map_err(|_| "Could not read Messenger messages.".to_owned())?;
            msgs.reverse();
            Ok(serde_json::to_string_pretty(&json!({
                "account_id": grant.account_id,
                "chat_id": chat_id,
                "title": title,
                "is_group": is_group,
                "messages": msgs,
            }))
            .unwrap_or_default())
        }
        Command::Draft {
            account_id,
            chat_id,
            recipient_name,
            body,
            reply_to,
        } => {
            let chat_id = normalize_thread_id(&chat_id)?;
            let body = validate_draft_body(&body)?;
            let reply_to = match reply_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(r) => Some(validate_reply_to(r)?),
                None => None,
            };
            let ts = now();
            let draft_id = format!("fbd_{}", &random_hex_id()[..16]);

            let (grant, resolved_recipient, card_id) = {
                let mut db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| "Could not start Messenger draft transaction.".to_owned())?;
                let grant = resolve_bot_grant(
                    &tx,
                    bot,
                    account_id.as_deref(),
                    RequiredCapability::Draft,
                )?;
                let is_group = chat_is_group(&tx, &grant.account_id, &chat_id);
                grant.chat_allowed(&chat_id, is_group)?;
                check_send_guards(&tx, &grant.account_id, &chat_id, &body, ts, None)?;

                // Security: `send_only` MUST NOT read chat titles from `messenger_chats`.
                let resolved_recipient = recipient_name
                    .as_deref()
                    .map(sanitize_header_value)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        if access_allows_read(&grant.access) {
                            tx.query_row(
                                "SELECT title FROM messenger_chats WHERE account_id = ?1 AND chat_id = ?2",
                                params![grant.account_id, chat_id],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()
                            .ok()
                            .flatten()
                            .map(|s| sanitize_header_value(&s))
                            .filter(|s| !s.is_empty())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| chat_id.clone());

                let card_md = format_messenger_draft_card_markdown(
                    &chat_id,
                    &resolved_recipient,
                    &grant.account_label,
                    &body,
                    reply_to.as_deref(),
                );
                let card_id =
                    create_approval_card_in_tx(&tx, bot, launch_key, &draft_id, &card_md, ts)?;

                tx.execute(
                    "INSERT INTO messenger_drafts
                        (id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                         status, card_id, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9, ?9)",
                    params![
                        draft_id,
                        grant.account_id,
                        bot.name,
                        chat_id,
                        resolved_recipient,
                        body,
                        reply_to,
                        card_id.to_string(),
                        ts,
                    ],
                )
                .map_err(|_| "Could not save Messenger draft.".to_owned())?;
                tx.commit()
                    .map_err(|_| "Could not commit Messenger draft.".to_owned())?;
                (grant, resolved_recipient, card_id)
            };

            history.notify_changed();
            Ok(serde_json::to_string_pretty(&json!({
                "status": "pending_approval",
                "draft_id": draft_id,
                "card_id": card_id,
                "account_id": grant.account_id,
                "chat_id": chat_id,
                "recipient_name": resolved_recipient,
                "message": "Messenger draft queued for human approval.",
            }))
            .unwrap_or_default())
        }
        Command::Send {
            account_id,
            chat_id,
            recipient_name,
            body,
            reply_to,
        } => {
            let chat_id = normalize_thread_id(&chat_id)?;
            let body = validate_draft_body(&body)?;
            let reply_to = match reply_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(r) => Some(validate_reply_to(r)?),
                None => None,
            };
            let ts = now();
            let draft_id = format!("fbs_{}", &random_hex_id()[..16]);
            let decided_by = format!("bot:{}", bot.name);
            let dispatch_guard = DraftDispatchGuard::acquire(&draft_id)
                .ok_or_else(|| "Messenger draft is already being dispatched.".to_owned())?;

            let (grant, resolved_recipient, draft) = {
                let mut db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| "Could not start Messenger send transaction.".to_owned())?;
                let grant = resolve_bot_grant(
                    &tx,
                    bot,
                    account_id.as_deref(),
                    RequiredCapability::DirectSend,
                )?;
                let is_group = chat_is_group(&tx, &grant.account_id, &chat_id);
                grant.chat_allowed(&chat_id, is_group)?;
                check_send_guards(&tx, &grant.account_id, &chat_id, &body, ts, None)?;

                let resolved_recipient = recipient_name
                    .as_deref()
                    .map(sanitize_header_value)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        if access_allows_read(&grant.access) {
                            tx.query_row(
                                "SELECT title FROM messenger_chats WHERE account_id = ?1 AND chat_id = ?2",
                                params![grant.account_id, chat_id],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()
                            .ok()
                            .flatten()
                            .map(|s| sanitize_header_value(&s))
                            .filter(|s| !s.is_empty())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| chat_id.clone());

                tx.execute(
                    "INSERT INTO messenger_drafts
                        (id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                         status, decided_by, error, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'approved', ?8, ?9, ?10, ?10)",
                    params![
                        draft_id,
                        grant.account_id,
                        bot.name,
                        chat_id,
                        resolved_recipient,
                        body,
                        reply_to,
                        decided_by,
                        IN_FLIGHT_ERROR,
                        ts,
                    ],
                )
                .map_err(|_| "Could not record Messenger direct send audit row.".to_owned())?;
                let draft = tx
                    .query_row(
                        "SELECT id, account_id, bot_name, chat_id, recipient_name, body, reply_to,
                                status, card_id, provider_msg_id, decided_by, sent_ms, error, created_ms, updated_ms
                         FROM messenger_drafts WHERE id = ?1",
                        [&draft_id],
                        load_draft_row,
                    )
                    .map_err(|_| "Could not reload Messenger direct send audit row.".to_owned())?;
                tx.commit()
                    .map_err(|_| "Could not commit Messenger direct send audit row.".to_owned())?;
                (grant, resolved_recipient, draft)
            };

            let sent = dispatch_claimed_draft(
                dispatch_guard,
                history,
                vault,
                mgr,
                draft,
                false,
            )
            .await
            .map_err(|(_, msg)| msg)?;

            Ok(serde_json::to_string_pretty(&json!({
                "status": sent.status,
                "draft_id": sent.id,
                "account_id": grant.account_id,
                "chat_id": chat_id,
                "recipient_name": resolved_recipient,
                "provider_msg_id": sent.provider_msg_id,
            }))
            .unwrap_or_default())
        }
    }
}

// ---------------------------------------------------------------------------
// Dynamic Bot Prompt Hint
// ---------------------------------------------------------------------------

pub(crate) fn prompt_hint_for_bot(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
    bot_agent_name: Option<&str>,
    cmd: &str,
) -> rusqlite::Result<Option<String>> {
    let mut stmt = db.prepare(
        "SELECT a.label, a.display_name, a.id, g.access, g.bot_name
         FROM messenger_bot_grants g
         JOIN messenger_accounts a ON a.id = g.account_id
         WHERE a.enabled = 1
           AND (
               lower(g.bot_name) = lower(?1)
               OR (?2 IS NOT NULL AND ?2 != '' AND lower(g.bot_name) = lower(?2))
               OR (?3 IS NOT NULL AND ?3 != '' AND lower(g.bot_name) = lower(?3))
           )
         ORDER BY a.created_ms ASC, a.id ASC, g.bot_name ASC",
    )?;
    let raw_rows: Vec<(String, Option<String>, String, String, String)> = stmt
        .query_map(params![bot_name, bot_id, bot_agent_name], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut deduped: Vec<(u8, (String, Option<String>, String, String))> =
        Vec::with_capacity(raw_rows.len());
    let mut index_by_account: HashMap<String, usize> = HashMap::new();
    for (label, display, id, access, grant_bot_name) in raw_rows {
        let Some(rank) = bot_grant_match_rank(&grant_bot_name, bot_name, bot_id, bot_agent_name)
        else {
            continue;
        };
        if let Some(&idx) = index_by_account.get(&id) {
            if rank < deduped[idx].0 {
                deduped[idx] = (rank, (label, display, id, access));
            }
        } else {
            let idx = deduped.len();
            index_by_account.insert(id.clone(), idx);
            deduped.push((rank, (label, display, id, access)));
        }
    }
    let rows: Vec<(String, Option<String>, String, String)> = deduped
        .into_iter()
        .map(|(_, row)| row)
        .filter(|(_, _, _, access)| access != "none")
        .collect();
    if rows.is_empty() {
        return Ok(None);
    }
    let format_acc = |label: &str, display: Option<&str>, id: &str| match (
        label.trim(),
        display.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        ("", Some(d)) => d.to_owned(),
        ("", None) => id.to_owned(),
        (l, Some(d)) if !l.eq_ignore_ascii_case(d) => format!("{l} ({d})"),
        (l, _) => l.to_owned(),
    };
    let mut read_accounts = Vec::new();
    let mut direct_send_accounts = Vec::new();
    let mut draft_only_accounts = Vec::new();
    for (label, display, id, access) in &rows {
        let name = format_acc(label, display.as_deref(), id);
        if access_allows_read(access) {
            read_accounts.push(name.clone());
        }
        if access_allows_direct_send(access) {
            direct_send_accounts.push(name);
        } else if access_allows_draft(access) {
            draft_only_accounts.push(name);
        }
    }
    if read_accounts.is_empty() && direct_send_accounts.is_empty() && draft_only_accounts.is_empty()
    {
        return Ok(None);
    }
    let mut parts = Vec::new();
    if !read_accounts.is_empty() {
        parts.push(format!(
            "read/search ({}) via `messenger_chats`/`messenger_search`/`messenger_read`",
            read_accounts.join(", ")
        ));
    }
    if !direct_send_accounts.is_empty() {
        parts.push(format!(
            "send directly ({}) via `messenger_send` or `{cmd} messenger send` (no approval card required)",
            direct_send_accounts.join(", ")
        ));
    }
    if !draft_only_accounts.is_empty() {
        parts.push(format!(
            "draft for human approval ({}) via `messenger_draft`",
            draft_only_accounts.join(", ")
        ));
    }
    let mut hint = format!("- Facebook Messenger: {}.", parts.join("; "));
    if read_accounts.is_empty() {
        hint.push_str(" You cannot read or search Messenger chats.");
    }
    if direct_send_accounts.is_empty() && draft_only_accounts.is_empty() {
        hint.push_str(" You cannot draft or send Messenger messages.");
    }
    Ok(Some(hint))
}

// ---------------------------------------------------------------------------
// MCP definitions & CLI parser
// ---------------------------------------------------------------------------

pub(crate) fn mcp_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "messenger_chats",
            "description": "List synced Facebook Messenger chats (1:1 threads and groups if allowed) for an account this bot has read access to.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional Messenger account ID, label, handle, or display name." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of chats to return (default 20)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "messenger_search",
            "description": "Search synced Facebook Messenger messages (FTS5 + substring fallback) across allowed chats.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional Messenger account ID, label, handle, or display name." },
                    "query": { "type": "string", "description": "Search query text." },
                    "chat_id": { "type": "string", "description": "Optional Messenger thread ID to restrict search." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Maximum number of matches (default 15)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "messenger_read",
            "description": "Read recent messages from a specific Facebook Messenger thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional Messenger account ID, label, handle, or display name." },
                    "chat_id": { "type": "string", "description": "Messenger thread ID (or /messages/t/<id> URL)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of recent messages (default 25)." }
                },
                "required": ["chat_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "messenger_draft",
            "description": "Create an outbound Facebook Messenger draft queued for human approval via a signed review card (never sends immediately).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional Messenger account ID, label, handle, or display name." },
                    "chat_id": { "type": "string", "description": "Target Messenger thread ID." },
                    "recipient_name": { "type": "string", "description": "Optional human-readable recipient name for the approval card." },
                    "body": { "type": "string", "description": "Message text to draft." },
                    "reply_to": { "type": "string", "description": "Optional message ID being replied to." }
                },
                "required": ["chat_id", "body"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "messenger_send",
            "description": "Send a Facebook Messenger message directly (only for bots granted `read_send` or `send_only`). Enforces rate limits and dedup.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional Messenger account ID, label, handle, or display name." },
                    "chat_id": { "type": "string", "description": "Target Messenger thread ID." },
                    "recipient_name": { "type": "string", "description": "Optional human-readable recipient name." },
                    "body": { "type": "string", "description": "Message text to send." },
                    "reply_to": { "type": "string", "description": "Optional message ID being replied to." }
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
        Action::Bot(bots::cli::Ask::Messenger { command }),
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
                    other => return Err(format!("Unknown flag '{other}' for messenger chats.")),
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
                    other if other.starts_with('-') => {
                        return Err(format!("Unknown flag '{other}' for messenger search."));
                    }
                    word => positional.push(word.to_owned()),
                }
                i += 1;
            }
            let query = positional.join(" ").trim().to_owned();
            if query.is_empty() {
                return Err("messenger search requires a QUERY.".to_owned());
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
            let mut chat_id = None;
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
                    other if other.starts_with('-') => {
                        return Err(format!("Unknown flag '{other}' for messenger read."));
                    }
                    val => {
                        if chat_id.is_some() {
                            return Err("messenger read accepts only one CHAT_ID.".to_owned());
                        }
                        chat_id = Some(val.to_owned());
                    }
                }
                i += 1;
            }
            let chat_id = chat_id.ok_or("messenger read requires a CHAT_ID.")?;
            Ok(Command::Read {
                account_id,
                chat_id,
                limit,
            })
        }
        "draft" | "send" => {
            let mut account_id = None;
            let mut chat_id = None;
            let mut recipient_name = None;
            let mut body = None;
            let mut reply_to = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("--account requires a value.")?.clone());
                    }
                    "--to" => {
                        i += 1;
                        chat_id = Some(rest.get(i).ok_or("--to requires a chat ID.")?.clone());
                    }
                    "--name" => {
                        i += 1;
                        recipient_name =
                            Some(rest.get(i).ok_or("--name requires a value.")?.clone());
                    }
                    "--body" => {
                        i += 1;
                        body = Some(rest.get(i).ok_or("--body requires message text.")?.clone());
                    }
                    "--reply-to" => {
                        i += 1;
                        reply_to = Some(rest.get(i).ok_or("--reply-to requires a message ID.")?.clone());
                    }
                    other => return Err(format!("Unknown flag '{other}' for messenger {sub}.")),
                }
                i += 1;
            }
            let chat_id = chat_id.ok_or_else(|| format!("messenger {sub} requires --to CHAT_ID."))?;
            let body = body.ok_or_else(|| format!("messenger {sub} requires --body TEXT."))?;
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
        other => Err(format!(
            "Unknown messenger subcommand '{other}'. Expected chats, search, read, draft, or send."
        )),
    }
}

// ---------------------------------------------------------------------------
// Bot Rights admin hooks (`bot rights show` / `bot rights set messenger ...`)
// ---------------------------------------------------------------------------

pub(crate) fn list_rights(
    db: &Connection,
    bot_filter: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id, mode, label, account_handle, display_name, page_id, browser_bot_id,
                status, enabled, ingest_groups
         FROM messenger_accounts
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
                row.get::<_, i64>(9)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, chat_allowlist
         FROM messenger_bot_grants
         WHERE account_id = ?1
         ORDER BY lower(bot_name) ASC",
    )?;
    let mut out = Vec::with_capacity(accounts.len());
    for (
        id,
        mode,
        label,
        account_handle,
        display_name,
        page_id,
        browser_bot_id,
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
            "account_handle": account_handle,
            "display_name": display_name,
            "page_id": page_id,
            "browser_bot_id": browser_bot_id,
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
        "SELECT id, mode, label, account_handle, display_name, page_id, status, enabled
         FROM messenger_accounts
         ORDER BY created_ms ASC, id ASC",
    )?;
    let accounts: Vec<(
        String,
        String,
        String,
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
                row.get::<_, i64>(7)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if accounts.is_empty() {
        return Ok(Err("No Messenger accounts are configured yet.".into()));
    }

    let targets: Vec<_> = match account.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) if raw.eq_ignore_ascii_case("all") => accounts,
        Some(wanted) => {
            let matched: Vec<_> = accounts
                .into_iter()
                .filter(|(id, _, label, handle, display, page_id, _, _)| {
                    id.eq_ignore_ascii_case(wanted)
                        || label.eq_ignore_ascii_case(wanted)
                        || handle.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(wanted))
                        || display.as_deref().is_some_and(|d| d.eq_ignore_ascii_case(wanted))
                        || page_id.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(wanted))
                })
                .collect();
            if matched.is_empty() {
                return Ok(Err(format!("No Messenger account matching {wanted:?}.")));
            }
            matched
        }
        None => {
            if accounts.len() > 1 {
                let names: Vec<String> = accounts
                    .iter()
                    .map(|(id, _, label, _, _, _, _, _)| format!("{label} ({id})"))
                    .collect();
                return Ok(Err(format!(
                    "Multiple Messenger accounts are configured ({}). Pass --account ID_OR_LABEL or --account all.",
                    names.join(", ")
                )));
            }
            accounts
        }
    };

    let mut updated = Vec::with_capacity(targets.len());
    for (id, mode, label, _, _, _, _, _) in targets {
        let existing_groups: bool = db
            .query_row(
                "SELECT allow_groups FROM messenger_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2) LIMIT 1",
                params![id, canonical_bot],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )
            .optional()?
            .unwrap_or(false);
        let existing_allowlist: Option<String> = db
            .query_row(
                "SELECT chat_allowlist FROM messenger_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2) LIMIT 1",
                params![id, canonical_bot],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let next_groups = allow_groups.unwrap_or(existing_groups);

        if level == "none" {
            db.execute(
                "DELETE FROM messenger_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![id, canonical_bot],
            )?;
        } else {
            db.execute(
                "DELETE FROM messenger_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2) AND bot_name != ?2",
                params![id, canonical_bot],
            )?;
            db.execute(
                "INSERT INTO messenger_bot_grants
                    (account_id, bot_name, access, allow_groups, chat_allowlist, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                    access = excluded.access,
                    allow_groups = excluded.allow_groups,
                    chat_allowlist = excluded.chat_allowlist,
                    updated_ms = excluded.updated_ms",
                params![
                    id,
                    canonical_bot,
                    level,
                    if next_groups { 1 } else { 0 },
                    existing_allowlist,
                    now_ms,
                ],
            )?;
        }
        updated.push(json!({
            "account_id": id,
            "mode": mode,
            "label": label,
            "bot_name": canonical_bot,
            "access": level,
            "allow_groups": next_groups,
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
    use crate::bots::testing;
    use crate::messenger_runtime::IngestMessage;
    use axum::{Router, extract::Path as AxumPath, routing::post};

    fn seed_messenger_fixture(history: &History, account_id: &str, bridge_url: Option<&str>) {
        let db = history.db().unwrap();
        let cfg = BridgeConfig {
            bridge_url: bridge_url.map(str::to_owned),
            ..Default::default()
        };
        let cfg_json = serde_json::to_string(&cfg).unwrap();
        db.execute(
            "INSERT INTO messenger_accounts
                (id, mode, label, display_name, bridge_url, bridge_config_json, status, enabled, ingest_groups, created_ms, updated_ms)
             VALUES (?1, 'browser_bridge', 'Personal FB', 'Konrad', ?2, ?3, 'connected', 1, 1, 100, 100)",
            params![account_id, bridge_url, cfg_json],
        )
        .unwrap();
        upsert_message_row(
            &db,
            account_id,
            &IngestMessage {
                id: "m1".into(),
                chat_id: "10001".into(),
                chat_type: "user".into(),
                chat_title: "Alice Mercer".into(),
                is_group: false,
                sender_id: "10001".into(),
                sender_name: "Alice Mercer".into(),
                from_me: false,
                body: "Can you confirm the Q4 budget?".into(),
                media_type: None,
                reply_to_message_id: None,
                timestamp_ms: 1_700_000_001_000,
                raw_json: None,
            },
            true,
        )
        .unwrap();
        upsert_message_row(
            &db,
            account_id,
            &IngestMessage {
                id: "m2".into(),
                chat_id: "grp77".into(),
                chat_type: "group".into(),
                chat_title: "Product Launch".into(),
                is_group: true,
                sender_id: "20002".into(),
                sender_name: "Bob".into(),
                from_me: false,
                body: "Launch checklist is green".into(),
                media_type: None,
                reply_to_message_id: None,
                timestamp_ms: 1_700_000_002_000,
                raw_json: None,
            },
            true,
        )
        .unwrap();
    }

    async fn spawn_mock_bridge() -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        let sent_log = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let log_clone = Arc::clone(&sent_log);
        let app = Router::new()
            .route(
                "/sessions/{id}/send",
                post(move |AxumPath(_id): AxumPath<String>, Json(body): Json<Value>| {
                    let log = Arc::clone(&log_clone);
                    async move {
                        let cid = body["chat_id"].as_str().unwrap_or("").to_owned();
                        let txt = body["text"].as_str().unwrap_or("").to_owned();
                        let n = {
                            let mut g = log.lock().unwrap();
                            g.push((cid, txt));
                            g.len()
                        };
                        (
                            StatusCode::OK,
                            Json(json!({ "ok": true, "message_id": format!("mock_fb_msg_{n}") })),
                        )
                    }
                }),
            )
            .route(
                "/sessions/{id}/sync",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "ok": true,
                            "status": "connected",
                            "chats": [{ "chat_id": "30003", "title": "Carol", "is_group": false, "unread_count": 1 }],
                            "messages": [{
                                "id": "m_sync_1",
                                "chat_id": "30003",
                                "chat_title": "Carol",
                                "sender_name": "Carol",
                                "from_me": false,
                                "body": "Synced from mock bridge",
                                "timestamp_ms": 1_700_000_099_000_i64
                            }]
                        })),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), sent_log)
    }

    #[tokio::test]
    async fn grant_enforcement_read_only_vs_read_draft_vs_read_send_vs_send_only() {
        let (_scratch, history) = testing::journal(&["Reader", "Drafter", "Sender", "SendOnly"]);
        let (bridge_url, sent_log) = spawn_mock_bridge().await;
        seed_messenger_fixture(&history, "fb1", Some(&bridge_url));
        let mgr = MessengerManager::new(history.clone(), "http://127.0.0.1:1");

        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO messenger_bot_grants(account_id,bot_name,access,allow_groups,chat_allowlist,updated_ms)
                 VALUES ('fb1','Reader','read_only',0,NULL,100),
                        ('fb1','Drafter','read_draft',0,NULL,100),
                        ('fb1','Sender','read_send',1,NULL,100),
                        ('fb1','SendOnly','send_only',0,'[\"10001\"]',100)",
                [],
            )
            .unwrap();
        }

        let reader = testing::bot(&history, "Reader");
        let drafter = testing::bot(&history, "Drafter");
        let sender = testing::bot(&history, "Sender");
        let send_only = testing::bot(&history, "SendOnly");

        // Reader can list DM chats & search FTS5, cannot see group chats, cannot draft or send.
        let chats_json: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &reader,
                None,
                Command::Chats { account_id: None, limit: None },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(chats_json["chats"].as_array().unwrap().len(), 1);
        assert_eq!(chats_json["chats"][0]["chat_id"], "10001");

        let search_json: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &reader,
                None,
                Command::Search {
                    account_id: None,
                    query: "budget".into(),
                    chat_id: None,
                    limit: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(search_json["matches"].as_array().unwrap().len(), 1);

        assert!(
            execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &reader,
                None,
                Command::Draft {
                    account_id: None,
                    chat_id: "10001".into(),
                    recipient_name: None,
                    body: "Blocked".into(),
                    reply_to: None,
                },
            )
            .await
            .is_err()
        );

        // Drafter can draft (creates pending card), cannot send directly.
        let draft_out: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &drafter,
                None,
                Command::Draft {
                    account_id: None,
                    chat_id: "10001".into(),
                    recipient_name: None,
                    body: "Confirmed Q4 budget!".into(),
                    reply_to: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(draft_out["status"], "pending_approval");
        let draft_id = draft_out["draft_id"].as_str().unwrap().to_owned();

        assert!(
            execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &drafter,
                None,
                Command::Send {
                    account_id: None,
                    chat_id: "10001".into(),
                    recipient_name: None,
                    body: "No direct send".into(),
                    reply_to: None,
                },
            )
            .await
            .is_err()
        );

        // Operator approves draft -> sent through bridge.
        let approved = approve_draft(&history, None, &mgr, &draft_id).await.unwrap();
        assert_eq!(approved.status, "sent");
        assert_eq!(approved.provider_msg_id.as_deref(), Some("mock_fb_msg_1"));

        // Sender (read_send + allow_groups) can send directly to group chat.
        let sent_out: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &sender,
                None,
                Command::Send {
                    account_id: None,
                    chat_id: "grp77".into(),
                    recipient_name: None,
                    body: "Ship it!".into(),
                    reply_to: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sent_out["status"], "sent");
        assert_eq!(sent_log.lock().unwrap().len(), 2);

        // SendOnly cannot read chats AND its draft must NOT leak 'Alice Mercer' from messenger_chats.
        assert!(
            execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &send_only,
                None,
                Command::Chats { account_id: None, limit: None },
            )
            .await
            .is_err()
        );
        let so_draft: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &send_only,
                None,
                Command::Draft {
                    account_id: None,
                    chat_id: "10001".into(),
                    recipient_name: None,
                    body: "Quick ping".into(),
                    reply_to: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            so_draft["recipient_name"], "10001",
            "send_only must not leak chat title from messenger_chats"
        );
    }

    #[tokio::test]
    async fn draft_rate_limits_and_10m_dedup_enforced() {
        let (_scratch, history) = testing::journal(&["Sender"]);
        let (bridge_url, _) = spawn_mock_bridge().await;
        seed_messenger_fixture(&history, "fb1", Some(&bridge_url));
        let mgr = MessengerManager::new(history.clone(), "http://127.0.0.1:1");
        let sender = testing::bot(&history, "Sender");
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO messenger_bot_grants(account_id,bot_name,access,allow_groups,updated_ms)
                 VALUES ('fb1','Sender','read_send',1,100)",
                [],
            )
            .unwrap();

        // 1. 10-minute dedup blocks identical body to same chat.
        execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &sender,
            None,
            Command::Send {
                account_id: None,
                chat_id: "10001".into(),
                recipient_name: None,
                body: "Message one".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap();
        let dup = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &sender,
            None,
            Command::Send {
                account_id: None,
                chat_id: "10001".into(),
                recipient_name: None,
                body: "  Message   one  ".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap_err();
        assert!(dup.contains("Duplicate"), "{dup}");

        // 2. Per-chat rate limit: 3/hr allowed, 4th blocked.
        for body in ["Message two", "Message three"] {
            execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &sender,
                None,
                Command::Send {
                    account_id: None,
                    chat_id: "10001".into(),
                    recipient_name: None,
                    body: body.into(),
                    reply_to: None,
                },
            )
            .await
            .unwrap();
        }
        let fourth = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &sender,
            None,
            Command::Send {
                account_id: None,
                chat_id: "10001".into(),
                recipient_name: None,
                body: "Message four".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap_err();
        assert!(fourth.contains("per-chat rate limit"), "{fourth}");

        // 3. Total account rate limit: 10/hr across chats -> 11th blocked.
        for idx in 4..=10 {
            let cid = format!("chat_{idx}");
            execute_bot_command_for_launch(
                &history,
                None,
                &mgr,
                &sender,
                None,
                Command::Send {
                    account_id: None,
                    chat_id: cid,
                    recipient_name: None,
                    body: format!("Unique body {idx}"),
                    reply_to: None,
                },
            )
            .await
            .unwrap();
        }
        let eleventh = execute_bot_command_for_launch(
            &history,
            None,
            &mgr,
            &sender,
            None,
            Command::Send {
                account_id: None,
                chat_id: "chat_11".into(),
                recipient_name: None,
                body: "Eleventh message".into(),
                reply_to: None,
            },
        )
        .await
        .unwrap_err();
        assert!(eleventh.contains("10 messages/hour"), "{eleventh}");
    }

    #[test]
    fn mcp_definitions_cli_parser_and_prompt_hint() {
        let defs = mcp_definitions();
        let names: Vec<&str> = defs.iter().filter_map(|v| v["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "messenger_chats",
                "messenger_search",
                "messenger_read",
                "messenger_draft",
                "messenger_send",
            ]
        );

        let parsed = parse_cli(&[
            "draft".into(),
            "--to".into(),
            "10001".into(),
            "--body".into(),
            "Hello!".into(),
            "--name".into(),
            "Alice".into(),
        ])
        .unwrap();
        assert!(matches!(
            parsed,
            Command::Draft { ref chat_id, ref body, .. } if chat_id == "10001" && body == "Hello!"
        ));

        let (_scratch, history) = testing::journal(&["Drafter", "Sender"]);
        seed_messenger_fixture(&history, "fb1", None);
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO messenger_bot_grants(account_id,bot_name,access,updated_ms)
             VALUES ('fb1','Drafter','read_draft',100), ('fb1','Sender','read_send',100)",
            [],
        )
        .unwrap();
        let dh = prompt_hint_for_bot(&db, "Drafter", None, None, "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(dh.contains("messenger_chats") && dh.contains("messenger_draft"), "{dh}");
        let sh = prompt_hint_for_bot(&db, "Sender", None, None, "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(sh.contains("messenger_send"), "{sh}");
    }

    #[test]
    fn load_pending_drafts_includes_approved_unconfirmed_and_inflight_drafts() {
        let (_scratch, history) = testing::journal(&["Drafter"]);
        seed_messenger_fixture(&history, "fb1", None);
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO messenger_drafts
                (id, account_id, bot_name, chat_id, recipient_name, body, status, error, created_ms, updated_ms)
             VALUES
                ('d_pending', 'fb1', 'Drafter', '10001', 'Alice', 'Pending msg', 'pending', NULL, 100, 100),
                ('d_unconfirmed', 'fb1', 'Drafter', '10001', 'Alice', 'Unconfirmed msg', 'approved', ?1, 200, 200),
                ('d_inflight', 'fb1', 'Drafter', '10001', 'Alice', 'In-flight msg', 'approved', ?2, 300, 300),
                ('d_sent', 'fb1', 'Drafter', '10001', 'Alice', 'Sent msg', 'sent', NULL, 400, 400),
                ('d_cancelled', 'fb1', 'Drafter', '10001', 'Alice', 'Cancelled msg', 'cancelled', NULL, 500, 500)",
            params![UNCONFIRMED_ERROR, IN_FLIGHT_ERROR],
        )
        .unwrap();

        let pending = load_pending_drafts(&db, "fb1").unwrap();
        let ids: Vec<&str> = pending.iter().map(|d| d.id.as_str()).collect();
        assert!(ids.contains(&"d_pending"), "missing pending draft: {ids:?}");
        assert!(
            ids.contains(&"d_unconfirmed"),
            "approved unconfirmed draft must appear in load_pending_drafts: {ids:?}"
        );
        assert!(
            ids.contains(&"d_inflight"),
            "approved in-flight draft must appear in load_pending_drafts: {ids:?}"
        );
        assert!(!ids.contains(&"d_sent"));
        assert!(!ids.contains(&"d_cancelled"));
        drop(db);

        // Operator can dismiss the unconfirmed approved draft, removing it from pending_drafts.
        let dismissed = reject_draft(&history, "d_unconfirmed", Some("Verified sent manually"), true)
            .unwrap();
        assert_eq!(dismissed.status, "cancelled");
        let after = load_pending_drafts(&history.db().unwrap(), "fb1").unwrap();
        assert!(!after.iter().any(|d| d.id == "d_unconfirmed"));
    }

    #[tokio::test]
    async fn command_send_holds_dispatch_guard_preventing_desk_tick_steal() {
        let (_scratch, history) = testing::journal(&["Sender"]);
        let send_count = Arc::new(Mutex::new(0usize));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let count_c = Arc::clone(&send_count);
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let app = Router::new().route(
            "/sessions/{id}/send",
            post(move |AxumPath(_id): AxumPath<String>, Json(_body): Json<Value>| {
                let count = Arc::clone(&count_c);
                let entered = Arc::clone(&entered_c);
                let release = Arc::clone(&release_c);
                async move {
                    let n = {
                        let mut g = count.lock().unwrap();
                        *g += 1;
                        *g
                    };
                    entered.notify_one();
                    release.notified().await;
                    (
                        StatusCode::OK,
                        Json(json!({ "ok": true, "message_id": format!("race_msg_{n}") })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let bridge_url = format!("http://127.0.0.1:{port}");
        seed_messenger_fixture(&history, "fb1", Some(&bridge_url));
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO messenger_bot_grants(account_id,bot_name,access,allow_groups,updated_ms)
                 VALUES ('fb1','Sender','read_send',1,100)",
                [],
            )
            .unwrap();

        let mgr = MessengerManager::new(history.clone(), "http://127.0.0.1:1");
        let sender = testing::bot(&history, "Sender");

        let send_task = tokio::spawn({
            let history = history.clone();
            let mgr = Arc::clone(&mgr);
            let sender = sender.clone();
            async move {
                execute_bot_command_for_launch(
                    &history,
                    None,
                    &mgr,
                    &sender,
                    None,
                    Command::Send {
                        account_id: None,
                        chat_id: "10001".into(),
                        recipient_name: None,
                        body: "No race here".into(),
                        reply_to: None,
                    },
                )
                .await
            }
        });

        // Wait until Command::Send has committed its row and entered the bridge send call.
        entered.notified().await;

        // 1. ready_approved_draft_ids (used by bots::desk::tick) MUST NOT see this in-flight draft.
        let ready = ready_approved_draft_ids(&history.db().unwrap()).unwrap();
        assert!(
            ready.is_empty(),
            "bots::desk::tick must not see Command::Send's in-flight draft: {ready:?}"
        );

        // 2. Even if dispatch_card_approved_drafts is invoked directly with the draft ID,
        //    DraftDispatchGuard prevents stealing or double-sending.
        let in_flight_id: String = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM messenger_drafts LIMIT 1", [], |r| r.get(0))
            .unwrap();
        dispatch_card_approved_drafts(&history, None, &mgr, vec![in_flight_id]).await;
        assert_eq!(*send_count.lock().unwrap(), 1);

        // Release the bridge response and assert Command::Send succeeds without 409 Conflict.
        release.notify_one();
        let out_str = send_task.await.unwrap().unwrap();
        let out: Value = serde_json::from_str(&out_str).unwrap();
        assert_eq!(out["status"], "sent");
        assert_eq!(out["provider_msg_id"], "race_msg_1");
        assert_eq!(*send_count.lock().unwrap(), 1);
    }

    fn test_workspace(root: &std::path::Path, history: History) -> Workspace {
        Workspace {
            core: crate::Core(root.join("core.sock")),
            history,
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "msg-test-token".to_owned(),
        }
    }

    #[tokio::test]
    async fn patch_account_restarts_poller_refreshes_bridge_and_propagates_errors() {
        let (scratch, history) = testing::journal(&["Jarvis"]);
        let start_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
        let starts_c = Arc::clone(&start_payloads);
        let app = Router::new()
            .route(
                "/sessions/{id}/start",
                post(move |AxumPath(_id): AxumPath<String>, Json(body): Json<Value>| {
                    let starts = Arc::clone(&starts_c);
                    async move {
                        starts.lock().unwrap().push(body);
                        (
                            StatusCode::OK,
                            Json(json!({
                                "ok": true,
                                "status": "connected",
                                "display_name": "Konrad",
                                "needs_take_control": false
                            })),
                        )
                    }
                }),
            )
            .route(
                "/sessions/{id}/status",
                get(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({ "ok": true, "status": "connected" })),
                    )
                }),
            )
            .route(
                "/sessions/{id}/logout",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({ "ok": true, "status": "disconnected" })),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let bridge_url = format!("http://127.0.0.1:{port}");
        seed_messenger_fixture(&history, "fb_patch", Some(&bridge_url));
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE messenger_accounts SET vault_token_key = 'messenger_account_fb_patch', enabled = 0 WHERE id = 'fb_patch'",
                [],
            )
            .unwrap();

        let w = test_workspace(scratch.path(), history.clone());
        let mgr = manager_for(&history);
        assert!(!mgr.has_poller("fb_patch"));

        // 1. Transition enabled false -> true restarts poller task.
        let resp_enable = patch_account_http(
            State(w.clone()),
            Path("fb_patch".to_owned()),
            Json(PatchAccountBody {
                label: None,
                account_handle: None,
                display_name: None,
                browser_bot_id: None,
                bridge_url: None,
                cdp_url: None,
                bridge_token: None,
                page_access_token: None,
                poll_interval_secs: None,
                enabled: Some(true),
                ingest_groups: None,
            }),
        )
        .await;
        assert_eq!(resp_enable.status(), StatusCode::OK);
        assert!(
            mgr.has_poller("fb_patch"),
            "enabled false -> true must restart poller task"
        );

        // 2. Changing browser_bot_id / cdp_url on an active bridge session refreshes the bridge session.
        let resp_cfg = patch_account_http(
            State(w.clone()),
            Path("fb_patch".to_owned()),
            Json(PatchAccountBody {
                label: None,
                account_handle: None,
                display_name: None,
                browser_bot_id: Some("bot-new".to_owned()),
                bridge_url: None,
                cdp_url: Some("http://127.0.0.1:9222".to_owned()),
                bridge_token: None,
                page_access_token: None,
                poll_interval_secs: None,
                enabled: None,
                ingest_groups: None,
            }),
        )
        .await;
        assert_eq!(resp_cfg.status(), StatusCode::OK);
        {
            let calls = start_payloads.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["browser_bot_id"], "bot-new");
            assert_eq!(calls[0]["cdp_url"], "http://127.0.0.1:9222");
        }

        // 3. save_account_secret failure must propagate as 500 (not 200 OK).
        let secrets_path = crate::messenger_runtime::secrets_dir(&history);
        let _ = std::fs::remove_dir_all(&secrets_path);
        std::fs::write(&secrets_path, b"not-a-directory").unwrap();
        let resp_secret_err = patch_account_http(
            State(w.clone()),
            Path("fb_patch".to_owned()),
            Json(PatchAccountBody {
                label: None,
                account_handle: None,
                display_name: None,
                browser_bot_id: None,
                bridge_url: None,
                cdp_url: None,
                bridge_token: Some("new-secret-token".to_owned()),
                page_access_token: None,
                poll_interval_secs: None,
                enabled: None,
                ingest_groups: None,
            }),
        )
        .await;
        assert_eq!(resp_secret_err.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let _ = std::fs::remove_file(&secrets_path);

        // 4. SQLite write failures in put_grants_http and delete_account_http propagate as 500.
        history
            .db()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_grant_insert BEFORE INSERT ON messenger_bot_grants
                 BEGIN SELECT RAISE(ABORT, 'simulated grant write failure'); END;
                 CREATE TRIGGER fail_acc_delete BEFORE DELETE ON messenger_accounts
                 BEGIN SELECT RAISE(ABORT, 'simulated account delete failure'); END;",
            )
            .unwrap();

        let grant_err = put_grants_http(
            State(w.clone()),
            Path("fb_patch".to_owned()),
            Json(PutGrantsBody::Single(GrantEntryInput {
                bot_name: "Jarvis".to_owned(),
                access: "read_draft".to_owned(),
                allow_groups: Some(false),
                chat_allowlist: None,
            })),
        )
        .await;
        assert_eq!(grant_err.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let del_err = delete_account_http(State(w.clone()), Path("fb_patch".to_owned())).await;
        assert_eq!(del_err.status(), StatusCode::INTERNAL_SERVER_ERROR);

        mgr.stop_poller("fb_patch");
    }
}
