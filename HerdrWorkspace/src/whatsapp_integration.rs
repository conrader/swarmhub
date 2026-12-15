//! Native WhatsApp Integration: operator REST API, bot-callable MCP tools & CLI, per-bot grant
//! enforcement, FTS5 message search, and operator-approved immutable outbound drafts.

use crate::{
    Workspace, bots,
    helpers::{Action, cli as road},
    history::{History, now},
    whatsapp_bridge::{BridgeManager, IngestMessage, SendError, manager_for, random_hex_id, upsert_message_row},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post, put},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

const MAX_CHATS_LIMIT: usize = 50;
const DEFAULT_CHATS_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 30;
const DEFAULT_SEARCH_LIMIT: usize = 15;
const MAX_READ_LIMIT: usize = 50;
const DEFAULT_READ_LIMIT: usize = 25;
const MAX_DRAFT_BODY_BYTES: usize = 16 * 1024;
const MAX_LABEL_CHARS: usize = 80;

pub(crate) const CLI_USAGE: &str = "WhatsApp:
  swarmhub-herdr whatsapp chats [--account ID] [--limit N]
  swarmhub-herdr whatsapp search QUERY [--account ID] [--chat JID] [--limit N]
  swarmhub-herdr whatsapp read CHAT_JID [--account ID] [--limit N]
  swarmhub-herdr whatsapp draft CHAT_JID BODY [--account ID] [--recipient NAME] [--mode approval|self_chat]";

/// Bot-callable WhatsApp operations. Deliberately excludes approve/send/account management so bots
/// can NEVER self-approve drafts or send directly to third parties.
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
        chat_jid: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Read {
        #[serde(default)]
        account_id: Option<String>,
        chat_jid: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    Draft {
        #[serde(default)]
        account_id: Option<String>,
        chat_jid: String,
        #[serde(default)]
        recipient_name: Option<String>,
        body: String,
        /// `approval` (default): queue in `whatsapp_outbound_drafts` for operator approval.
        /// `self_chat`: also preview the draft into the owner's own self-chat (requires
        /// `self_chat_drafts = 1`); never delivers to third parties.
        #[serde(default)]
        mode: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BotGrant {
    pub bot_name: String,
    pub access: String,
    pub allow_groups: bool,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OutboundDraft {
    pub id: String,
    pub account_id: String,
    pub bot_name: String,
    pub chat_jid: String,
    pub recipient_name: String,
    pub body: String,
    pub status: String,
    pub card_id: Option<String>,
    pub provider_msg_id: Option<String>,
    pub error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AccountSummary {
    pub id: String,
    pub label: String,
    pub phone_number: Option<String>,
    pub jid: Option<String>,
    pub status: String,
    pub enabled: bool,
    pub ingest_groups: bool,
    pub self_chat_drafts: bool,
    pub last_connected_ms: Option<i64>,
    pub last_error: Option<String>,
    pub cleanup_failed: bool,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub chat_count: i64,
    pub message_count: i64,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
    pub grants: Vec<BotGrant>,
    pub pending_drafts: Vec<OutboundDraft>,
}

#[derive(Clone, Debug, Serialize)]
struct AccountsResponse {
    accounts: Vec<AccountSummary>,
    bots: Vec<String>,
    bridge_ready: bool,
    bridge_dir: String,
    bridge_hint: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct QrResponse {
    account_id: String,
    status: String,
    qr: Option<String>,
    expires_ms: Option<i64>,
    last_error: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAccountBody {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    ingest_groups: Option<bool>,
    #[serde(default)]
    self_chat_drafts: Option<bool>,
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
    self_chat_drafts: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantEntryInput {
    bot_name: String,
    access: String,
    #[serde(default)]
    allow_groups: bool,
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

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/api/integrations/whatsapp/accounts",
            get(list_accounts_http).post(create_account_http),
        )
        .route("/api/integrations/whatsapp/accounts/{id}", patch(patch_account_http))
        .route("/api/integrations/whatsapp/accounts/{id}/qr", get(account_qr_http))
        .route("/api/integrations/whatsapp/accounts/{id}/connect", post(connect_account_http))
        .route("/api/integrations/whatsapp/accounts/{id}/disconnect", post(disconnect_account_http))
        .route("/api/integrations/whatsapp/accounts/{id}/logout", post(logout_account_http))
        .route("/api/integrations/whatsapp/accounts/{id}/grants", put(put_grants_http))
        .route("/api/integrations/whatsapp/drafts/{id}/approve", post(approve_draft_http))
        .route("/api/integrations/whatsapp/drafts/{id}/reject", post(reject_draft_http))
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn validate_label(raw: &str) -> Result<String, String> {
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

fn validate_access(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok("none"),
        "read" => Ok("read"),
        "read_draft" => Ok("read_draft"),
        _ => Err("access must be 'none', 'read', or 'read_draft'.".into()),
    }
}

fn validate_chat_jid(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let valid = trimmed.split_once('@').is_some_and(|(user, domain)| {
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        match domain {
            "s.whatsapp.net" | "lid" => digits(user),
            "g.us" => digits(user) || user.split_once('-').is_some_and(|(a,b)| digits(a) && digits(b)),
            _ => false,
        }
    });
    if !valid || trimmed.len() > 160 || raw != trimmed
    {
        return Err("chat_jid must be a WhatsApp user or group JID without whitespace.".into());
    }
    Ok(trimmed.to_owned())
}

fn validate_draft_body(raw: &str) -> Result<String, String> {
    let normalized = raw.replace("\r\n", "\n");
    if normalized.trim().is_empty() {
        return Err("Draft body must not be empty.".into());
    }
    if normalized.len() > MAX_DRAFT_BODY_BYTES {
        return Err(format!(
            "Draft body must be at most {} bytes.",
            MAX_DRAFT_BODY_BYTES
        ));
    }
    if normalized
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err("Draft body contains invalid control characters.".into());
    }
    Ok(normalized)
}

fn account_summary(
    db: &Connection,
    bridge: &BridgeManager,
    account_id: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<AccountSummary>> {
    let row = db
        .query_row(
            "SELECT id, label, phone_number, jid, status, enabled, ingest_groups,
                    self_chat_drafts, last_connected_ms, last_error, created_ms, updated_ms
             FROM whatsapp_accounts WHERE id = ?1",
            [account_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)? != 0,
                    row.get::<_, i64>(6)? != 0,
                    row.get::<_, i64>(7)? != 0,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, i64>(10)?,
                    row.get::<_, i64>(11)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        label,
        phone_number,
        jid,
        mut status,
        enabled,
        ingest_groups,
        self_chat_drafts,
        last_connected_ms,
        mut last_error,
        created_ms,
        updated_ms,
    )) = row
    else {
        return Ok(None);
    };

    if let Some(live) = bridge.live_state(&id) {
        status = live.status;
        if live.last_error.is_some() || status == "connected" {
            last_error = live.last_error;
        }
    }

    let qr_state = bridge.current_qr(&id, now_ms);
    let chat_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM whatsapp_chats WHERE account_id = ?1",
        [&id],
        |row| row.get(0),
    )?;
    let message_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM whatsapp_messages WHERE account_id = ?1",
        [&id],
        |row| row.get(0),
    )?;

    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, updated_ms
         FROM whatsapp_bot_grants WHERE account_id = ?1 ORDER BY lower(bot_name) ASC",
    )?;
    let grants = grant_stmt
        .query_map([&id], |row| {
            Ok(BotGrant {
                bot_name: row.get(0)?,
                access: row.get(1)?,
                allow_groups: row.get::<_, i64>(2)? != 0,
                updated_ms: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut draft_stmt = db.prepare(
        "SELECT id, account_id, bot_name, chat_jid, recipient_name, body, status,
                card_id, provider_msg_id, error, created_ms, updated_ms
         FROM whatsapp_outbound_drafts
         WHERE account_id = ?1 AND status IN ('pending', 'approved')
         ORDER BY created_ms DESC",
    )?;
    let pending_drafts = draft_stmt
        .query_map([&id], read_draft_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let cleanup_failed = status == "logged_out" && bridge.auth_dir(&id).try_exists().unwrap_or(true);
    Ok(Some(AccountSummary {
        cleanup_failed,
        id,
        label,
        phone_number,
        jid,
        status,
        enabled,
        ingest_groups,
        self_chat_drafts,
        last_connected_ms,
        last_error,
        created_ms,
        updated_ms,
        chat_count,
        message_count,
        qr: qr_state.as_ref().map(|q| q.qr.clone()),
        qr_expires_ms: qr_state.as_ref().map(|q| q.expires_ms),
        grants,
        pending_drafts,
    }))
}

fn read_draft_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboundDraft> {
    Ok(OutboundDraft {
        id: row.get(0)?,
        account_id: row.get(1)?,
        bot_name: row.get(2)?,
        chat_jid: row.get(3)?,
        recipient_name: row.get(4)?,
        body: row.get(5)?,
        status: row.get(6)?,
        card_id: row.get(7)?,
        provider_msg_id: row.get(8)?,
        error: row.get(9)?,
        created_ms: row.get(10)?,
        updated_ms: row.get(11)?,
    })
}

fn list_account_summaries(
    db: &Connection,
    bridge: &BridgeManager,
    now_ms: i64,
) -> rusqlite::Result<Vec<AccountSummary>> {
    let mut stmt = db.prepare("SELECT id FROM whatsapp_accounts ORDER BY created_ms ASC")?;
    let ids = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(summary) = account_summary(db, bridge, &id, now_ms)? {
            out.push(summary);
        }
    }
    Ok(out)
}

async fn list_accounts_http(State(w): State<Workspace>) -> Response {
    let bridge = manager_for(&w.history);
    let avail = bridge.availability_async().await;
    let now_ms = now();
    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    let accounts = match list_account_summaries(&db, &bridge, now_ms) {
        Ok(list) => list,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load WhatsApp accounts.",
            );
        }
    };
    let bot_names: Vec<String> = bots::all(&db)
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.name)
        .collect();
    Json(AccountsResponse {
        accounts,
        bots: bot_names,
        bridge_ready: avail.ready,
        bridge_dir: avail.bridge_dir,
        bridge_hint: avail.hint,
    })
    .into_response()
}

async fn create_account_http(
    State(w): State<Workspace>,
    Json(body): Json<CreateAccountBody>,
) -> Response {
    let label = match body.label.as_deref() {
        Some(raw) => match validate_label(raw) {
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => "Personal".to_owned(),
    };
    let ingest_groups = body.ingest_groups.unwrap_or(true);
    let self_chat_drafts = body.self_chat_drafts.unwrap_or(true);
    let id = random_hex_id();
    let ts = now();

    {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        if db
            .execute(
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
            .is_err()
        {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not create WhatsApp account.");
        }
    }

    let bridge = manager_for(&w.history);
    if let Err(err) = bridge.connect(&id) {
        if let Ok(db) = w.history.db() {
            let _ = db.execute(
                "DELETE FROM whatsapp_accounts WHERE id=?1 AND jid IS NULL
                 AND NOT EXISTS(SELECT 1 FROM whatsapp_messages WHERE account_id=?1)
                 AND NOT EXISTS(SELECT 1 FROM whatsapp_chats WHERE account_id=?1)
                 AND NOT EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE account_id=?1)
                 AND NOT EXISTS(SELECT 1 FROM whatsapp_bot_grants WHERE account_id=?1)", [id],
            );
        }
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => (StatusCode::CREATED, Json(summary)).into_response(),
        _ => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Created account could not be loaded."),
    }
}

async fn account_qr_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let now_ms = now();
    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT status, last_error FROM whatsapp_accounts WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .unwrap_or(None);
    let Some((db_status, db_error)) = row else {
        return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
    };
    let bridge = manager_for(&w.history);
    let live = bridge.live_state(&id);
    let qr = bridge.current_qr(&id, now_ms);
    let status = live.as_ref().map(|s| s.status.clone()).unwrap_or(db_status);
    let last_error = live
        .as_ref()
        .and_then(|s| s.last_error.clone())
        .or(db_error);

    Json(QrResponse {
        account_id: id,
        status,
        qr: qr.as_ref().map(|q| q.qr.clone()),
        expires_ms: qr.as_ref().map(|q| q.expires_ms),
        last_error,
    })
    .into_response()
}

async fn connect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
        }
    }

    let bridge = manager_for(&w.history);
    if let Err(err) = bridge.connect(&id) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
    }
}

async fn disconnect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
        }
    }
    let bridge = manager_for(&w.history);
    if let Err(reason) = bridge.disconnect(&id) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, reason);
    }
    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
    }
}

async fn logout_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
        }
    }
    let bridge = manager_for(&w.history);
    let remote_unlinked = match bridge.logout(&id).await {
        Ok(confirmed) => confirmed,
        Err(reason) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => {
            let mut response = json!(summary);
            response["remote_unlinked"] = json!(remote_unlinked);
            Json(response).into_response()
        }
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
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

    let mut should_disconnect = false;
    {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
        }
        let ts = now();
        let enabled_i = body.enabled.map(|v| if v { 1 } else { 0 });
        let ingest_groups_i = body.ingest_groups.map(|v| if v { 1 } else { 0 });
        let self_chat_i = body.self_chat_drafts.map(|v| if v { 1 } else { 0 });
        if db
            .execute(
                "UPDATE whatsapp_accounts
                 SET label = COALESCE(?2, label),
                     enabled = COALESCE(?3, enabled),
                     ingest_groups = COALESCE(?4, ingest_groups),
                     self_chat_drafts = COALESCE(?5, self_chat_drafts),
                     updated_ms = ?6
                 WHERE id = ?1",
                params![id, validated_label, enabled_i, ingest_groups_i, self_chat_i, ts],
            )
            .is_err()
        {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not update WhatsApp account.");
        }
        if body.enabled == Some(false) {
            should_disconnect = true;
        }
    }

    let bridge = manager_for(&w.history);
    if should_disconnect {
        if let Err(reason) = bridge.disconnect(&id) {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, reason);
        }
    }

    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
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
        if bot_name.is_empty() || bot_name.chars().count() > 80 || bot_name.chars().any(char::is_control) {
            return json_error(StatusCode::BAD_REQUEST, "bot_name must be 1 to 80 plain characters.");
        }
        let access = match validate_access(&entry.access) {
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        };
        normalized.push((bot_name, access, entry.allow_groups));
    }

    let Ok(mut db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
            [&id],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
    }

    let ts = now();
    let Ok(tx) = db.transaction() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not start grant update transaction.");
    };
    if !tx.query_row(
        "SELECT jid IS NOT NULL AND status='connected' AND enabled=1 FROM whatsapp_accounts WHERE id=?1",
        [&id], |r| r.get::<_, bool>(0),
    ).unwrap_or(false) {
        return json_error(StatusCode::CONFLICT, "Pair a WhatsApp identity before granting access.");
    }
    for (bot_name, access, allow_groups) in normalized {
        if tx
            .execute(
                "INSERT INTO whatsapp_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                   access = excluded.access,
                   allow_groups = excluded.allow_groups,
                   updated_ms = excluded.updated_ms",
                params![id, bot_name, access, if allow_groups { 1 } else { 0 }, ts],
            )
            .is_err()
        {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not save bot grant.");
        }
    }
    if tx.commit().is_err() {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not commit bot grants.");
    }
    w.history.notify_changed();

    let bridge = manager_for(&w.history);
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
    }
}

/// Claim once before dispatch. The durable approved claim stays visible
/// and cannot be retried if delivery is uncertain.
pub(crate) async fn approve_draft(
    history: &History,
    bridge: &Arc<BridgeManager>,
    draft_id: &str,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let ts = now();
    let (draft, owner) = {
        let mut db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.".to_owned(),
            )
        })?;
        let tx = db.transaction().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open draft approval transaction.".to_owned(),
            )
        })?;
        let existing = tx
            .query_row(
                "SELECT id, account_id, bot_name, chat_jid, recipient_name, body, status,
                        card_id, provider_msg_id, error, created_ms, updated_ms
                 FROM whatsapp_outbound_drafts WHERE id = ?1",
                [draft_id],
                read_draft_row,
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WhatsApp draft.".to_owned(),
                )
            })?;
        let Some(existing) = existing else {
            return Err((StatusCode::NOT_FOUND, "WhatsApp draft not found.".to_owned()));
        };
        if existing.status != "pending" {
            return Err((
                StatusCode::CONFLICT,
                format!("Draft is already '{}' and cannot be approved again.", existing.status),
            ));
        }
        validate_chat_jid(&existing.chat_jid).map_err(|e| (StatusCode::CONFLICT, e))?;
        let owner: String = tx.query_row(
            "SELECT jid FROM whatsapp_accounts WHERE id=?1 AND enabled=1 AND status='connected'",
            [&existing.account_id], |r| r.get(0),
        ).map_err(|_| (StatusCode::CONFLICT, "Connect the verified sender before approving.".to_owned()))?;
        let claimed = tx
            .execute(
                "UPDATE whatsapp_outbound_drafts
                 SET status = 'approved', error = 'Delivery unconfirmed. Check WhatsApp before resending.', updated_ms = ?2
                 WHERE id = ?1 AND status = 'pending'",
                params![draft_id, ts],
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not mark draft approved.".to_owned(),
                )
            })?;
        if claimed == 0 {
            return Err((
                StatusCode::CONFLICT,
                "Draft was already acted on.".to_owned(),
            ));
        }
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit draft approval.".to_owned(),
            )
        })?;
        (existing, owner)
    };
    history.notify_changed();

    // A dismissal during dispatch must not suppress the eventual receipt or failure.
    // Only the caller that claimed this pending draft reaches these updates.
    match bridge
        .send_message(&draft.account_id, &owner, &draft.chat_jid, &draft.body)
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
            if !matches!(db.execute(
                "UPDATE whatsapp_outbound_drafts
                 SET status = 'sent', provider_msg_id = ?2, error = NULL, updated_ms = ?3
                 WHERE id = ?1 AND status IN ('approved', 'rejected')",
                params![draft_id, msg_id, done_ms],
            ), Ok(1)) {
                return Err((StatusCode::INTERNAL_SERVER_ERROR, format!(
                    "WhatsApp confirmed message {msg_id}, but the receipt could not be saved. Do not resend."
                )));
            }
            // Record the sent message locally so chat history reflects it immediately.
            if upsert_message_row(
                &db,
                &draft.account_id,
                &IngestMessage {
                    id: msg_id.clone(),
                    chat_jid: draft.chat_jid.clone(),
                    chat_name: None,
                    is_group: draft.chat_jid.ends_with("@g.us"),
                    sender_jid: String::new(),
                    sender_name: "Me".into(),
                    from_me: true,
                    body: draft.body.clone(),
                    media_type: None,
                    timestamp_ms: done_ms,
                    raw_json: None,
                },
                draft.chat_jid.ends_with("@g.us"),
            ).is_err() {
                eprintln!("WhatsApp receipt saved for draft {draft_id}, but local chat history update failed.");
            }
            history.notify_changed();
            let updated = db
                .query_row(
                    "SELECT id, account_id, bot_name, chat_jid, recipient_name, body, status,
                            card_id, provider_msg_id, error, created_ms, updated_ms
                     FROM whatsapp_outbound_drafts WHERE id = ?1",
                    [draft_id],
                    read_draft_row,
                )
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not reload sent draft.".to_owned(),
                    )
                })?;
            Ok(updated)
        }
        Err(SendError::Unconfirmed(reason)) => Err((
            StatusCode::BAD_GATEWAY,
            format!("Delivery unconfirmed ({reason}). Check WhatsApp before resending."),
        )),
        Err(SendError::NotSent(reason)) => {
            let recorded = history.db().is_ok_and(|db| matches!(db.execute(
                "UPDATE whatsapp_outbound_drafts
                 SET status = 'failed', error = ?2, updated_ms = ?3
                 WHERE id = ?1 AND status IN ('approved', 'rejected')",
                params![draft_id, reason, now()],
            ), Ok(1)));
            if !recorded {
                return Err((StatusCode::INTERNAL_SERVER_ERROR,
                    format!("WhatsApp did not send ({reason}), but the failure could not be saved.")));
            }
            history.notify_changed();
            Err((StatusCode::BAD_GATEWAY, reason))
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
            "SELECT status FROM whatsapp_outbound_drafts WHERE id = ?1",
            [draft_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read WhatsApp draft.".to_owned(),
            )
        })?;
    let Some(status) = existing else {
        return Err((StatusCode::NOT_FOUND, "WhatsApp draft not found.".to_owned()));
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
    // Dismissal acknowledges uncertainty without implying the send was cancelled.
    let changed = db.execute(
        "UPDATE whatsapp_outbound_drafts
         SET status = 'rejected', error = CASE WHEN status = 'approved' THEN error ELSE ?2 END,
             updated_ms = ?3
         WHERE id = ?1 AND status = ?4",
        params![draft_id, clean_reason, ts, expected],
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reject draft.".to_owned(),
        )
    })?;
    if changed == 0 {
        return Err((StatusCode::CONFLICT, "Draft was already acted on.".to_owned()));
    }
    history.notify_changed();
    db.query_row(
        "SELECT id, account_id, bot_name, chat_jid, recipient_name, body, status,
                card_id, provider_msg_id, error, created_ms, updated_ms
         FROM whatsapp_outbound_drafts WHERE id = ?1",
        [draft_id],
        read_draft_row,
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload rejected draft.".to_owned(),
        )
    })
}

async fn approve_draft_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let bridge = manager_for(&w.history);
    match approve_draft(&w.history, &bridge, &id).await {
        Ok(draft) => Json(draft).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn reject_draft_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Option<Json<RejectDraftBody>>,
) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    match reject_draft(&w.history, &id, body.reason.as_deref(), body.dismiss_approved) {
        Ok(draft) => Json(draft).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

// ---------------------------------------------------------------------------
// Bot-callable execution (MCP tools + CLI via authenticated launch key)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ResolvedGrant {
    account_id: String,
    account_label: String,
    account_jid: Option<String>,
    self_chat_drafts: bool,
    access: String,
    allow_groups: bool,
}

fn resolve_bot_grant(
    db: &Connection,
    bot: &bots::Bot,
    requested_account: Option<&str>,
    require_draft: bool,
) -> Result<ResolvedGrant, String> {
    let mut stmt = db
        .prepare(
            "SELECT a.id, a.label, a.jid, a.self_chat_drafts, g.access, g.allow_groups
             FROM whatsapp_bot_grants g
             JOIN whatsapp_accounts a ON a.id = g.account_id
             WHERE a.enabled = 1 AND a.jid IS NOT NULL AND a.status = 'connected'
               AND (lower(g.bot_name) = lower(?1) OR lower(g.bot_name) = lower(?2))
               AND g.access != 'none'
             ORDER BY a.created_ms ASC",
        )
        .map_err(|_| "Could not check WhatsApp permissions.".to_owned())?;
    let granted: Vec<ResolvedGrant> = stmt
        .query_map(params![bot.name, bot.id], |row| {
            Ok(ResolvedGrant {
                account_id: row.get(0)?,
                account_label: row.get(1)?,
                account_jid: row.get(2)?,
                self_chat_drafts: row.get::<_, i64>(3)? != 0,
                access: row.get(4)?,
                allow_groups: row.get::<_, i64>(5)? != 0,
            })
        })
        .map_err(|_| "Could not read WhatsApp grants.".to_owned())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Could not decode WhatsApp grants.".to_owned())?;

    let selected = if let Some(raw_id) = requested_account.map(str::trim).filter(|s| !s.is_empty()) {
        let mut matches = granted.into_iter()
            .filter(|g| g.account_id == raw_id || g.account_label.eq_ignore_ascii_case(raw_id));
        let first = matches.next();
        if matches.next().is_some() {
            return Err("Ambiguous WhatsApp account. Specify a unique account ID.".into());
        }
        first.ok_or_else(|| {
                format!(
                    "Permission denied: bot '{}' does not have WhatsApp access to account '{}'.",
                    bot.name, raw_id
                )
            })?
    } else {
        match granted.len() {
            0 => {
                return Err(format!(
                    "Permission denied: bot '{}' has no granted WhatsApp account. Ask the operator to grant access in Settings.",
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
                    "Multiple WhatsApp accounts are granted ({choices}). Specify `account_id`."
                ));
            }
        }
    };

    if require_draft && selected.access != "read_draft" {
        return Err(format!(
            "Permission denied: bot '{}' has '{}' access on WhatsApp account '{}' (requires 'read_draft' to create drafts).",
            bot.name, selected.access, selected.account_label
        ));
    }
    if !matches!(selected.access.as_str(), "read" | "read_draft") {
        return Err(format!(
            "Permission denied: bot '{}' does not have read access to WhatsApp account '{}'.",
            bot.name, selected.account_label
        ));
    }
    Ok(selected)
}

fn chat_is_group(db: &Connection, account_id: &str, chat_jid: &str) -> bool {
    if chat_jid.ends_with("@g.us") {
        return true;
    }
    db.query_row(
        "SELECT is_group FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
        params![account_id, chat_jid],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some_and(|v| v != 0)
}

/// Converts user search text into a safe FTS5 MATCH query by quoting each whitespace token.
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

/// Normalizes a Baileys user JID such as `15551234567:4@s.whatsapp.net` to `15551234567@s.whatsapp.net`
/// for owner self-chat delivery.
pub(crate) fn normalize_self_jid(raw_jid: &str) -> Option<String> {
    let (user, domain) = raw_jid.split_once('@')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut parts = user.split(':');
    let base = parts.next()?;
    if domain != "s.whatsapp.net" || !digits(base)
        || parts.next().is_some_and(|device| !digits(device)) || parts.next().is_some()
    {
        return None;
    }
    Some(format!("{base}@{domain}"))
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
                return Err("Helpers cannot access WhatsApp tools directly. Report back to your parent bot.".into());
            }
            bots::Who::Nobody => {
                return Err("This terminal is not registered to a SwarmHub bot.".into());
            }
        }
    };
    let bridge = manager_for(&w.history);
    execute_bot_command(&w.history, &bridge, &bot, command).await
}

/// JSON-RPC MCP tool definitions for WhatsApp (read/search/draft only; never direct send/approve).
pub(crate) fn mcp_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "whatsapp_chats",
            "description": "List recent WhatsApp chats accessible to this bot (enforces per-bot access grants and group-chat permissions).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label when multiple accounts are granted." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of recent chats to return (default 20, max 50)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_search",
            "description": "Full-text search (FTS5) across WhatsApp messages in chats accessible to this bot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search terms to match against message body and sender name." },
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label." },
                    "chat_jid": { "type": "string", "description": "Optional chat JID to scope the search to one conversation." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Maximum matching messages to return (default 15, max 30)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_read",
            "description": "Read recent messages in a specific WhatsApp chat JID (chronological order, bounded limit <= 50).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_jid": { "type": "string", "description": "WhatsApp chat JID (e.g. 15551234567@s.whatsapp.net or 120363...@g.us)." },
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum messages to read (default 25, max 50)." }
                },
                "required": ["chat_jid"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_draft",
            "description": "Create an immutable outbound WhatsApp draft for operator approval. Bots NEVER send directly to third parties. Requires 'read_draft' access.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_jid": { "type": "string", "description": "Destination WhatsApp chat JID." },
                    "body": { "type": "string", "description": "Exact plain-text message body to draft." },
                    "recipient_name": { "type": "string", "description": "Optional human-readable recipient or group name." },
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label." },
                    "mode": {
                        "type": "string",
                        "enum": ["approval", "self_chat"],
                        "description": "'approval' (default) queues the draft for operator approval; 'self_chat' also sends a preview to the owner's own self-chat if enabled."
                    }
                },
                "required": ["chat_jid", "body"],
                "additionalProperties": false
            }
        }),
    ]
}

/// Core bot tool executor (separated from `Workspace` so unit tests can exercise it directly).
pub(crate) async fn execute_bot_command(
    history: &History,
    bridge: &Arc<BridgeManager>,
    bot: &bots::Bot,
    command: Command,
) -> Result<String, String> {
    match command {
        Command::Chats { account_id, limit } => {
            let limit = limit.unwrap_or(DEFAULT_CHATS_LIMIT).clamp(1, MAX_CHATS_LIMIT);
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), false)?;
            let mut stmt = db
                .prepare(
                    "SELECT jid, name, is_group, last_message_ms, unread_count
                     FROM whatsapp_chats
                     WHERE account_id = ?1 AND (?2 = 1 OR is_group = 0)
                     ORDER BY COALESCE(last_message_ms, 0) DESC
                     LIMIT ?3",
                )
                .map_err(|_| "Could not query WhatsApp chats.".to_owned())?;
            let rows: Vec<Value> = stmt
                .query_map(
                    params![grant.account_id, if grant.allow_groups { 1 } else { 0 }, limit as i64],
                    |row| {
                        Ok(json!({
                            "jid": row.get::<_, String>(0)?,
                            "name": row.get::<_, String>(1)?,
                            "is_group": row.get::<_, i64>(2)? != 0,
                            "last_message_ms": row.get::<_, Option<i64>>(3)?,
                            "unread_count": row.get::<_, i64>(4)?,
                        }))
                    },
                )
                .map_err(|_| "Could not list WhatsApp chats.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode WhatsApp chats.".to_owned())?;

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
            chat_jid,
            limit,
        } => {
            let limit = limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT);
            let fts_query = build_fts_query(&query)?;
            let chat_filter = match chat_jid {
                Some(raw) => Some(validate_chat_jid(&raw)?),
                None => None,
            };
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), false)?;
            if let Some(ref jid) = chat_filter
                && !grant.allow_groups
                && chat_is_group(&db, &grant.account_id, jid)
            {
                return Err("Permission denied: group chat access is disabled for this bot.".into());
            }

            let mut stmt = db
                .prepare(
                    "SELECT m.id, m.chat_jid, COALESCE(c.name, m.chat_jid), COALESCE(c.is_group, 0),
                            m.sender_jid, m.sender_name, m.from_me, m.body, m.media_type, m.timestamp_ms
                     FROM whatsapp_messages_fts f
                     JOIN whatsapp_messages m ON m.rowid = f.rowid
                     LEFT JOIN whatsapp_chats c ON c.account_id = m.account_id AND c.jid = m.chat_jid
                     WHERE whatsapp_messages_fts MATCH ?1
                       AND m.account_id = ?2
                       AND (?3 IS NULL OR m.chat_jid = ?3)
                       AND (?4 = 1 OR (COALESCE(c.is_group, 0) = 0 AND m.chat_jid NOT LIKE '%@g.us'))
                     ORDER BY m.timestamp_ms DESC
                     LIMIT ?5",
                )
                .map_err(|e| format!("Could not prepare WhatsApp search: {e}"))?;
            let hits: Vec<Value> = stmt
                .query_map(
                    params![
                        fts_query,
                        grant.account_id,
                        chat_filter,
                        if grant.allow_groups { 1 } else { 0 },
                        limit as i64,
                    ],
                    |row| {
                        Ok(json!({
                            "id": row.get::<_, String>(0)?,
                            "chat_jid": row.get::<_, String>(1)?,
                            "chat_name": row.get::<_, String>(2)?,
                            "is_group": row.get::<_, i64>(3)? != 0,
                            "sender_jid": row.get::<_, String>(4)?,
                            "sender_name": row.get::<_, String>(5)?,
                            "from_me": row.get::<_, i64>(6)? != 0,
                            "body": row.get::<_, String>(7)?,
                            "media_type": row.get::<_, Option<String>>(8)?,
                            "timestamp_ms": row.get::<_, i64>(9)?,
                        }))
                    },
                )
                .map_err(|e| format!("WhatsApp search failed: {e}"))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| format!("Could not decode WhatsApp search results: {e}"))?;

            Ok(json!({
                "account_id": grant.account_id,
                "query": query.trim(),
                "matches": hits,
            })
            .to_string())
        }
        Command::Read {
            account_id,
            chat_jid,
            limit,
        } => {
            let chat_jid = validate_chat_jid(&chat_jid)?;
            let limit = limit.unwrap_or(DEFAULT_READ_LIMIT).clamp(1, MAX_READ_LIMIT);
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), false)?;
            if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_jid) {
                return Err("Permission denied: group chat access is disabled for this bot.".into());
            }

            let chat_name: String = db
                .query_row(
                    "SELECT name FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
                    params![grant.account_id, chat_jid],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or_else(|| chat_jid.clone());

            let mut stmt = db
                .prepare(
                    "SELECT id, sender_jid, sender_name, from_me, body, media_type, timestamp_ms
                     FROM whatsapp_messages
                     WHERE account_id = ?1 AND chat_jid = ?2
                     ORDER BY timestamp_ms DESC
                     LIMIT ?3",
                )
                .map_err(|_| "Could not read WhatsApp messages.".to_owned())?;
            let mut messages: Vec<Value> = stmt
                .query_map(params![grant.account_id, chat_jid, limit as i64], |row| {
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "sender_jid": row.get::<_, String>(1)?,
                        "sender_name": row.get::<_, String>(2)?,
                        "from_me": row.get::<_, i64>(3)? != 0,
                        "body": row.get::<_, String>(4)?,
                        "media_type": row.get::<_, Option<String>>(5)?,
                        "timestamp_ms": row.get::<_, i64>(6)?,
                    }))
                })
                .map_err(|_| "Could not query WhatsApp messages.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode WhatsApp messages.".to_owned())?;
            messages.reverse();

            Ok(json!({
                "account_id": grant.account_id,
                "chat_jid": chat_jid,
                "chat_name": chat_name,
                "messages": messages,
            })
            .to_string())
        }
        Command::Draft {
            account_id,
            chat_jid,
            recipient_name,
            body,
            mode,
        } => {
            let chat_jid = validate_chat_jid(&chat_jid)?;
            let body = validate_draft_body(&body)?;
            let mode = mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("approval")
                .to_ascii_lowercase();
            if !matches!(mode.as_str(), "approval" | "self_chat") {
                return Err("Draft `mode` must be 'approval' or 'self_chat'.".into());
            }

            let draft_id = random_hex_id();
            let ts = now();
            let (grant, resolved_recipient) = {
                let db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), true)?;
                if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_jid) {
                    return Err("Permission denied: group chat drafting is disabled for this bot.".into());
                }
                let recipient = db.query_row(
                    "SELECT name FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
                    params![grant.account_id, chat_jid],
                    |row| row.get::<_, String>(0),
                ).optional().map_err(|_| "Could not resolve WhatsApp chat.")?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| recipient_name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()))
                    .unwrap_or_else(|| chat_jid.clone());

                db.execute(
                    "INSERT INTO whatsapp_outbound_drafts
                        (id, account_id, bot_name, chat_jid, recipient_name, body, status, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?7)",
                    params![
                        draft_id,
                        grant.account_id,
                        bot.name,
                        chat_jid,
                        recipient,
                        body,
                        ts,
                    ],
                )
                .map_err(|_| "Could not store WhatsApp outbound draft.".to_owned())?;
                history.notify_changed();
                (grant, recipient)
            };

            let mut self_chat_msg_id: Option<String> = None;
            let mut self_chat_note: Option<String> = None;
            if mode == "self_chat" {
                if !grant.self_chat_drafts {
                    self_chat_note = Some(
                        "Self-chat drafts are disabled for this account; queued for operator approval instead."
                            .into(),
                    );
                } else {
                    if let Some(owner) = grant.account_jid.as_deref()
                        && let Some(self_jid) = normalize_self_jid(owner)
                    {
                        let preview = format!(
                            "[SwarmHub Draft #{draft_id} by {} for {} ({})]\n\n{}",
                            bot.name, resolved_recipient, chat_jid, body
                        );
                        match bridge.send_message(&grant.account_id, owner, &self_jid, &preview).await {
                            Ok(msg_id) => {
                                self_chat_msg_id = Some(msg_id);
                                self_chat_note = Some(
                                    "Preview posted to your self-chat. Sending to the recipient still requires explicit operator approval."
                                        .into(),
                                );
                            }
                            Err(SendError::NotSent(err) | SendError::Unconfirmed(err)) => {
                                self_chat_note = Some(format!(
                                    "Could not post self-chat preview ({err}); draft remains queued for operator approval."
                                ));
                            }
                        }
                    } else {
                        self_chat_note = Some(
                            "Owner JID is not available yet; draft remains queued for operator approval."
                                .into(),
                        );
                    }
                }
            }

            Ok(json!({
                "draft_id": draft_id,
                "account_id": grant.account_id,
                "chat_jid": chat_jid,
                "recipient_name": resolved_recipient,
                "status": "pending",
                "mode": mode,
                "self_chat_msg_id": self_chat_msg_id,
                "note": self_chat_note.unwrap_or_else(|| "Draft queued for operator approval. Bots cannot send directly to third parties.".into()),
            })
            .to_string())
        }
    }
}

// ---------------------------------------------------------------------------
// CLI: `swarmhub-herdr whatsapp chats|search|read|draft`
// ---------------------------------------------------------------------------

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let command = parse_cli(&args)?;
    let said = road::ask(
        Action::Bot(bots::cli::Ask::Whatsapp { command }),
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
                        limit = Some(v.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
                    }
                    other => return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}")),
                }
                i += 1;
            }
            Ok(Command::Chats { account_id, limit })
        }
        "search" => {
            let mut account_id = None;
            let mut chat_jid = None;
            let mut limit = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("Missing value after --account.")?.clone());
                    }
                    "--chat" => {
                        i += 1;
                        chat_jid = Some(rest.get(i).ok_or("Missing value after --chat.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --limit.")?;
                        limit = Some(v.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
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
                chat_jid,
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
                        account_id = Some(rest.get(i).ok_or("Missing value after --account.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --limit.")?;
                        limit = Some(v.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            let Some(chat_jid) = positional.into_iter().next() else {
                return Err(format!("Provide CHAT_JID.\n{CLI_USAGE}"));
            };
            Ok(Command::Read {
                account_id,
                chat_jid,
                limit,
            })
        }
        "draft" => {
            let mut account_id = None;
            let mut recipient_name = None;
            let mut mode = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("Missing value after --account.")?.clone());
                    }
                    "--recipient" => {
                        i += 1;
                        recipient_name = Some(rest.get(i).ok_or("Missing value after --recipient.")?.clone());
                    }
                    "--mode" => {
                        i += 1;
                        mode = Some(rest.get(i).ok_or("Missing value after --mode.")?.clone());
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            if positional.len() < 2 {
                return Err(format!("Provide CHAT_JID and BODY.\n{CLI_USAGE}"));
            }
            let chat_jid = positional.remove(0);
            let body = positional.join(" ");
            Ok(Command::Draft {
                account_id,
                chat_jid,
                recipient_name,
                body,
                mode,
            })
        }
        _ => Err(CLI_USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        triggers::CreateTrigger,
        whatsapp_bridge::{QR_TTL_MS, WorkerCommand, WorkerEvent, mock::MockTransportFactory},
    };
    use std::time::Duration;
    use tempfile::TempDir;

    fn test_history() -> (TempDir, History) {
        let dir = TempDir::new().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        (dir, history)
    }

    fn make_bot(name: &str) -> bots::Bot {
        bots::Bot {
            id: format!("{}-id", name.to_ascii_lowercase()),
            name: name.to_owned(),
            agent_name: name.to_owned(),
            main: name == "Jarvis",
            template: "claude".into(),
            model: String::new(),
            instructions: String::new(),
            projects: Vec::new(),
            may_message: true,
            takes_messages: true,
            takes_initiative: true,
            sleeping: false,
            notifications: true,
            fallback: false,
            noted_launch: None,
            read_through: 0,
            created_ms: 1000,
            updated_ms: 1000,
            revision: 1,
        }
    }

    fn insert_bot_row(db: &Connection, bot: &bots::Bot) {
        db.execute(
            "INSERT INTO bots(id, name, agent_name, main, template, instructions, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, '', 1000, 1000)",
            params![bot.id, bot.name, bot.agent_name, if bot.main { 1 } else { 0 }, bot.template],
        )
        .unwrap();
    }

    fn insert_account(db: &Connection, id: &str, ingest_groups: bool, self_chat_drafts: bool) {
        db.execute(
            "INSERT INTO whatsapp_accounts
                (id, label, status, enabled, ingest_groups, self_chat_drafts, created_ms, updated_ms)
             VALUES (?1, 'Personal', 'disconnected', 1, ?2, ?3, 1000, 1000)",
            params![
                id,
                if ingest_groups { 1 } else { 0 },
                if self_chat_drafts { 1 } else { 0 },
            ],
        )
        .unwrap();
    }

    fn set_grant(db: &Connection, account_id: &str, bot_name: &str, access: &str, allow_groups: bool) {
        db.execute(
            "INSERT INTO whatsapp_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
             VALUES (?1, ?2, ?3, ?4, 1000)
             ON CONFLICT(account_id, bot_name) DO UPDATE SET
               access = excluded.access, allow_groups = excluded.allow_groups",
            params![account_id, bot_name, access, if allow_groups { 1 } else { 0 }],
        )
        .unwrap();
    }

    #[test]
    fn migration_creates_whatsapp_tables_and_fts5() {
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        for table in [
            "whatsapp_accounts",
            "whatsapp_chats",
            "whatsapp_messages",
            "whatsapp_messages_fts",
            "whatsapp_bot_grants",
            "whatsapp_outbound_drafts",
        ] {
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "expected table {table} to exist");
        }
        let version: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, crate::history::latest_version());
        assert!(version >= 136);
        // Re-running migration SQL is idempotent.
        let sql = include_str!("migrate-whatsapp-integration.sql");
        db.execute_batch(sql).unwrap();
    }

    #[tokio::test]
    async fn full_lifecycle_qr_connect_ingest_search_draft_approve_send_disconnect() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory.clone());
        let account_id = "acct-main";
        let jarvis = make_bot("Jarvis");

        {
            let db = history.db().unwrap();
            insert_bot_row(&db, &jarvis);
            insert_account(&db, account_id, true, true);
            db.execute("UPDATE whatsapp_accounts SET jid='15550001111@s.whatsapp.net'", []).unwrap();
            set_grant(&db, account_id, "Jarvis", "read_draft", false);
        }

        // 1. Connect -> spawns mock session
        bridge.connect(account_id).unwrap();
        for _ in 0..40 {
            if factory.wait_for_session(account_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(factory.wait_for_session(account_id));

        // 2. QR emitted -> live status is pairing and QR is cached with expiry
        let t0 = now();
        factory.emit(
            account_id,
            WorkerEvent::Qr {
                qr: "2@TEST_QR_PAYLOAD_12345".into(),
            },
        );
        for _ in 0..40 {
            if bridge.current_qr(account_id, t0).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let qr = bridge.current_qr(account_id, t0).expect("QR should be cached");
        assert_eq!(qr.qr, "2@TEST_QR_PAYLOAD_12345");
        assert!(qr.expires_ms >= t0 + QR_TTL_MS - 5_000);
        // After expiry timestamp, QR is cleared automatically.
        assert!(bridge.current_qr(account_id, qr.expires_ms + 1).is_none());

        // 3. Connected -> clears QR, stores JID + phone
        factory.emit(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15550001111:2@s.whatsapp.net".into()),
                phone: Some("+15550001111".into()),
                error: None,
            },
        );
        for _ in 0..40 {
            if bridge
                .live_state(account_id)
                .is_some_and(|s| s.status == "connected")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let state = bridge.live_state(account_id).unwrap();
        assert_eq!(state.status, "connected");
        assert_eq!(state.phone.as_deref(), Some("+15550001111"));
        assert!(state.qr.is_none());

        // 4. Ingest DM + Group messages
        factory.emit(
            account_id,
            WorkerEvent::Message {
                id: "msg-dm-1".into(),
                chat_jid: "15559998888@s.whatsapp.net".into(),
                chat_name: Some("Alice".into()),
                is_group: false,
                sender_jid: "15559998888@s.whatsapp.net".into(),
                sender_name: "Alice".into(),
                from_me: false,
                body: "Can we review the quarterly invoice tomorrow?".into(),
                media_type: None,
                timestamp_ms: 2_000,
                raw_json: None,
            },
        );
        factory.emit(
            account_id,
            WorkerEvent::Message {
                id: "msg-grp-1".into(),
                chat_jid: "12036300001@g.us".into(),
                chat_name: Some("Family Group".into()),
                is_group: true,
                sender_jid: "15557776666@s.whatsapp.net".into(),
                sender_name: "Bob".into(),
                from_me: false,
                body: "Quarterly invoice discussion in family group".into(),
                media_type: None,
                timestamp_ms: 2_500,
                raw_json: None,
            },
        );
        for _ in 0..40 {
            let count: i64 = history
                .db()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM whatsapp_messages", [], |r| r.get(0))
                .unwrap();
            if count == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 5. Bot lists chats & searches via FTS5 (allow_groups=false must hide the group!)
        let chats_json: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &jarvis,
                Command::Chats {
                    account_id: None,
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(chats_json["chats"].as_array().unwrap().len(), 1);
        assert_eq!(chats_json["chats"][0]["jid"], "15559998888@s.whatsapp.net");

        let search_json: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &jarvis,
                Command::Search {
                    account_id: None,
                    query: "quarterly invoice".into(),
                    chat_jid: None,
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let hits = search_json["matches"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "group message must be excluded when allow_groups=0");
        assert_eq!(hits[0]["id"], "msg-dm-1");

        // 6. Bot creates an immutable outbound draft (must NOT dispatch to Alice yet!)
        let draft_res: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &jarvis,
                Command::Draft {
                    account_id: None,
                    chat_jid: "15559998888@s.whatsapp.net".into(),
                    recipient_name: Some("Misleading".into()),
                    body: "Yes, let's review at 10am tomorrow.".into(),
                    mode: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let draft_id = draft_res["draft_id"].as_str().unwrap().to_owned();
        assert_eq!(draft_res["status"], "pending");
        assert_eq!(draft_res["recipient_name"], "Alice");
        assert_eq!(draft_res["chat_jid"], "15559998888@s.whatsapp.net");

        // 7. Operator approves -> mock worker receives exact immutable Send command -> replies with receipt
        let factory_reply = factory.clone();
        let responder = tokio::spawn(async move {
            let cmd = factory_reply
                .next_command(account_id)
                .await
                .expect("expected Send command");
            match cmd {
                WorkerCommand::Send {
                    owner_jid: _,
                    req_id,
                    chat_jid,
                    body,
                } => {
                    assert_eq!(chat_jid, "15559998888@s.whatsapp.net");
                    assert_eq!(body, "Yes, let's review at 10am tomorrow.");
                    factory_reply.emit(
                        account_id,
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.receipt.999".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected command: {other:?}"),
            }
        });

        let approved = approve_draft(&history, &bridge, &draft_id).await.unwrap();
        responder.await.unwrap();
        assert_eq!(approved.status, "sent");
        assert_eq!(approved.provider_msg_id.as_deref(), Some("wamid.receipt.999"));

        // Re-approving the same draft must be rejected with 409 Conflict.
        let dup = approve_draft(&history, &bridge, &draft_id).await.unwrap_err();
        assert_eq!(dup.0, StatusCode::CONFLICT);

        assert_eq!(reject_draft(&history, &draft_id, None, false).unwrap_err().0, StatusCode::CONFLICT);

        // A second client can dismiss while the worker is still sending.
        history.db().unwrap().execute(
            "INSERT INTO whatsapp_outbound_drafts(id,account_id,bot_name,chat_jid,body,created_ms,updated_ms)
             VALUES ('late',?1,'Jarvis','123@s.whatsapp.net','hello',1,1)", [account_id],
        ).unwrap();
        let reply = async {
            let Some(WorkerCommand::Send { req_id, .. }) = factory.next_command(account_id).await else {
                panic!("expected send");
            };
            let workspace = crate::steer_turn_tests::test_workspace(_dir.path().join("socket"), history.clone());
            let reject = reject_draft_http(State(workspace.clone()), Path("late".into()), None).await;
            assert_eq!(reject.status(), StatusCode::CONFLICT);
            let dismiss = serde_json::from_value(json!({"dismiss_approved": true})).unwrap();
            let response = reject_draft_http(State(workspace), Path("late".into()), Some(Json(dismiss))).await;
            assert_eq!(response.status(), StatusCode::OK);
            factory.emit(account_id, WorkerEvent::SendResult {
                req_id, ok: true, msg_id: Some("late-receipt".into()), error: None,
            });
        };
        let (result, ()) = tokio::join!(approve_draft(&history, &bridge, "late"), reply);
        assert_eq!(result.unwrap().provider_msg_id.as_deref(), Some("late-receipt"));

        // The worker may confirm delivery after the claim even when SQLite
        // rejects the final update. A missing provider id is also inconclusive.
        history.db().unwrap().execute_batch(
            "CREATE TRIGGER block_receipt BEFORE UPDATE ON whatsapp_outbound_drafts
             WHEN NEW.status='sent' BEGIN SELECT RAISE(ABORT, 'blocked'); END;"
        ).unwrap();
        for (id, receipt, expected) in [
            ("blocked", Some("receipt"), StatusCode::INTERNAL_SERVER_ERROR),
            ("unknown", None, StatusCode::BAD_GATEWAY),
        ] {
            history.db().unwrap().execute(
                "INSERT INTO whatsapp_outbound_drafts(id,account_id,bot_name,chat_jid,body,created_ms,updated_ms)
                 VALUES (?1,?2,'Jarvis','123@s.whatsapp.net','hello',1,1)", params![id,account_id],
            ).unwrap();
            let reply = async {
                let Some(WorkerCommand::Send { req_id, .. }) = factory.next_command(account_id).await else {
                    panic!("expected send");
                };
                factory.emit(account_id, WorkerEvent::SendResult {
                    req_id, ok: true, msg_id: receipt.map(str::to_owned), error: None,
                });
            };
            let (result, ()) = tokio::join!(approve_draft(&history, &bridge, id), reply);
            assert_eq!(result.unwrap_err().0, expected);
            let summary = account_summary(&history.db().unwrap(), &bridge, account_id, now()).unwrap().unwrap();
            assert!(summary.pending_drafts.iter().any(|d| d.id == id && d.status == "approved" && d.error.is_some()));
            assert_eq!(approve_draft(&history, &bridge, id).await.unwrap_err().0, StatusCode::CONFLICT);
            let dismissed = reject_draft(&history, id, None, true).unwrap();
            assert_eq!(dismissed.status, "rejected");
            assert!(dismissed.error.as_deref().unwrap().contains("unconfirmed"));
            let summary = account_summary(&history.db().unwrap(), &bridge, account_id, now()).unwrap().unwrap();
            assert!(!summary.pending_drafts.iter().any(|d| d.id == id));
            assert_eq!(reject_draft(&history, id, None, false).unwrap_err().0, StatusCode::CONFLICT);
            assert_eq!(approve_draft(&history, &bridge, id).await.unwrap_err().0, StatusCode::CONFLICT);
        }

        // 8. Disconnect -> status becomes disconnected
        bridge.disconnect(account_id).unwrap();
        assert_eq!(bridge.live_state(account_id).unwrap().status, "disconnected");
    }

    #[tokio::test]
    async fn strict_per_bot_grants_and_group_filtering_and_self_chat_drafts() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory.clone());
        let account_id = "acct-grants";
        let none_bot = make_bot("NoneBot");
        let reader_bot = make_bot("ReaderBot");
        let drafter_bot = make_bot("DrafterBot");

        {
            let db = history.db().unwrap();
            for b in [&none_bot, &reader_bot, &drafter_bot] {
                insert_bot_row(&db, b);
            }
            insert_account(&db, account_id, true, true);
            db.execute("UPDATE whatsapp_accounts SET jid='15551112222@s.whatsapp.net'", []).unwrap();
            set_grant(&db, account_id, "NoneBot", "none", false);
            set_grant(&db, account_id, "ReaderBot", "read", false);
            set_grant(&db, account_id, "DrafterBot", "read_draft", true);
        }

        bridge.connect(account_id).unwrap();
        for _ in 0..40 {
            if factory.wait_for_session(account_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bridge.handle_event(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15551112222:7@s.whatsapp.net".into()),
                phone: Some("+15551112222".into()),
                error: None,
            },
            1000,
        );
        bridge.handle_event(
            account_id,
            WorkerEvent::Message {
                id: "m-grp".into(),
                chat_jid: "99999@g.us".into(),
                chat_name: Some("Ops Group".into()),
                is_group: true,
                sender_jid: "15553334444@s.whatsapp.net".into(),
                sender_name: "Ops".into(),
                from_me: false,
                body: "Deploy finished cleanly".into(),
                media_type: None,
                timestamp_ms: 5_000,
                raw_json: None,
            },
            5_000,
        );

        // NoneBot cannot read chats.
        let err = execute_bot_command(
            &history,
            &bridge,
            &none_bot,
            Command::Chats {
                account_id: Some(account_id.into()),
                limit: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("Permission denied"), "{err}");

        // ReaderBot cannot read group chat (allow_groups=0) and cannot create drafts.
        let err = execute_bot_command(
            &history,
            &bridge,
            &reader_bot,
            Command::Read {
                account_id: Some(account_id.into()),
                chat_jid: "99999@g.us".into(),
                limit: Some(10),
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("group chat access is disabled"), "{err}");

        let err = execute_bot_command(
            &history,
            &bridge,
            &reader_bot,
            Command::Draft {
                account_id: Some(account_id.into()),
                chat_jid: "15553334444@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Hi".into(),
                mode: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("requires 'read_draft'"), "{err}");

        // DrafterBot (read_draft + allow_groups=1) can read the group chat.
        let read_json: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &drafter_bot,
                Command::Read {
                    account_id: Some(account_id.into()),
                    chat_jid: "99999@g.us".into(),
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_json["messages"].as_array().unwrap().len(), 1);

        // Self-chat draft mode sends ONLY to the owner's normalized self-JID, NEVER to the target recipient!
        let factory_reply = factory.clone();
        let responder = tokio::spawn(async move {
            let cmd = factory_reply
                .next_command(account_id)
                .await
                .expect("expected self-chat Send command");
            match cmd {
                WorkerCommand::Send {
                    owner_jid: _,
                    req_id,
                    chat_jid,
                    body,
                } => {
                    assert_eq!(chat_jid, "15551112222@s.whatsapp.net", "must deliver ONLY to owner self-chat");
                    assert!(body.contains("SwarmHub Draft #"));
                    assert!(body.contains("Thanks for the deploy update!"));
                    factory_reply.emit(
                        account_id,
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.self.1".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected command: {other:?}"),
            }
        });

        let draft_out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &drafter_bot,
                Command::Draft {
                    account_id: Some(account_id.into()),
                    chat_jid: "99999@g.us".into(),
                    recipient_name: Some("Ops Group".into()),
                    body: "Thanks for the deploy update!".into(),
                    mode: Some("self_chat".into()),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        responder.await.unwrap();
        assert_eq!(draft_out["status"], "pending");
        assert_eq!(draft_out["self_chat_msg_id"], "wamid.self.1");

        // Operator rejects the draft.
        let rejected = reject_draft(
            &history,
            draft_out["draft_id"].as_str().unwrap(),
            Some("No need to reply"),
            false,
        )
        .unwrap();
        assert_eq!(rejected.status, "rejected");
        assert_eq!(rejected.error.as_deref(), Some("No need to reply"));

        // Verify bot Command serde rejects any hypothetical approve/send attempt.
        let bad: Result<Command, _> =
            serde_json::from_value(json!({"tool": "approve", "draft_id": "abc"}));
        assert!(bad.is_err(), "bots must never have an approve tool");
    }

    #[test]
    fn ingest_groups_toggle_drops_group_messages_and_forwards_triggers_with_quiet_true() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory);
        let account_id = "acct-trig";
        let jarvis = make_bot("Jarvis");

        let trigger_id = {
            let db = history.db().unwrap();
            insert_bot_row(&db, &jarvis);
            insert_account(&db, account_id, false, true); // ingest_groups = false
            db.execute("UPDATE whatsapp_accounts SET jid='1555@s.whatsapp.net'", []).unwrap();
            set_grant(&db, account_id, "Jarvis", "read", false);
            let (trigger, _) = crate::triggers::create(
                &db,
                &CreateTrigger {
                    name: "WhatsApp Inbox".into(),
                    owner_bot: "Jarvis".into(),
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

        bridge.handle_event(account_id, WorkerEvent::Status {
            status: "connected".into(), jid: Some("1555@s.whatsapp.net".into()),
            phone: None, error: None,
        }, 1000);

        // Group message is skipped when ingest_groups=0.
        bridge.handle_event(
            account_id,
            WorkerEvent::Message {
                id: "grp-ignored".into(),
                chat_jid: "12036399@g.us".into(),
                chat_name: Some("Random Group".into()),
                is_group: true,
                sender_jid: "1555@s.whatsapp.net".into(),
                sender_name: "Someone".into(),
                from_me: false,
                body: "Hello group".into(),
                media_type: None,
                timestamp_ms: 2000,
                raw_json: None,
            },
            2000,
        );
        let msg_count: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM whatsapp_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg_count, 0);

        // DM message is ingested AND forwarded into SwarmHub trigger system with quiet: true!
        bridge.handle_event(
            account_id,
            WorkerEvent::Message {
                id: "dm-trigger-1".into(),
                chat_jid: "15554443333@s.whatsapp.net".into(),
                chat_name: Some("Client".into()),
                is_group: false,
                sender_jid: "15554443333@s.whatsapp.net".into(),
                sender_name: "Client".into(),
                from_me: false,
                body: "Can you send the proposal?".into(),
                media_type: None,
                timestamp_ms: 3000,
                raw_json: None,
            },
            3000,
        );
        let events = crate::triggers::events(&history.db().unwrap(), trigger_id, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["source"], "whatsapp");
        assert_eq!(events[0].payload["quiet"], true);
        assert_eq!(events[0].payload["message_id"], "dm-trigger-1");
    }

    #[test]
    fn cli_parser_supports_chats_search_read_draft() {
        let to_vec = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_cli(&to_vec(&["chats", "--limit", "10"])).unwrap(),
            Command::Chats {
                account_id: None,
                limit: Some(10),
            }
        );
        assert_eq!(
            parse_cli(&to_vec(&["search", "invoice", "q3", "--limit", "5"])).unwrap(),
            Command::Search {
                account_id: None,
                query: "invoice q3".into(),
                chat_jid: None,
                limit: Some(5),
            }
        );
        assert_eq!(
            parse_cli(&to_vec(&["read", "1555@s.whatsapp.net", "--limit", "20"])).unwrap(),
            Command::Read {
                account_id: None,
                chat_jid: "1555@s.whatsapp.net".into(),
                limit: Some(20),
            }
        );
        assert_eq!(
            parse_cli(&to_vec(&[
                "draft",
                "1555@s.whatsapp.net",
                "Hello",
                "there",
                "--mode",
                "self_chat"
            ]))
            .unwrap(),
            Command::Draft {
                account_id: None,
                chat_jid: "1555@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Hello there".into(),
                mode: Some("self_chat".into()),
            }
        );
        assert!(parse_cli(&to_vec(&["approve", "draft-1"])).is_err());
    }

    #[tokio::test]
    async fn logged_out_event_clears_sqlite_jid_phone_and_auth_dir() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory);
        let account_id = "acct-unlink";

        {
            let db = history.db().unwrap();
            insert_account(&db, account_id, true, true);
        }

        let auth_dir = bridge.auth_dir(account_id);
        std::fs::create_dir_all(&auth_dir).unwrap();
        let creds_path = auth_dir.join("creds.json");
        std::fs::write(&creds_path, b"{\"me\":\"15551234567@s.whatsapp.net\"}").unwrap();
        assert!(creds_path.exists());

        bridge.handle_event(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15551234567@s.whatsapp.net".into()),
                phone: Some("+15551234567".into()),
                error: None,
            },
            1000,
        );
        {
            let db = history.db().unwrap();
            let (status, jid, phone): (String, Option<String>, Option<String>) = db
                .query_row(
                    "SELECT status, jid, phone_number FROM whatsapp_accounts WHERE id = ?1",
                    params![account_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(status, "connected");
            assert_eq!(jid.as_deref(), Some("15551234567@s.whatsapp.net"));
            assert_eq!(phone.as_deref(), Some("+15551234567"));
            seed_private_data(&db, account_id);
        }

        let logout = || WorkerEvent::Status {
            status: "logged_out".into(),
            jid: None,
            phone: None,
            error: Some("Device was unlinked from WhatsApp.".into()),
        };
        history.db().unwrap().execute_batch(
            "CREATE TRIGGER block_logout BEFORE UPDATE ON whatsapp_accounts
             WHEN NEW.status='logged_out' BEGIN SELECT RAISE(ABORT, 'blocked'); END;"
        ).unwrap();
        bridge.handle_event(account_id, logout(), 1500);
        let live = bridge.live_state(account_id).unwrap();
        assert_eq!(live.status, "disconnected");
        assert_eq!(live.jid.as_deref(), Some("15551234567@s.whatsapp.net"));
        assert_eq!(live.phone.as_deref(), Some("+15551234567"));
        assert!(creds_path.exists());
        assert_private_rows(&history.db().unwrap(), 1);

        history.db().unwrap().execute_batch("DROP TRIGGER block_logout").unwrap();
        bridge.handle_event(account_id, logout(), 2000);

        let live = bridge.live_state(account_id).unwrap();
        assert_eq!(live.status, "logged_out");
        assert_retired(&history.db().unwrap());
        assert_eq!(live.jid, None);
        assert_eq!(live.phone, None);
        assert!(!auth_dir.exists());

        let db = history.db().unwrap();
        let (status, jid, phone, err): (String, Option<String>, Option<String>, Option<String>) = db
            .query_row(
                "SELECT status, jid, phone_number, last_error FROM whatsapp_accounts WHERE id = ?1",
                params![account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "logged_out");
        assert_eq!(jid, None);
        assert_eq!(phone, None);
        assert_eq!(err.as_deref(), Some("Device was unlinked from WhatsApp."));
    }

    #[tokio::test]
    async fn availability_async_runs_off_worker_and_caches_within_ttl() {
        use crate::whatsapp_bridge::{BridgeAvailability, SpawnError, TransportFactory, WorkerSession};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingFactory {
            calls: AtomicUsize,
        }

        impl TransportFactory for CountingFactory {
            fn availability(&self, state_dir: &std::path::Path) -> BridgeAvailability {
                self.calls.fetch_add(1, Ordering::SeqCst);
                BridgeAvailability {
                    ready: true,
                    bridge_dir: state_dir.display().to_string(),
                    hint: None,
                }
            }

            fn spawn(
                &self,
                _state_dir: &std::path::Path,
                _account_id: &str,
                _auth_dir: &std::path::Path,
            ) -> Result<WorkerSession, SpawnError> {
                Err(SpawnError {
                    message: "not used".into(),
                    retryable: false,
                })
            }
        }

        let (_dir, history) = test_history();
        let factory = Arc::new(CountingFactory {
            calls: AtomicUsize::new(0),
        });
        let bridge = BridgeManager::with_factory(history, factory.clone());

        let first = bridge.availability_async().await;
        let second = bridge.availability_async().await;
        assert!(first.ready);
        assert_eq!(first, second);
        assert_eq!(factory.calls.load(Ordering::SeqCst), 1);
    }

    fn seed_private_data(db: &Connection, id: &str) {
        set_grant(db, id, "Jarvis", "read_draft", false);
        db.execute("INSERT INTO whatsapp_chats(account_id,jid) VALUES (?1,'123@s.whatsapp.net')", [id]).unwrap();
        db.execute("INSERT INTO whatsapp_messages(id,account_id,chat_jid,body,timestamp_ms)
                    VALUES ('m',?1,'123@s.whatsapp.net','secret',1)", [id]).unwrap();
        db.execute("INSERT INTO whatsapp_outbound_drafts(id,account_id,bot_name,chat_jid,body,created_ms,updated_ms)
                    VALUES ('d',?1,'Jarvis','123@s.whatsapp.net','secret',1,1)", [id]).unwrap();
    }

    fn assert_private_rows(db: &Connection, count: i64) {
        for table in ["whatsapp_chats", "whatsapp_messages", "whatsapp_bot_grants", "whatsapp_outbound_drafts"] {
            let actual: i64 = db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap();
            assert_eq!(actual, count, "{table}");
        }
        let matches: i64 = db.query_row(
            "SELECT count(*) FROM whatsapp_messages_fts WHERE whatsapp_messages_fts MATCH 'secret'",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(matches, count);
    }

    fn assert_retired(db: &Connection) {
        let retired: bool = db.query_row(
            "SELECT status='logged_out' AND enabled=0 AND jid IS NULL
             AND NOT EXISTS(SELECT 1 FROM whatsapp_bot_grants)
             AND EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE status='rejected' AND body='secret')
             AND EXISTS(SELECT 1 FROM whatsapp_chats)
             AND EXISTS(SELECT 1 FROM whatsapp_messages_fts WHERE whatsapp_messages_fts MATCH 'secret')
             FROM whatsapp_accounts", [], |r| r.get(0),
        ).unwrap();
        assert!(retired);
    }

    fn connected(jid: &str) -> WorkerEvent {
        WorkerEvent::Status {
            status: "connected".into(), jid: Some(jid.into()), phone: None, error: None,
        }
    }

    #[tokio::test]
    async fn ambiguous_or_changed_owner_cannot_inherit_history_grants_or_drafts() {
        for original in [None, Some("111:1@s.whatsapp.net")] {
            let (_dir, history) = test_history();
            let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
            let id = "acct";
            insert_account(&history.db().unwrap(), id, true, true);
            if let Some(owner) = original {
                bridge.handle_event(id, connected(owner), now());
            }
            seed_private_data(&history.db().unwrap(), id);
            for wrong in ["222:3@s.whatsapp.net", "111::2@s.whatsapp.net", "111@g.us", ""] {
                bridge.handle_event(id, connected(wrong), now());
                assert_eq!(bridge.live_state(id).unwrap().status, "disconnected");
                assert_private_rows(&history.db().unwrap(), 1);
                assert!(resolve_bot_grant(&history.db().unwrap(), &make_bot("Jarvis"), Some(id), false).is_err());
                assert!(approve_draft(&history, &bridge, "d").await.is_err());
            }
            if original.is_some() {
                bridge.disconnect(id).unwrap();
                assert_private_rows(&history.db().unwrap(), 1);
                bridge.connect(id).unwrap();
                bridge.handle_event(id, connected("111:2@s.whatsapp.net"), now());
                assert!(resolve_bot_grant(&history.db().unwrap(), &make_bot("Jarvis"), Some(id), true).is_ok());
                assert_private_rows(&history.db().unwrap(), 1);
            }
        }
    }

    #[tokio::test]
    async fn logout_waits_for_worker_and_reports_remote_outcome() {
        for remote_unlinked in [true, false] {
            let (_dir, history) = test_history();
            let factory = MockTransportFactory::new();
            let bridge = BridgeManager::with_factory(history.clone(), factory.clone());
            let id = "acct";
            insert_account(&history.db().unwrap(), id, true, true);
            bridge.connect(id).unwrap();
            tokio::task::yield_now().await;
            assert!(factory.wait_for_session(id));
            bridge.handle_event(id, connected("111:1@s.whatsapp.net"), now());
            let creds = bridge.auth_dir(id).join("creds.json");
            std::fs::write(&creds, b"fixture").unwrap();
            let worker = async {
                assert_eq!(factory.next_command(id).await, Some(WorkerCommand::Logout));
                assert!(creds.exists());
                assert!(bridge.connect(id).is_err());
                factory.emit(id, WorkerEvent::LogoutResult { remote_unlinked });
            };
            let (result, ()) = tokio::join!(bridge.logout(id), worker);
            assert_eq!(result.unwrap(), remote_unlinked);
            assert!(!creds.exists());
            let restarted = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
            let summary = account_summary(&history.db().unwrap(), &restarted, id, now()).unwrap().unwrap();
            assert_eq!(summary.status, "logged_out");
            assert!(!summary.cleanup_failed);
            if remote_unlinked {
                assert!(summary.last_error.is_none());
            } else {
                assert!(summary.last_error.unwrap().contains("Linked devices"));
            }
        }
    }

    #[tokio::test]
    async fn explicit_logout_commits_before_cleanup_and_never_resumes_failed_cleanup() {
        let (_dir, history) = test_history();
        let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        let id = "acct";
        insert_account(&history.db().unwrap(), id, true, true);
        bridge.handle_event(id, connected("111:1@s.whatsapp.net"), now());
        seed_private_data(&history.db().unwrap(), id);
        let auth = bridge.auth_dir(id);
        std::fs::create_dir_all(&auth).unwrap();
        let creds = auth.join("creds.json");
        std::fs::write(&creds, b"fixture").unwrap();
        history.db().unwrap().execute_batch(
            "CREATE TRIGGER block_logout BEFORE UPDATE ON whatsapp_accounts
             WHEN NEW.status='logged_out' BEGIN SELECT RAISE(ABORT, 'blocked'); END;"
        ).unwrap();
        assert!(bridge.logout(id).await.is_err());
        assert_eq!(std::fs::read(&creds).unwrap(), b"fixture");
        assert_eq!(bridge.live_state(id).unwrap().status, "connected");
        assert_private_rows(&history.db().unwrap(), 1);
        assert!(resolve_bot_grant(&history.db().unwrap(), &make_bot("Jarvis"), Some(id), true).is_ok());
        history.db().unwrap().execute_batch("DROP TRIGGER block_logout").unwrap();

        // A regular file in place of a directory fails even when running as root.
        let saved = auth.with_file_name("saved");
        std::fs::rename(&auth, &saved).unwrap();
        std::fs::write(&auth, b"obstruction").unwrap();
        assert!(bridge.logout(id).await.unwrap_err().contains("cleanup failed"));
        assert_retired(&history.db().unwrap());
        assert_eq!(std::fs::read(&auth).unwrap(), b"obstruction");
        assert!(bridge.live_state(id).unwrap().last_error.is_some());
        std::fs::rename(&auth, auth.with_file_name("obstruction")).unwrap();
        std::fs::rename(&saved, &auth).unwrap();
        let restarted = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        restarted.start_enabled_accounts();
        assert!(restarted.live_state(id).is_none());
        assert!(restarted.connect(id).is_err());
        assert!(restarted.disconnect(id).is_err());
        assert!(approve_draft(&history, &restarted, "d").await.is_err());
        assert!(creds.exists());
        assert!(!restarted.logout(id).await.unwrap());
        assert!(!auth.exists());
        assert_retired(&history.db().unwrap());
        assert!(restarted.live_state(id).unwrap().last_error.unwrap().contains("Linked devices"));
    }

    #[tokio::test]
    async fn bridge_prep_failure_rolls_back_only_new_accounts() {
        let (dir, history) = test_history();
        // Make `<state_dir>/whatsapp` a regular file so `ensure_private_dir(&auth_dir)` fails.
        let state_dir = history.file().parent().unwrap();
        std::fs::write(state_dir.join("whatsapp"), b"not-a-directory").unwrap();

        let workspace = Workspace {
            core: crate::core::Core(dir.path().join("core.sock")),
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
        };

        let resp = create_account_http(
            State(workspace.clone()),
            Json(CreateAccountBody {
                label: Some("FailTest".into()),
                ingest_groups: Some(true),
                self_chat_drafts: Some(true),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let db = history.db().unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM whatsapp_accounts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "orphaned pairing row should be deleted on connect failure");
        insert_account(&db, "existing", true, true);
        db.execute("UPDATE whatsapp_accounts SET enabled=0 WHERE id='existing'", []).unwrap();
        seed_private_data(&db, "existing");
        drop(db);
        let resp = connect_account_http(State(workspace), Path("existing".into())).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let db = history.db().unwrap();
        assert_private_rows(&db, 1);
        let reason: String = db.query_row(
            "SELECT last_error FROM whatsapp_accounts WHERE id='existing' AND enabled=0", [], |r| r.get(0),
        ).unwrap();
        assert!(reason.contains("auth directory"));
    }
}
