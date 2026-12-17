//! Native Gmail integration: management API, Gmail REST client, MIME/plain-text extraction,
//! fast OTP `wait_code`, strict per-bot grants, MCP tools, CLI subcommand, and approved email send.

use crate::{
    ApiError, Workspace, bots,
    core::Failure,
    gmail_oauth::{self, OAuthEndpoints},
    helpers::{Action, cli as road},
    history::{History, StoreError, now},
    outbound::{self, Payload, gmail as outbound_gmail},
    vault::Vault,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    response::IntoResponse,
    routing::{delete, get, post, put},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const GMAIL_API_BASE: &str = "https://gmail.googleapis.com";
const DEFAULT_SEARCH_LIMIT: usize = 10;
const MAX_SEARCH_LIMIT: usize = 25;
const MAX_BODY_BYTES: usize = 16 * 1024;
const MAX_THREAD_MESSAGES: usize = 25;
const DEFAULT_WAIT_SINCE_SECS: u64 = 180;
const MAX_WAIT_SINCE_SECS: u64 = 3600;
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 30;
const MAX_WAIT_TIMEOUT_SECS: u64 = 90;
const DEFAULT_WAIT_POLL_SECS: u64 = 3;
const MAX_WAIT_POLL_SECS: u64 = 15;
const MAX_REGEX_STEPS: usize = 50_000;

pub(crate) const CLI_USAGE: &str = "Gmail (accounts granted to your bot in Settings → Integrations):
  swarmhub-herdr gmail search QUERY [--account ACCOUNT] [--limit N]
  swarmhub-herdr gmail read MESSAGE_ID [--account ACCOUNT]
  swarmhub-herdr gmail thread THREAD_ID [--account ACCOUNT]
  swarmhub-herdr gmail wait-code [--from SENDER] [--account ACCOUNT] [--since SECS] [--match REGEX] [--timeout SECS] [--poll SECS]";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "op", rename_all = "snake_case")]
pub(crate) enum Ask {
    Search {
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    Read {
        message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    Thread {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    WaitCode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_secs: Option<u64>,
        #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
        pattern: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        poll_secs: Option<u64>,
    },
}

#[derive(Clone, Debug)]
struct AccountRecord {
    id: String,
    email: String,
    label: String,
    scopes: String,
    enabled: bool,
    vault_token_key: String,
    last_history_id: Option<String>,
    last_sync_ms: Option<i64>,
    last_error: Option<String>,
    created_ms: i64,
    updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct BotGrantView {
    pub bot_name: String,
    pub access: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AccountView {
    pub id: String,
    pub email: String,
    pub label: String,
    pub scopes: String,
    pub can_send: bool,
    pub enabled: bool,
    pub last_history_id: Option<String>,
    pub last_sync_ms: Option<i64>,
    pub last_error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub grants: Vec<BotGrantView>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MessageSummary {
    pub id: String,
    pub thread_id: String,
    pub from: String,
    pub to: String,
    pub subject: String,
    pub date: String,
    pub snippet: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AttachmentMeta {
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MessageDetail {
    pub id: String,
    pub thread_id: String,
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cc: String,
    pub subject: String,
    pub date: String,
    pub snippet: String,
    pub body: String,
    pub body_truncated: bool,
    pub attachments: Vec<AttachmentMeta>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ThreadDetail {
    pub thread_id: String,
    pub account: String,
    pub messages: Vec<MessageDetail>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WaitCodeResult {
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct GmailProfile {
    #[serde(rename = "emailAddress")]
    pub email_address: String,
    #[serde(rename = "messagesTotal", default)]
    pub messages_total: Option<u64>,
    #[serde(rename = "threadsTotal", default)]
    pub threads_total: Option<u64>,
    #[serde(rename = "historyId", default)]
    pub history_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct GmailApi {
    pub api_base: String,
    pub oauth: OAuthEndpoints,
}

impl Default for GmailApi {
    fn default() -> Self {
        Self {
            api_base: GMAIL_API_BASE.to_owned(),
            oauth: OAuthEndpoints::default(),
        }
    }
}

fn valid_gmail_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_access(access: &str) -> bool {
    matches!(access, "none" | "read" | "read_draft")
}

fn valid_bot_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && !trimmed.chars().any(crate::email_drafts::control)
}

fn read_account_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AccountRecord> {
    Ok(AccountRecord {
        id: row.get(0)?,
        email: row.get(1)?,
        label: row.get(2)?,
        scopes: row.get(3)?,
        enabled: row.get::<_, i64>(4)? != 0,
        vault_token_key: row.get(5)?,
        last_history_id: row.get(6)?,
        last_sync_ms: row.get(7)?,
        last_error: row.get(8)?,
        created_ms: row.get(9)?,
        updated_ms: row.get(10)?,
    })
}

fn account_by_id(db: &Connection, id: &str) -> Result<Option<AccountRecord>, ApiError> {
    if !valid_gmail_id(id) {
        return Ok(None);
    }
    db.query_row(
        "SELECT id, email, label, scopes, enabled, vault_token_key, last_history_id, last_sync_ms, last_error, created_ms, updated_ms
         FROM gmail_accounts WHERE id = ?1",
        [id],
        read_account_row,
    )
    .optional()
    .map_err(|e| StoreError::from(e).into())
}

fn account_grants(db: &Connection, account_id: &str) -> Result<Vec<BotGrantView>, ApiError> {
    let mut stmt = db
        .prepare(
            "SELECT bot_name, access FROM gmail_bot_grants
             WHERE account_id = ?1
             ORDER BY bot_name COLLATE NOCASE",
        )
        .map_err(StoreError::from)?;
    let rows = stmt
        .query_map([account_id], |row| {
            Ok(BotGrantView {
                bot_name: row.get(0)?,
                access: row.get(1)?,
            })
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(StoreError::from)?;
    Ok(rows)
}

fn to_account_view(db: &Connection, rec: AccountRecord) -> Result<AccountView, ApiError> {
    let grants = account_grants(db, &rec.id)?;
    let can_send = gmail_oauth::scopes_allow_send(&rec.scopes);
    Ok(AccountView {
        id: rec.id,
        email: rec.email,
        label: rec.label,
        scopes: rec.scopes,
        can_send,
        enabled: rec.enabled,
        last_history_id: rec.last_history_id,
        last_sync_ms: rec.last_sync_ms,
        last_error: rec.last_error,
        created_ms: rec.created_ms,
        updated_ms: rec.updated_ms,
        grants,
    })
}

fn list_account_views(db: &Connection) -> Result<Vec<AccountView>, ApiError> {
    let mut stmt = db
        .prepare(
            "SELECT id, email, label, scopes, enabled, vault_token_key, last_history_id, last_sync_ms, last_error, created_ms, updated_ms
             FROM gmail_accounts
             ORDER BY created_ms ASC, email COLLATE NOCASE",
        )
        .map_err(StoreError::from)?;
    let records = stmt
        .query_map([], read_account_row)
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(StoreError::from)?;
    let mut out = Vec::with_capacity(records.len());
    for rec in records {
        out.push(to_account_view(db, rec)?);
    }
    Ok(out)
}

fn resolve_granted_account(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
    requested: Option<&str>,
) -> Result<AccountRecord, String> {
    let mut stmt = db
        .prepare(
            "SELECT a.id, a.email, a.label, a.scopes, a.enabled, a.vault_token_key,
                    a.last_history_id, a.last_sync_ms, a.last_error, a.created_ms, a.updated_ms
             FROM gmail_accounts a
             JOIN gmail_bot_grants g ON g.account_id = a.id
             WHERE a.enabled = 1
               AND g.access IN ('read', 'read_draft')
               AND (lower(g.bot_name) = lower(?1) OR (?2 IS NOT NULL AND lower(g.bot_name) = lower(?2)))
             ORDER BY a.created_ms ASC, a.email COLLATE NOCASE",
        )
        .map_err(|_| "Could not check Gmail permissions.".to_owned())?;
    let granted: Vec<AccountRecord> = stmt
        .query_map(params![bot_name, bot_id], read_account_row)
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|_| "Could not check Gmail permissions.".to_owned())?;

    if granted.is_empty() {
        return Err(format!(
            "Gmail access denied for bot `{bot_name}`. Ask the operator to enable a Gmail account and grant access in Settings → Integrations."
        ));
    }

    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(matched) = granted.into_iter().find(|acc| {
            acc.id == req
                || acc.email.eq_ignore_ascii_case(req)
                || (!acc.label.is_empty() && acc.label.eq_ignore_ascii_case(req))
        }) {
            return Ok(matched);
        }
        return Err(format!(
            "Gmail access denied: account `{req}` is not connected, is disabled, or is not granted to `{bot_name}`."
        ));
    }

    if granted.len() == 1 {
        return Ok(granted.into_iter().next().unwrap());
    }

    let names: Vec<String> = granted
        .iter()
        .map(|a| {
            if a.label.is_empty() {
                a.email.clone()
            } else {
                format!("{} ({})", a.email, a.label)
            }
        })
        .collect();
    Err(format!(
        "Multiple Gmail accounts are granted to `{bot_name}`: {}. Specify `account`.",
        names.join(", ")
    ))
}

pub(crate) fn disconnect_account_record(
    history: &History,
    vault: Option<&Vault>,
    id: &str,
) -> Result<bool, ApiError> {
    if !valid_gmail_id(id) {
        return Ok(false);
    }
    let vault_token_key = {
        let mut db = history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let token_key: Option<String> = tx
            .query_row(
                "SELECT vault_token_key FROM gmail_accounts WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        let Some(token_key) = token_key else {
            return Ok(false);
        };
        tx.execute("DELETE FROM gmail_bot_grants WHERE account_id = ?1", [id])
            .map_err(StoreError::from)?;
        tx.execute("DELETE FROM gmail_accounts WHERE id = ?1", [id])
            .map_err(StoreError::from)?;
        tx.commit().map_err(StoreError::from)?;
        token_key
    };
    if let Some(vault) = vault {
        let _ = vault.remove_connector(history, &vault_token_key);
    }
    Ok(true)
}

fn record_account_sync(history: &History, id: &str, history_id: Option<&str>, error: Option<&str>) {
    if let Ok(db) = history.db() {
        let ts = now();
        let _ = db.execute(
            "UPDATE gmail_accounts
             SET last_history_id = COALESCE(?2, last_history_id),
                 last_sync_ms = CASE WHEN ?3 IS NULL THEN ?4 ELSE last_sync_ms END,
                 last_error = ?3,
                 updated_ms = ?4
             WHERE id = ?1",
            params![id, history_id, error, ts],
        );
    }
}

// =============================================================================
// Gmail REST API client
// =============================================================================

#[derive(Deserialize)]
struct ListMessagesResponse {
    #[serde(default)]
    messages: Vec<MessageRef>,
}

#[derive(Deserialize)]
struct MessageRef {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMessage {
    id: String,
    #[serde(default)]
    thread_id: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    payload: Option<RawPart>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawThread {
    id: String,
    #[serde(default)]
    messages: Vec<RawMessage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPart {
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    headers: Vec<RawHeader>,
    #[serde(default)]
    body: Option<RawBody>,
    #[serde(default)]
    parts: Vec<RawPart>,
}

#[derive(Deserialize)]
struct RawHeader {
    name: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBody {
    #[serde(default)]
    attachment_id: Option<String>,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    data: Option<String>,
}

#[derive(Deserialize)]
struct SendApiResponse {
    id: Option<String>,
}

impl GmailApi {
    async fn authed_get(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        url: &str,
    ) -> Result<Vec<u8>, ApiError> {
        let client = gmail_oauth::http_client(self.oauth.https_only)?;
        let mut token =
            gmail_oauth::refresh_access_token(history, vault, &self.oauth, vault_token_key, false)
                .await?;
        for attempt in 0..2 {
            let response = client
                .get(url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|_| ApiError::ConnectedFiles("Could not reach the Gmail API."))?;
            if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                token = gmail_oauth::refresh_access_token(
                    history,
                    vault,
                    &self.oauth,
                    vault_token_key,
                    true,
                )
                .await?;
                continue;
            }
            if response.status() == StatusCode::NOT_FOUND {
                return Err(ApiError::NotFound);
            }
            if !response.status().is_success() {
                return Err(ApiError::ConnectedFiles(
                    "Gmail API returned an error response.",
                ));
            }
            let bytes = response
                .bytes()
                .await
                .map_err(|_| ApiError::ConnectedFiles("Gmail API returned an unreadable body."))?;
            return Ok(bytes.to_vec());
        }
        Err(ApiError::ConnectedFiles(
            "Gmail authorization failed. Reconnect this account.",
        ))
    }

    pub(crate) async fn profile(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        force_refresh: bool,
    ) -> Result<GmailProfile, ApiError> {
        let client = gmail_oauth::http_client(self.oauth.https_only)?;
        let token = gmail_oauth::refresh_access_token(
            history,
            vault,
            &self.oauth,
            vault_token_key,
            force_refresh,
        )
        .await?;
        let url = format!("{}/gmail/v1/users/me/profile", self.api_base);
        let response = client
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|_| ApiError::ConnectedFiles("Could not reach the Gmail API."))?;
        if !response.status().is_success() {
            return Err(ApiError::ConnectedFiles(
                "Gmail profile check failed. Verify token permissions or reconnect Gmail.",
            ));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| ApiError::ConnectedFiles("Gmail profile response was unreadable."))?;
        serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::ConnectedFiles("Gmail profile JSON was invalid."))
    }

    pub(crate) async fn search(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MessageSummary>, ApiError> {
        let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
        let encoded_q = utf8_percent_encode(query.trim(), NON_ALPHANUMERIC).to_string();
        let url = format!(
            "{}/gmail/v1/users/me/messages?maxResults={limit}&q={encoded_q}",
            self.api_base
        );
        let bytes = self.authed_get(history, vault, vault_token_key, &url).await?;
        let list: ListMessagesResponse = serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::ConnectedFiles("Gmail search returned invalid JSON."))?;

        let mut summaries = Vec::with_capacity(list.messages.len());
        for item in list.messages.into_iter().take(limit) {
            if !valid_gmail_id(&item.id) {
                continue;
            }
            let meta_url = format!(
                "{}/gmail/v1/users/me/messages/{}?format=metadata&metadataHeaders=From&metadataHeaders=To&metadataHeaders=Subject&metadataHeaders=Date",
                self.api_base, item.id
            );
            let msg_bytes = match self
                .authed_get(history, vault, vault_token_key, &meta_url)
                .await
            {
                Ok(b) => b,
                Err(ApiError::NotFound) => continue,
                Err(e) => return Err(e),
            };
            let raw: RawMessage = serde_json::from_slice(&msg_bytes)
                .map_err(|_| ApiError::ConnectedFiles("Gmail message metadata was invalid."))?;
            summaries.push(extract_summary(&raw));
        }
        Ok(summaries)
    }

    pub(crate) async fn read_message(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        message_id: &str,
    ) -> Result<MessageDetail, ApiError> {
        if !valid_gmail_id(message_id) {
            return Err(Failure::Input("Invalid Gmail message ID.").into());
        }
        let url = format!(
            "{}/gmail/v1/users/me/messages/{message_id}?format=full",
            self.api_base
        );
        let bytes = self.authed_get(history, vault, vault_token_key, &url).await?;
        let raw: RawMessage = serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::ConnectedFiles("Gmail message response was invalid."))?;
        Ok(extract_detail(&raw))
    }

    pub(crate) async fn read_thread(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        account_email: &str,
        thread_id: &str,
    ) -> Result<ThreadDetail, ApiError> {
        if !valid_gmail_id(thread_id) {
            return Err(Failure::Input("Invalid Gmail thread ID.").into());
        }
        let url = format!(
            "{}/gmail/v1/users/me/threads/{thread_id}?format=full",
            self.api_base
        );
        let bytes = self.authed_get(history, vault, vault_token_key, &url).await?;
        let raw: RawThread = serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::ConnectedFiles("Gmail thread response was invalid."))?;
        let truncated = raw.messages.len() > MAX_THREAD_MESSAGES;
        let messages = raw
            .messages
            .iter()
            .take(MAX_THREAD_MESSAGES)
            .map(extract_detail)
            .collect();
        Ok(ThreadDetail {
            thread_id: raw.id,
            account: account_email.to_owned(),
            messages,
            truncated,
        })
    }

    pub(crate) async fn wait_code(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        account_email: &str,
        from: Option<&str>,
        since_secs: u64,
        pattern: Option<&str>,
        timeout_secs: u64,
        poll_secs: u64,
    ) -> Result<WaitCodeResult, ApiError> {
        let since_secs = since_secs.clamp(10, MAX_WAIT_SINCE_SECS);
        let timeout_secs = timeout_secs.clamp(1, MAX_WAIT_TIMEOUT_SECS);
        let poll_secs = poll_secs.clamp(1, MAX_WAIT_POLL_SECS);
        let compiled = match pattern.map(str::trim).filter(|s| !s.is_empty()) {
            Some(pat) => Some(
                MiniRegex::compile(pat)
                    .map_err(|_| Failure::Input("Invalid regex in `match` parameter."))?,
            ),
            None => None,
        };
        let after_epoch = (now() / 1000).saturating_sub(since_secs as i64);
        let mut query = format!("after:{after_epoch}");
        if let Some(sender) = from.map(str::trim).filter(|s| !s.is_empty()) {
            if sender.len() > 200 || sender.chars().any(crate::email_drafts::control) {
                return Err(Failure::Input("Invalid `from` sender filter.").into());
            }
            query.push_str(" from:");
            query.push_str(sender);
        }

        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let summaries = self.search(history, vault, vault_token_key, &query, 5).await?;
            for summary in summaries {
                let detail = match self
                    .read_message(history, vault, vault_token_key, &summary.id)
                    .await
                {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let haystack = format!("{}\n{}\n{}", detail.subject, detail.snippet, detail.body);
                let found_code = match &compiled {
                    Some(re) => re.extract(&haystack),
                    None => extract_default_otp(&haystack),
                };
                if let Some(code) = found_code {
                    return Ok(WaitCodeResult {
                        found: true,
                        code: Some(code),
                        account: account_email.to_owned(),
                        message_id: Some(detail.id),
                        from: Some(detail.from),
                        subject: Some(detail.subject),
                        date: Some(detail.date),
                        snippet: Some(detail.snippet),
                        error: None,
                    });
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(WaitCodeResult {
                    found: false,
                    code: None,
                    account: account_email.to_owned(),
                    message_id: None,
                    from: None,
                    subject: None,
                    date: None,
                    snippet: None,
                    error: Some(format!(
                        "No matching verification code arrived within {timeout_secs}s."
                    )),
                });
            }
            tokio::time::sleep(remaining.min(Duration::from_secs(poll_secs))).await;
        }
    }

    pub(crate) async fn send_raw(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        message: &outbound_gmail::Message,
    ) -> outbound_gmail::SendReply {
        let Ok(token) =
            gmail_oauth::refresh_access_token(history, vault, &self.oauth, vault_token_key, false)
                .await
        else {
            return outbound_gmail::SendReply::NotSubmitted;
        };
        let Ok(client) = gmail_oauth::http_client(self.oauth.https_only) else {
            return outbound_gmail::SendReply::NotSubmitted;
        };
        let Ok(body) = serde_json::to_vec(message) else {
            return outbound_gmail::SendReply::NotSubmitted;
        };
        let url = format!("{}/gmail/v1/users/me/messages/send", self.api_base);
        let response = match client
            .post(&url)
            .bearer_auth(&token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
        {
            Ok(res) => res,
            Err(err) if err.is_connect() => return outbound_gmail::SendReply::NotSubmitted,
            Err(_) => return outbound_gmail::SendReply::Uncertain,
        };
        let status = response.status().as_u16();
        let Ok(bytes) = response.bytes().await else {
            return outbound_gmail::SendReply::Uncertain;
        };
        let id = serde_json::from_slice::<SendApiResponse>(&bytes)
            .ok()
            .and_then(|parsed| parsed.id);
        outbound_gmail::SendReply::Response { status, id }
    }
}

/// Real Gmail send executor helper for approved `outbound` email drafts.
///
/// Refuses to send unless:
/// 1. The staged draft park has a non-revoked operator approval signature.
/// 2. The sender matches a connected, enabled Gmail account with `send` scope granted.
/// 3. The RFC-2822 base64url message builds cleanly from the `outbound::gmail::Message` contract.
#[allow(dead_code)]
pub(crate) async fn send_approved_email(
    w: &Workspace,
    park_id: &str,
    message_id: &str,
    reserved_ms: i64,
) -> Result<outbound_gmail::SendReply, ApiError> {
    let vault = w.vault.as_ref().ok_or(ApiError::Conflict(
        "SwarmHub Vault must be configured to send Gmail messages.",
    ))?;
    send_approved_email_with_api(
        &w.history,
        vault,
        &GmailApi::default(),
        park_id,
        message_id,
        reserved_ms,
    )
    .await
}

pub(crate) async fn send_approved_email_with_api(
    history: &History,
    vault: &Vault,
    api: &GmailApi,
    park_id: &str,
    message_id: &str,
    reserved_ms: i64,
) -> Result<outbound_gmail::SendReply, ApiError> {
    let (email, account) = {
        let db = history.db()?;
        let version = outbound::for_park(&db, park_id)
            .map_err(|_| ApiError::Conflict("Outbound draft could not be verified."))?
            .ok_or(ApiError::NotFound)?;
        if version.approval.is_none() || version.approval_revoked {
            return Err(ApiError::Conflict(
                "Email draft must be operator-approved before Gmail dispatch.",
            ));
        }
        let Payload::Email(email) = version.payload else {
            return Err(Failure::Input("Outbound draft is not an email payload.").into());
        };
        let account = db
            .query_row(
                "SELECT id, email, label, scopes, enabled, vault_token_key, last_history_id, last_sync_ms, last_error, created_ms, updated_ms
                 FROM gmail_accounts WHERE lower(email) = lower(?1)",
                [&email.sender],
                read_account_row,
            )
            .optional()
            .map_err(StoreError::from)?
            .ok_or(ApiError::Conflict(
                "Sender address is not a connected Gmail account.",
            ))?;
        if !account.enabled {
            return Err(ApiError::Conflict(
                "The connected Gmail account for this sender is disabled.",
            ));
        }
        if !gmail_oauth::scopes_allow_send(&account.scopes) {
            return Err(ApiError::Conflict(
                "This Gmail account is read-only. Reconnect with send scope enabled to dispatch approved drafts.",
            ));
        }
        (email, account)
    };

    let gmail_msg = outbound_gmail::Message::from_snapshot(&email, message_id, reserved_ms)
        .ok_or(Failure::Input("Could not encode approved email to RFC-2822."))?;
    let reply = api
        .send_raw(history, vault, &account.vault_token_key, &gmail_msg)
        .await;
    Ok(reply)
}

// =============================================================================
// MIME / Plain-Text Extraction & Attachment Listing
// =============================================================================

fn header_value(part: Option<&RawPart>, name: &str) -> String {
    let Some(part) = part else {
        return String::new();
    };
    part.headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.trim().to_owned())
        .unwrap_or_default()
}

fn extract_summary(raw: &RawMessage) -> MessageSummary {
    let payload = raw.payload.as_ref();
    MessageSummary {
        id: raw.id.clone(),
        thread_id: raw.thread_id.clone(),
        from: header_value(payload, "From"),
        to: header_value(payload, "To"),
        subject: header_value(payload, "Subject"),
        date: header_value(payload, "Date"),
        snippet: decode_html_entities(&raw.snippet),
    }
}

fn extract_detail(raw: &RawMessage) -> MessageDetail {
    let payload = raw.payload.as_ref();
    let mut plain_parts = Vec::new();
    let mut html_parts = Vec::new();
    let mut attachments = Vec::new();
    if let Some(root) = payload {
        collect_mime_parts(root, &mut plain_parts, &mut html_parts, &mut attachments);
    }

    let raw_text = if !plain_parts.is_empty() {
        plain_parts.join("\n\n")
    } else if !html_parts.is_empty() {
        html_to_plain_text(&html_parts.join("\n"))
    } else {
        decode_html_entities(&raw.snippet)
    };

    let cleaned = strip_quoted_chains(&raw_text);
    let (body, body_truncated) = bound_body(&cleaned, MAX_BODY_BYTES);

    MessageDetail {
        id: raw.id.clone(),
        thread_id: raw.thread_id.clone(),
        from: header_value(payload, "From"),
        to: header_value(payload, "To"),
        cc: header_value(payload, "Cc"),
        subject: header_value(payload, "Subject"),
        date: header_value(payload, "Date"),
        snippet: decode_html_entities(&raw.snippet),
        body,
        body_truncated,
        attachments,
    }
}

fn collect_mime_parts(
    part: &RawPart,
    plain: &mut Vec<String>,
    html: &mut Vec<String>,
    attachments: &mut Vec<AttachmentMeta>,
) {
    let is_attachment = !part.filename.trim().is_empty()
        || part
            .body
            .as_ref()
            .and_then(|b| b.attachment_id.as_deref())
            .is_some();
    if is_attachment {
        let filename = if part.filename.trim().is_empty() {
            "unnamed-attachment".to_owned()
        } else {
            part.filename.trim().to_owned()
        };
        let size = part.body.as_ref().map_or(0, |b| b.size);
        let mime_type = if part.mime_type.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            part.mime_type.clone()
        };
        attachments.push(AttachmentMeta {
            filename,
            mime_type,
            size,
        });
        return;
    }

    let mime = part.mime_type.to_ascii_lowercase();
    if let Some(data) = part.body.as_ref().and_then(|b| b.data.as_deref()) {
        if mime == "text/plain" || (mime.is_empty() && part.parts.is_empty()) {
            if let Some(decoded) = decode_gmail_base64(data) {
                let trimmed = decoded.trim();
                if !trimmed.is_empty() {
                    plain.push(decoded);
                }
            }
        } else if mime == "text/html" {
            if let Some(decoded) = decode_gmail_base64(data) {
                let trimmed = decoded.trim();
                if !trimmed.is_empty() {
                    html.push(decoded);
                }
            }
        }
    }

    for child in &part.parts {
        collect_mime_parts(child, plain, html, attachments);
    }
}

pub(crate) fn decode_gmail_base64(input: &str) -> Option<String> {
    let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if cleaned.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(&cleaned)
        .or_else(|_| URL_SAFE.decode(&cleaned))
        .or_else(|_| STANDARD.decode(&cleaned))
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len().min(MAX_BODY_BYTES * 2));
    let chars: Vec<char> = html.chars().collect();
    let len = chars.len();
    let mut i = 0;
    let mut skip_until: Option<&str> = None;

    while i < len {
        if let Some(end_tag) = skip_until {
            if chars[i] == '<' {
                let rest: String = chars[i..len.min(i + end_tag.len() + 4)]
                    .iter()
                    .collect();
                if rest.to_ascii_lowercase().starts_with(end_tag) {
                    if let Some(close) = chars[i..].iter().position(|&c| c == '>') {
                        i += close + 1;
                        skip_until = None;
                        continue;
                    }
                }
            }
            i += 1;
            continue;
        }

        if chars[i] == '<' {
            if let Some(rel_close) = chars[i..].iter().position(|&c| c == '>') {
                let tag: String = chars[i + 1..i + rel_close].iter().collect();
                let tag_lower = tag.trim().to_ascii_lowercase();
                let tag_name = tag_lower
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .find(|s| !s.is_empty())
                    .unwrap_or("");
                if tag_name == "script" && !tag_lower.starts_with('/') && !tag_lower.ends_with('/') {
                    skip_until = Some("</script");
                } else if tag_name == "style" && !tag_lower.starts_with('/') && !tag_lower.ends_with('/') {
                    skip_until = Some("</style");
                } else if tag_name == "head" && !tag_lower.starts_with('/') && !tag_lower.ends_with('/') {
                    skip_until = Some("</head");
                } else if matches!(
                    tag_name,
                    "br" | "p" | "div" | "tr" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote"
                ) {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                i += rel_close + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }

    decode_html_entities(&out)
}

pub(crate) fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(semi) = rest[..rest.len().min(12)].find(';') {
            let entity = &rest[1..semi];
            let replacement = match entity {
                "amp" => Some("&".to_owned()),
                "lt" => Some("<".to_owned()),
                "gt" => Some(">".to_owned()),
                "quot" => Some("\"".to_owned()),
                "apos" | "#39" => Some("'".to_owned()),
                "nbsp" | "#160" => Some(" ".to_owned()),
                s if s.starts_with("#x") || s.starts_with("#X") => {
                    u32::from_str_radix(&s[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                }
                s if s.starts_with('#') => s[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(rep) = replacement {
                out.push_str(&rep);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn strip_quoted_chains(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let mut kept = Vec::new();
    let lines: Vec<&str> = normalized.lines().collect();
    let mut idx = 0;

    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        let lower = trimmed.to_ascii_lowercase();

        // Standard reply separators that begin quoted history.
        if lower == "-----original message-----"
            || lower.starts_with("---------- forwarded message")
            || lower == "--"
            || (lower.starts_with("on ") && lower.ends_with("wrote:"))
            || (lower.starts_with("on ")
                && idx + 1 < lines.len()
                && lines[idx + 1].trim().to_ascii_lowercase().ends_with("wrote:"))
        {
            break;
        }
        if trimmed.starts_with('>') {
            idx += 1;
            continue;
        }
        kept.push(lines[idx].trim_end());
        idx += 1;
    }

    let collapsed = collapse_blank_lines(&kept.join("\n"));
    if collapsed.is_empty() {
        collapse_blank_lines(&normalized)
    } else {
        collapsed
    }
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = Vec::new();
    let mut blanks = 0usize;
    for line in input.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            blanks += 1;
            if blanks <= 1 && !out.is_empty() {
                out.push("");
            }
        } else {
            blanks = 0;
            out.push(trimmed);
        }
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

fn bound_body(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut clipped = text[..end].trim_end().to_owned();
    clipped.push_str("\n…[truncated]");
    (clipped, true)
}

// =============================================================================
// Bounded Zero-Dependency Regex & OTP Extraction
// =============================================================================

#[derive(Clone, Debug)]
enum RegexNode {
    Seq(Vec<RegexNode>),
    Alt(Vec<RegexNode>),
    Group {
        capture: bool,
        inner: Box<RegexNode>,
    },
    Repeat {
        inner: Box<RegexNode>,
        min: usize,
        max: Option<usize>,
        lazy: bool,
    },
    Atom(RegexAtom),
}

#[derive(Clone, Debug)]
enum RegexAtom {
    Literal(char),
    Dot,
    Digit(bool),
    Word(bool),
    Space(bool),
    Class { negated: bool, items: Vec<ClassItem> },
    Start,
    End,
    WordBoundary,
}

#[derive(Clone, Debug)]
enum ClassItem {
    Single(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Clone, Copy)]
enum RegexCont<'a> {
    Node(&'a RegexNode),
    CloseGroup1 { start: usize },
}

pub(crate) struct MiniRegex {
    root: RegexNode,
    case_insensitive: bool,
}

impl MiniRegex {
    pub(crate) fn compile(pattern: &str) -> Result<Self, &'static str> {
        if pattern.is_empty() || pattern.len() > 256 {
            return Err("Pattern must be 1..=256 bytes.");
        }
        let (case_insensitive, body) = if let Some(rest) = pattern.strip_prefix("(?i)") {
            (true, rest)
        } else {
            (false, pattern)
        };
        let chars: Vec<char> = body.chars().collect();
        let mut pos = 0usize;
        let root = parse_alt(&chars, &mut pos)?;
        if pos != chars.len() {
            return Err("Unexpected trailing characters in regex.");
        }
        Ok(Self {
            root,
            case_insensitive,
        })
    }

    pub(crate) fn extract(&self, haystack: &str) -> Option<String> {
        let chars: Vec<char> = haystack.chars().collect();
        let mut steps = 0usize;
        for start in 0..=chars.len() {
            let mut group1: Option<(usize, usize)> = None;
            if let Some(end) = self.eval(
                &self.root,
                &chars,
                start,
                &mut group1,
                &mut steps,
            ) {
                let (s, e) = group1.unwrap_or((start, end));
                if s <= e && e <= chars.len() {
                    let matched: String = chars[s..e].iter().collect();
                    if !matched.is_empty() {
                        return Some(matched);
                    }
                }
            }
            if steps >= MAX_REGEX_STEPS {
                break;
            }
        }
        None
    }

    fn eval(
        &self,
        node: &RegexNode,
        chars: &[char],
        pos: usize,
        group1: &mut Option<(usize, usize)>,
        steps: &mut usize,
    ) -> Option<usize> {
        self.eval_with_cont(node, &[], chars, pos, group1, steps)
    }

    fn eval_with_cont(
        &self,
        node: &RegexNode,
        cont: &[RegexCont<'_>],
        chars: &[char],
        pos: usize,
        group1: &mut Option<(usize, usize)>,
        steps: &mut usize,
    ) -> Option<usize> {
        *steps += 1;
        if *steps > MAX_REGEX_STEPS {
            return None;
        }
        match node {
            RegexNode::Seq(items) => {
                let mut chain: Vec<RegexCont<'_>> = items.iter().map(RegexCont::Node).collect();
                chain.extend_from_slice(cont);
                self.eval_chain(&chain, chars, pos, group1, steps)
            }
            RegexNode::Alt(branches) => {
                for branch in branches {
                    let saved = *group1;
                    if let Some(end) = self.eval_with_cont(branch, cont, chars, pos, group1, steps)
                    {
                        return Some(end);
                    }
                    *group1 = saved;
                }
                None
            }
            RegexNode::Group { capture, inner } => {
                if !capture {
                    return self.eval_with_cont(inner, cont, chars, pos, group1, steps);
                }
                let mut next_cont = Vec::with_capacity(1 + cont.len());
                next_cont.push(RegexCont::CloseGroup1 { start: pos });
                next_cont.extend_from_slice(cont);
                self.eval_with_cont(inner, &next_cont, chars, pos, group1, steps)
            }
            RegexNode::Repeat {
                inner,
                min,
                max,
                lazy,
            } => self.eval_repeat(inner, *min, *max, *lazy, cont, chars, pos, group1, steps),
            RegexNode::Atom(atom) => {
                let next_pos = self.match_atom(atom, chars, pos)?;
                self.eval_chain(cont, chars, next_pos, group1, steps)
            }
        }
    }

    fn eval_chain(
        &self,
        chain: &[RegexCont<'_>],
        chars: &[char],
        pos: usize,
        group1: &mut Option<(usize, usize)>,
        steps: &mut usize,
    ) -> Option<usize> {
        let Some((first, rest)) = chain.split_first() else {
            return Some(pos);
        };
        match first {
            RegexCont::Node(node) => self.eval_with_cont(node, rest, chars, pos, group1, steps),
            RegexCont::CloseGroup1 { start } => {
                let saved = *group1;
                *group1 = Some((*start, pos));
                if let Some(end) = self.eval_chain(rest, chars, pos, group1, steps) {
                    return Some(end);
                }
                *group1 = saved;
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_repeat(
        &self,
        inner: &RegexNode,
        min: usize,
        max: Option<usize>,
        lazy: bool,
        cont: &[RegexCont<'_>],
        chars: &[char],
        start: usize,
        group1: &mut Option<(usize, usize)>,
        steps: &mut usize,
    ) -> Option<usize> {
        // Gather reachable positions after 0, 1, 2, ... repetitions of `inner`.
        let mut positions = vec![start];
        let limit = max.unwrap_or(chars.len().saturating_sub(start));
        for _ in 0..limit {
            let prev = *positions.last().unwrap();
            let mut g = *group1;
            match self.eval_with_cont(inner, &[], chars, prev, &mut g, steps) {
                Some(next) if next > prev => positions.push(next),
                _ => break,
            }
            if *steps > MAX_REGEX_STEPS {
                break;
            }
        }
        if positions.len() <= min {
            return None;
        }
        if lazy {
            for &p in &positions[min..] {
                let saved = *group1;
                if let Some(end) = self.eval_chain(cont, chars, p, group1, steps) {
                    return Some(end);
                }
                *group1 = saved;
            }
        } else {
            for &p in positions[min..].iter().rev() {
                let saved = *group1;
                if let Some(end) = self.eval_chain(cont, chars, p, group1, steps) {
                    return Some(end);
                }
                *group1 = saved;
            }
        }
        None
    }

    fn match_atom(&self, atom: &RegexAtom, chars: &[char], pos: usize) -> Option<usize> {
        match atom {
            RegexAtom::Start => (pos == 0 || chars.get(pos.wrapping_sub(1)) == Some(&'\n')).then_some(pos),
            RegexAtom::End => (pos == chars.len() || chars.get(pos) == Some(&'\n')).then_some(pos),
            RegexAtom::WordBoundary => {
                let prev_word = pos > 0 && is_word_char(chars[pos - 1]);
                let next_word = pos < chars.len() && is_word_char(chars[pos]);
                (prev_word != next_word).then_some(pos)
            }
            RegexAtom::Literal(expected) => {
                let actual = *chars.get(pos)?;
                let eq = if self.case_insensitive {
                    actual.eq_ignore_ascii_case(expected)
                } else {
                    actual == *expected
                };
                eq.then_some(pos + 1)
            }
            RegexAtom::Dot => {
                let actual = *chars.get(pos)?;
                (actual != '\n').then_some(pos + 1)
            }
            RegexAtom::Digit(neg) => {
                let actual = *chars.get(pos)?;
                (actual.is_ascii_digit() != *neg).then_some(pos + 1)
            }
            RegexAtom::Word(neg) => {
                let actual = *chars.get(pos)?;
                (is_word_char(actual) != *neg).then_some(pos + 1)
            }
            RegexAtom::Space(neg) => {
                let actual = *chars.get(pos)?;
                (actual.is_whitespace() != *neg).then_some(pos + 1)
            }
            RegexAtom::Class { negated, items } => {
                let actual = *chars.get(pos)?;
                let matched = items.iter().any(|item| match item {
                    ClassItem::Single(c) => {
                        if self.case_insensitive {
                            actual.eq_ignore_ascii_case(c)
                        } else {
                            actual == *c
                        }
                    }
                    ClassItem::Range(a, b) => {
                        if self.case_insensitive {
                            let low = actual.to_ascii_lowercase();
                            low >= a.to_ascii_lowercase() && low <= b.to_ascii_lowercase()
                        } else {
                            actual >= *a && actual <= *b
                        }
                    }
                    ClassItem::Digit(neg) => actual.is_ascii_digit() != *neg,
                    ClassItem::Word(neg) => is_word_char(actual) != *neg,
                    ClassItem::Space(neg) => actual.is_whitespace() != *neg,
                });
                (matched != *negated).then_some(pos + 1)
            }
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn parse_alt(chars: &[char], pos: &mut usize) -> Result<RegexNode, &'static str> {
    let mut branches = vec![parse_seq(chars, pos)?];
    while *pos < chars.len() && chars[*pos] == '|' {
        *pos += 1;
        branches.push(parse_seq(chars, pos)?);
    }
    Ok(if branches.len() == 1 {
        branches.pop().unwrap()
    } else {
        RegexNode::Alt(branches)
    })
}

fn parse_seq(chars: &[char], pos: &mut usize) -> Result<RegexNode, &'static str> {
    let mut items = Vec::new();
    while *pos < chars.len() && chars[*pos] != ')' && chars[*pos] != '|' {
        let mut node = parse_atom(chars, pos)?;
        if let Some((min, max, lazy)) = parse_quantifier(chars, pos)? {
            node = RegexNode::Repeat {
                inner: Box::new(node),
                min,
                max,
                lazy,
            };
        }
        items.push(node);
    }
    Ok(if items.len() == 1 {
        items.pop().unwrap()
    } else {
        RegexNode::Seq(items)
    })
}

fn parse_atom(chars: &[char], pos: &mut usize) -> Result<RegexNode, &'static str> {
    let ch = chars[*pos];
    match ch {
        '(' => {
            *pos += 1;
            let capture = if chars.get(*pos..*pos + 2) == Some(&['?', ':']) {
                *pos += 2;
                false
            } else {
                true
            };
            let inner = parse_alt(chars, pos)?;
            if chars.get(*pos) != Some(&')') {
                return Err("Unclosed group in regex.");
            }
            *pos += 1;
            Ok(RegexNode::Group {
                capture,
                inner: Box::new(inner),
            })
        }
        '[' => parse_class(chars, pos),
        '\\' => {
            *pos += 1;
            let Some(&esc) = chars.get(*pos) else {
                return Err("Trailing backslash in regex.");
            };
            *pos += 1;
            let atom = match esc {
                'd' => RegexAtom::Digit(false),
                'D' => RegexAtom::Digit(true),
                'w' => RegexAtom::Word(false),
                'W' => RegexAtom::Word(true),
                's' => RegexAtom::Space(false),
                'S' => RegexAtom::Space(true),
                'b' => RegexAtom::WordBoundary,
                'n' => RegexAtom::Literal('\n'),
                'r' => RegexAtom::Literal('\r'),
                't' => RegexAtom::Literal('\t'),
                other => RegexAtom::Literal(other),
            };
            Ok(RegexNode::Atom(atom))
        }
        '.' => {
            *pos += 1;
            Ok(RegexNode::Atom(RegexAtom::Dot))
        }
        '^' => {
            *pos += 1;
            Ok(RegexNode::Atom(RegexAtom::Start))
        }
        '$' => {
            *pos += 1;
            Ok(RegexNode::Atom(RegexAtom::End))
        }
        '*' | '+' | '?' => Err("Unexpected quantifier in regex."),
        other => {
            *pos += 1;
            Ok(RegexNode::Atom(RegexAtom::Literal(other)))
        }
    }
}

fn parse_class(chars: &[char], pos: &mut usize) -> Result<RegexNode, &'static str> {
    *pos += 1; // skip '['
    let negated = if chars.get(*pos) == Some(&'^') {
        *pos += 1;
        true
    } else {
        false
    };
    let mut items = Vec::new();
    while *pos < chars.len() && chars[*pos] != ']' {
        let first = if chars[*pos] == '\\' {
            *pos += 1;
            let Some(&esc) = chars.get(*pos) else {
                return Err("Unterminated escape in character class.");
            };
            *pos += 1;
            match esc {
                'd' => {
                    items.push(ClassItem::Digit(false));
                    continue;
                }
                'D' => {
                    items.push(ClassItem::Digit(true));
                    continue;
                }
                'w' => {
                    items.push(ClassItem::Word(false));
                    continue;
                }
                'W' => {
                    items.push(ClassItem::Word(true));
                    continue;
                }
                's' => {
                    items.push(ClassItem::Space(false));
                    continue;
                }
                'S' => {
                    items.push(ClassItem::Space(true));
                    continue;
                }
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                c => c,
            }
        } else {
            let c = chars[*pos];
            *pos += 1;
            c
        };
        if chars.get(*pos) == Some(&'-') && chars.get(*pos + 1).is_some_and(|&c| c != ']') {
            *pos += 1;
            let end = chars[*pos];
            *pos += 1;
            items.push(ClassItem::Range(first, end));
        } else {
            items.push(ClassItem::Single(first));
        }
    }
    if chars.get(*pos) != Some(&']') {
        return Err("Unclosed character class in regex.");
    }
    *pos += 1;
    Ok(RegexNode::Atom(RegexAtom::Class { negated, items }))
}

fn parse_quantifier(
    chars: &[char],
    pos: &mut usize,
) -> Result<Option<(usize, Option<usize>, bool)>, &'static str> {
    let Some(&ch) = chars.get(*pos) else {
        return Ok(None);
    };
    let (min, max) = match ch {
        '*' => {
            *pos += 1;
            (0, None)
        }
        '+' => {
            *pos += 1;
            (1, None)
        }
        '?' => {
            *pos += 1;
            (0, Some(1))
        }
        '{' => {
            let save = *pos;
            *pos += 1;
            let Some(min_num) = parse_usize(chars, pos) else {
                *pos = save;
                return Ok(None);
            };
            let max_num = if chars.get(*pos) == Some(&',') {
                *pos += 1;
                if chars.get(*pos) == Some(&'}') {
                    None
                } else {
                    let Some(m) = parse_usize(chars, pos) else {
                        *pos = save;
                        return Ok(None);
                    };
                    Some(m)
                }
            } else {
                Some(min_num)
            };
            if chars.get(*pos) != Some(&'}') || max_num.is_some_and(|m| m < min_num) || min_num > 128 {
                *pos = save;
                return Ok(None);
            }
            *pos += 1;
            (min_num, max_num)
        }
        _ => return Ok(None),
    };
    let lazy = if chars.get(*pos) == Some(&'?') {
        *pos += 1;
        true
    } else {
        false
    };
    Ok(Some((min, max, lazy)))
}

fn parse_usize(chars: &[char], pos: &mut usize) -> Option<usize> {
    let start = *pos;
    while *pos < chars.len() && chars[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == start {
        return None;
    }
    let s: String = chars[start..*pos].iter().collect();
    s.parse().ok()
}

pub(crate) fn extract_default_otp(text: &str) -> Option<String> {
    const PATTERNS: &[&str] = &[
        // Google-style G-123456
        r"\bG-([0-9]{6})\b",
        // Keyword near 4-8 digit or 3-3 dashed code
        r"(?i)(?:verification|verify|security|login|sign[- ]?in|one[- ]?time|confirmation|passcode|otp|pin|code)[^\n]{0,40}?\b([0-9]{3}-[0-9]{3})\b",
        r"(?i)(?:verification|verify|security|login|sign[- ]?in|one[- ]?time|confirmation|passcode|otp|pin|code)[^\n]{0,40}?\b([0-9]{4,8})\b",
        // Standalone 6-digit code not preceded by '#' (hex color)
        r"(?:^|[^#0-9a-zA-Z])([0-9]{6})(?:$|[^0-9a-zA-Z])",
    ];
    for pat in PATTERNS {
        if let Ok(re) = MiniRegex::compile(pat) {
            if let Some(code) = re.extract(text) {
                return Some(code);
            }
        }
    }
    None
}

// =============================================================================
// Operator Management Routes & Bot-Callable HTTP Endpoints
// =============================================================================

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToggleRequest {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantEntryInput {
    bot_name: String,
    access: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum UpdateGrantsRequest {
    Batch { grants: Vec<GrantEntryInput> },
    Single(GrantEntryInput),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotSearchHttp {
    bot_name: String,
    query: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotReadHttp {
    bot_name: String,
    message_id: String,
    #[serde(default)]
    account: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotThreadHttp {
    bot_name: String,
    thread_id: String,
    #[serde(default)]
    account: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotWaitCodeHttp {
    bot_name: String,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    since_secs: Option<u64>,
    #[serde(default, rename = "match")]
    pattern: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    poll_secs: Option<u64>,
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/integrations/gmail/accounts", get(list_accounts_route))
        .route(
            "/api/integrations/gmail/accounts/{id}",
            delete(delete_account_route),
        )
        .route(
            "/api/integrations/gmail/accounts/{id}/toggle",
            post(toggle_account_route),
        )
        .route(
            "/api/integrations/gmail/accounts/{id}/grants",
            put(update_grants_route),
        )
        .route(
            "/api/integrations/gmail/accounts/{id}/test",
            post(test_account_route),
        )
        .route("/api/integrations/gmail/search", post(bot_search_route))
        .route("/api/integrations/gmail/read", post(bot_read_route))
        .route("/api/integrations/gmail/thread", post(bot_thread_route))
        .route("/api/integrations/gmail/wait-code", post(bot_wait_code_route))
}

async fn list_accounts_route(State(w): State<Workspace>) -> Result<impl IntoResponse, ApiError> {
    let vault_configured = w.vault.is_some();
    let creds = gmail_oauth::load_client_config(&w.history, w.vault.as_ref()).ok().flatten();
    let db = w.history.db()?;
    let accounts = list_account_views(&db)?;
    Ok(Json(json!({
        "oauth_configured": creds.is_some(),
        "oauth_mode": crate::google_oauth_broker::mode(creds.as_ref()),
        "vault_configured": vault_configured,
        "oauth_vault_key": gmail_oauth::OAUTH_CLIENT_VAULT_KEY,
        "redirect_uri": format!("http://127.0.0.1:{}{}", w.port, gmail_oauth::CALLBACK_PATH),
        "accounts": accounts,
    })))
}

async fn toggle_account_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<ToggleRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if !valid_gmail_id(&id) {
        return Err(ApiError::NotFound);
    }
    let db = w.history.db()?;
    let changed = db
        .execute(
            "UPDATE gmail_accounts SET enabled = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id, i64::from(body.enabled), now()],
        )
        .map_err(StoreError::from)?;
    if changed == 0 {
        return Err(ApiError::NotFound);
    }
    let rec = account_by_id(&db, &id)?.ok_or(ApiError::NotFound)?;
    Ok(Json(to_account_view(&db, rec)?))
}

async fn delete_account_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    if !disconnect_account_record(&w.history, w.vault.as_ref(), &id)? {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({ "deleted": true, "id": id })))
}

async fn update_grants_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<UpdateGrantsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if !valid_gmail_id(&id) {
        return Err(ApiError::NotFound);
    }
    let entries = match body {
        UpdateGrantsRequest::Batch { grants } => grants,
        UpdateGrantsRequest::Single(entry) => vec![entry],
    };
    if entries.len() > 256 {
        return Err(Failure::Input("Too many bot grant entries in one request.").into());
    }
    for entry in &entries {
        if !valid_bot_name(&entry.bot_name) {
            return Err(Failure::Input("Invalid bot_name in Gmail grants.").into());
        }
        if !valid_access(&entry.access) {
            return Err(
                Failure::Input("Grant access must be one of: none, read, read_draft.").into(),
            );
        }
    }
    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM gmail_accounts WHERE id = ?1)",
            [&id],
            |row| row.get(0),
        )
        .map_err(StoreError::from)?;
    if !exists {
        return Err(ApiError::NotFound);
    }
    let ts = now();
    for entry in &entries {
        let name = entry.bot_name.trim();
        tx.execute(
            "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id, bot_name) DO UPDATE
             SET access = excluded.access, updated_ms = excluded.updated_ms",
            params![id, name, entry.access, ts],
        )
        .map_err(StoreError::from)?;
    }
    tx.execute(
        "UPDATE gmail_accounts SET updated_ms = ?2 WHERE id = ?1",
        params![id, ts],
    )
    .map_err(StoreError::from)?;
    tx.commit().map_err(StoreError::from)?;

    let grants = account_grants(&db, &id)?;
    Ok(Json(json!({ "account_id": id, "grants": grants })))
}

async fn test_account_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let account = {
        let db = w.history.db()?;
        account_by_id(&db, &id)?.ok_or(ApiError::NotFound)?
    };
    let Some(vault) = w.vault.as_ref() else {
        let msg = "SwarmHub Vault is not configured.";
        record_account_sync(&w.history, &id, None, Some(msg));
        return Ok(Json(json!({ "ok": false, "error": msg })));
    };
    let api = GmailApi::default();
    match api
        .profile(&w.history, vault, &account.vault_token_key, true)
        .await
    {
        Ok(profile) => {
            record_account_sync(&w.history, &id, profile.history_id.as_deref(), None);
            Ok(Json(json!({
                "ok": true,
                "email": profile.email_address,
                "messages_total": profile.messages_total,
                "threads_total": profile.threads_total,
                "history_id": profile.history_id,
            })))
        }
        Err(err) => {
            let msg = api_error_summary(&err);
            record_account_sync(&w.history, &id, None, Some(&msg));
            Ok(Json(json!({ "ok": false, "error": msg })))
        }
    }
}

fn api_error_summary(err: &ApiError) -> String {
    match err {
        ApiError::ConnectedFiles(msg) | ApiError::Conflict(msg) => (*msg).to_owned(),
        ApiError::NotFound => "Requested Gmail resource was not found.".to_owned(),
        ApiError::Core(Failure::Input(msg)) => (*msg).to_owned(),
        _ => "Gmail request failed.".to_owned(),
    }
}

async fn execute_bot_ask(
    history: &History,
    vault: Option<&Vault>,
    api: &GmailApi,
    bot_name: &str,
    bot_id: Option<&str>,
    ask: Ask,
) -> Result<Value, String> {
    let vault = vault.ok_or_else(|| "SwarmHub Vault is not configured.".to_owned())?;
    let requested_account = match &ask {
        Ask::Search { account, .. }
        | Ask::Read { account, .. }
        | Ask::Thread { account, .. }
        | Ask::WaitCode { account, .. } => account.as_deref(),
    };
    let account = {
        let db = history
            .db()
            .map_err(|_| "Could not open workspace database.".to_owned())?;
        resolve_granted_account(&db, bot_name, bot_id, requested_account)?
    };
    let result = match ask {
        Ask::Search { query, limit, .. } => {
            if query.len() > 512 || query.chars().any(crate::email_drafts::control) {
                return Err("Gmail search query must be plain text up to 512 bytes.".into());
            }
            let limit = limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT);
            let messages = api
                .search(history, vault, &account.vault_token_key, &query, limit)
                .await
                .map_err(|e| api_error_summary(&e))?;
            json!({
                "account": account.email,
                "query": query,
                "count": messages.len(),
                "messages": messages,
            })
        }
        Ask::Read { message_id, .. } => {
            let detail = api
                .read_message(history, vault, &account.vault_token_key, &message_id)
                .await
                .map_err(|e| api_error_summary(&e))?;
            json!({
                "account": account.email,
                "message": detail,
            })
        }
        Ask::Thread { thread_id, .. } => {
            let thread = api
                .read_thread(
                    history,
                    vault,
                    &account.vault_token_key,
                    &account.email,
                    &thread_id,
                )
                .await
                .map_err(|e| api_error_summary(&e))?;
            serde_json::to_value(thread).map_err(|_| "Failed to serialize Gmail thread.".to_owned())?
        }
        Ask::WaitCode {
            from,
            since_secs,
            pattern,
            timeout_secs,
            poll_secs,
            ..
        } => {
            let found = api
                .wait_code(
                    history,
                    vault,
                    &account.vault_token_key,
                    &account.email,
                    from.as_deref(),
                    since_secs.unwrap_or(DEFAULT_WAIT_SINCE_SECS),
                    pattern.as_deref(),
                    timeout_secs.unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS),
                    poll_secs.unwrap_or(DEFAULT_WAIT_POLL_SECS),
                )
                .await
                .map_err(|e| api_error_summary(&e))?;
            serde_json::to_value(found)
                .map_err(|_| "Failed to serialize wait-code response.".to_owned())?
        }
    };
    record_account_sync(history, &account.id, None, None);
    Ok(result)
}

async fn bot_search_route(
    State(w): State<Workspace>,
    Json(body): Json<BotSearchHttp>,
) -> Result<impl IntoResponse, ApiError> {
    run_bot_http(
        &w,
        &body.bot_name,
        Ask::Search {
            query: body.query,
            account: body.account,
            limit: body.limit,
        },
    )
    .await
}

async fn bot_read_route(
    State(w): State<Workspace>,
    Json(body): Json<BotReadHttp>,
) -> Result<impl IntoResponse, ApiError> {
    run_bot_http(
        &w,
        &body.bot_name,
        Ask::Read {
            message_id: body.message_id,
            account: body.account,
        },
    )
    .await
}

async fn bot_thread_route(
    State(w): State<Workspace>,
    Json(body): Json<BotThreadHttp>,
) -> Result<impl IntoResponse, ApiError> {
    run_bot_http(
        &w,
        &body.bot_name,
        Ask::Thread {
            thread_id: body.thread_id,
            account: body.account,
        },
    )
    .await
}

async fn bot_wait_code_route(
    State(w): State<Workspace>,
    Json(body): Json<BotWaitCodeHttp>,
) -> Result<impl IntoResponse, ApiError> {
    run_bot_http(
        &w,
        &body.bot_name,
        Ask::WaitCode {
            from: body.from,
            account: body.account,
            since_secs: body.since_secs,
            pattern: body.pattern,
            timeout_secs: body.timeout_secs,
            poll_secs: body.poll_secs,
        },
    )
    .await
}

async fn run_bot_http(
    w: &Workspace,
    bot_name: &str,
    ask: Ask,
) -> Result<Json<Value>, ApiError> {
    if !valid_bot_name(bot_name) {
        return Err(Failure::Input("Invalid bot_name.").into());
    }
    let bot_id = w
        .history
        .db()
        .ok()
        .and_then(|db| bots::of_agent(&db, bot_name).ok().flatten())
        .map(|b| b.id);
    let value = execute_bot_ask(
        &w.history,
        w.vault.as_ref(),
        &GmailApi::default(),
        bot_name.trim(),
        bot_id.as_deref(),
        ask,
    )
    .await
    .map_err(|msg| ApiError::Core(Failure::Rejected("gmail_denied".into(), msg)))?;
    Ok(Json(value))
}

// =============================================================================
// Socket Road Handler (MCP + CLI)
// =============================================================================

const SESSION_REQUIRED: &str = "Gmail requires a registered SwarmHub bot session. Relaunch the bot from SwarmHub and retry. For Codex MCP, check that SWARMHUB_JOURNAL and SWARMHUB_LAUNCH_KEY are forwarded.";

fn session_error(error: String) -> String {
    // The spool transport can append guidance after the workspace refusal.
    error.replacen(crate::helpers::UNREGISTERED, SESSION_REQUIRED, 1)
}

pub(crate) fn request(ask: Ask) -> Result<String, String> {
    road::ask(Action::Gmail(ask), road::PATIENCE)
        .map(|reply| reply.text)
        .map_err(session_error)
}

pub(crate) async fn answer(
    w: &Workspace,
    core_id: Result<String, String>,
    launch: &str,
    ask: Ask,
) -> Result<String, String> {
    core_id.map_err(session_error)?;
    let (bot_name, bot_id) = {
        let db = w
            .history
            .db()
            .map_err(|_| "Could not open workspace database.".to_owned())?;
        match bots::of_launch(&db, launch).map_err(|_| "Could not identify calling bot.".to_owned())? {
            bots::Who::Bot(bot) => (bot.name, Some(bot.id)),
            bots::Who::Helper => {
                return Err(
                    "Gmail access is strictly scoped per registered bot and is not granted to helper sessions."
                        .into(),
                );
            }
            bots::Who::Nobody => {
                return Err(SESSION_REQUIRED.into());
            }
        }
    };
    let value = execute_bot_ask(
        &w.history,
        w.vault.as_ref(),
        &GmailApi::default(),
        &bot_name,
        bot_id.as_deref(),
        ask,
    )
    .await?;
    serde_json::to_string_pretty(&value).map_err(|_| "Failed to format Gmail response.".to_owned())
}

// =============================================================================
// MCP Tool Definitions & Parser
// =============================================================================

pub(crate) fn mcp_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "gmail_search",
            "description": "Search Gmail messages in a connected account granted to this bot. Returns clean JSON message summaries (id, thread_id, from, to, subject, date, snippet).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Gmail search query (e.g. 'from:github.com newer_than:1d')." },
                    "account": { "type": "string", "description": "Optional Gmail email, label, or account ID (required only when multiple accounts are granted)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25, "description": "Maximum messages to return (default 10, max 25)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gmail_read",
            "description": "Read a Gmail message by ID. Returns clean plain-text body (HTML/quoted chains stripped, bounded size) and attachment filenames/sizes without downloading binaries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message_id": { "type": "string", "description": "Gmail message ID from gmail_search." },
                    "account": { "type": "string", "description": "Optional Gmail email, label, or account ID." }
                },
                "required": ["message_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gmail_thread",
            "description": "Read an entire Gmail thread by thread_id. Returns clean plain-text messages and attachment metadata.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "Gmail thread ID from gmail_search or gmail_read." },
                    "account": { "type": "string", "description": "Optional Gmail email, label, or account ID." }
                },
                "required": ["thread_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gmail_wait_code",
            "description": "Fast OTP / verification code lookup in a granted Gmail account. Polls recent messages and extracts the verification code (replaces sb-mail wait-code).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": { "type": "string", "description": "Optional sender email or domain filter (e.g. 'noreply@github.com')." },
                    "account": { "type": "string", "description": "Optional Gmail email, label, or account ID." },
                    "since_secs": { "type": "integer", "minimum": 10, "maximum": 3600, "description": "Lookback window in seconds (default 180)." },
                    "match": { "type": "string", "description": "Optional regex to extract the code (returns capture group 1 if present, else full match)." },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 90, "description": "Maximum seconds to wait (default 30, max 90)." },
                    "poll_secs": { "type": "integer", "minimum": 1, "maximum": 15, "description": "Seconds between polls (default 3)." }
                },
                "additionalProperties": false
            }
        }),
    ]
}

pub(crate) fn parse_mcp_call(name: &str, args: &Value) -> Result<Option<Ask>, String> {
    let opt_str = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let req_str = |key: &str| {
        opt_str(key).ok_or_else(|| format!("Missing required string argument `{key}`."))
    };
    let opt_u64 = |key: &str| -> Result<Option<u64>, String> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .ok_or_else(|| format!("Argument `{key}` must be a non-negative integer."))
                .map(Some),
        }
    };
    let ask = match name {
        "gmail_search" => Ask::Search {
            query: req_str("query")?,
            account: opt_str("account"),
            limit: opt_u64("limit")?.map(|v| v as usize),
        },
        "gmail_read" => Ask::Read {
            message_id: req_str("message_id")?,
            account: opt_str("account"),
        },
        "gmail_thread" => Ask::Thread {
            thread_id: req_str("thread_id")?,
            account: opt_str("account"),
        },
        "gmail_wait_code" => Ask::WaitCode {
            from: opt_str("from"),
            account: opt_str("account"),
            since_secs: opt_u64("since_secs")?,
            pattern: opt_str("match"),
            timeout_secs: opt_u64("timeout_secs")?,
            poll_secs: opt_u64("poll_secs")?,
        },
        _ => return Ok(None),
    };
    Ok(Some(ask))
}

// =============================================================================
// CLI Subcommand: `swarmhub-herdr gmail search|read|thread|wait-code`
// =============================================================================

fn parse_cli_args(args: &[String]) -> Result<Option<Ask>, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Ok(None);
    };
    if verb == "--help" || verb == "-h" || verb == "help" {
        return Ok(None);
    }
    let mut positional = Vec::new();
    let mut account = None;
    let mut limit = None;
    let mut from = None;
    let mut since_secs = None;
    let mut pattern = None;
    let mut timeout_secs = None;
    let mut poll_secs = None;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--account" => {
                account = Some(
                    iter.next()
                        .ok_or("Missing value after --account.")?
                        .clone(),
                );
            }
            "--limit" => {
                let raw = iter.next().ok_or("Missing value after --limit.")?;
                limit = Some(raw.parse::<usize>().map_err(|_| "--limit must be an integer.")?);
            }
            "--from" => {
                from = Some(iter.next().ok_or("Missing value after --from.")?.clone());
            }
            "--since" | "--since-secs" => {
                let raw = iter.next().ok_or("Missing value after --since.")?;
                since_secs = Some(raw.parse::<u64>().map_err(|_| "--since must be an integer.")?);
            }
            "--match" => {
                pattern = Some(iter.next().ok_or("Missing value after --match.")?.clone());
            }
            "--timeout" | "--timeout-secs" => {
                let raw = iter.next().ok_or("Missing value after --timeout.")?;
                timeout_secs = Some(raw.parse::<u64>().map_err(|_| "--timeout must be an integer.")?);
            }
            "--poll" | "--poll-secs" => {
                let raw = iter.next().ok_or("Missing value after --poll.")?;
                poll_secs = Some(raw.parse::<u64>().map_err(|_| "--poll must be an integer.")?);
            }
            other if other.starts_with("--") => {
                return Err(format!("Unknown flag `{other}` for `gmail {verb}`."));
            }
            other => positional.push(other.to_owned()),
        }
    }

    let ask = match verb.as_str() {
        "search" => {
            if positional.is_empty() {
                return Err("Usage: swarmhub-herdr gmail search QUERY [--account ACCOUNT] [--limit N]".into());
            }
            Ask::Search {
                query: positional.join(" "),
                account,
                limit,
            }
        }
        "read" => {
            let [message_id] = positional.as_slice() else {
                return Err("Usage: swarmhub-herdr gmail read MESSAGE_ID [--account ACCOUNT]".into());
            };
            Ask::Read {
                message_id: message_id.clone(),
                account,
            }
        }
        "thread" => {
            let [thread_id] = positional.as_slice() else {
                return Err("Usage: swarmhub-herdr gmail thread THREAD_ID [--account ACCOUNT]".into());
            };
            Ask::Thread {
                thread_id: thread_id.clone(),
                account,
            }
        }
        "wait-code" => {
            if !positional.is_empty() {
                return Err("Usage: swarmhub-herdr gmail wait-code [--from SENDER] [--account ACCOUNT] [--since SECS] [--match REGEX] [--timeout SECS] [--poll SECS]".into());
            }
            Ask::WaitCode {
                from,
                account,
                since_secs,
                pattern,
                timeout_secs,
                poll_secs,
            }
        }
        other => {
            return Err(format!(
                "Unknown gmail subcommand `{other}`. Use: search, read, thread, wait-code."
            ));
        }
    };
    Ok(Some(ask))
}

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let Some(ask) = parse_cli_args(&args)? else {
        println!("{CLI_USAGE}");
        return Ok(());
    };
    println!("{}", request(ask)?);
    Ok(())
}

/// Lists all connected Gmail accounts and their per-bot grants (optionally filtered to one bot name).
pub(crate) fn list_rights(
    db: &Connection,
    bot_filter: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id, email, label, scopes, enabled
         FROM gmail_accounts
         ORDER BY created_ms ASC, email COLLATE NOCASE",
    )?;
    let accounts: Vec<(String, String, String, String, bool)> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, i64>(4)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access FROM gmail_bot_grants
         WHERE account_id = ?1
         ORDER BY bot_name COLLATE NOCASE",
    )?;
    let mut out = Vec::with_capacity(accounts.len());
    for (id, email, label, scopes, enabled) in accounts {
        let grants: Vec<Value> = grant_stmt
            .query_map([&id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(name, _)| bot_filter.is_none_or(|wanted| name.eq_ignore_ascii_case(wanted)))
            .map(|(bot_name, access)| json!({ "bot_name": bot_name, "access": access }))
            .collect();
        out.push(json!({
            "id": id,
            "email": email,
            "label": label,
            "scopes": scopes,
            "enabled": enabled,
            "grants": grants,
        }));
    }
    Ok(out)
}

/// Sets or revokes (`"none"`) a bot's Gmail grant on the target account(s) inside an open transaction.
pub(crate) fn set_bot_grant(
    db: &Connection,
    bot_name: &str,
    access: &str,
    account: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<Result<Vec<Value>, String>> {
    let canonical_bot = bot_name.trim();
    if !valid_bot_name(canonical_bot) {
        return Ok(Err("Invalid bot_name in Gmail grants.".into()));
    }
    let level = access.trim().to_ascii_lowercase();
    if !valid_access(&level) {
        return Ok(Err("Invalid Gmail grant access tier.".into()));
    }
    let mut stmt = db.prepare(
        "SELECT id, email, label FROM gmail_accounts ORDER BY created_ms ASC, email COLLATE NOCASE",
    )?;
    let accounts: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if accounts.is_empty() {
        return Ok(Err("No Gmail accounts are connected.".into()));
    }
    let targets: Vec<(String, String, String)> = match account.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if accounts.len() == 1 {
                accounts
            } else {
                let emails: Vec<&str> = accounts.iter().map(|(_, email, _)| email.as_str()).collect();
                return Ok(Err(format!(
                    "Multiple Gmail accounts are connected ({}). Specify --account EMAIL_OR_ID or --account all.",
                    emails.join(", ")
                )));
            }
        }
        Some(req) if req.eq_ignore_ascii_case("all") => accounts,
        Some(req) => {
            let matched: Vec<_> = accounts
                .into_iter()
                .filter(|(id, email, _)| id == req || email.eq_ignore_ascii_case(req))
                .collect();
            if matched.is_empty() {
                return Ok(Err(format!("No Gmail account matches \"{req}\".")));
            }
            if matched.len() > 1 {
                return Ok(Err(format!(
                    "Multiple Gmail accounts match \"{req}\". Use an exact account id."
                )));
            }
            matched
        }
    };
    let mut updated = Vec::with_capacity(targets.len());
    for (account_id, email, label) in targets {
        let previous: String = db
            .query_row(
                "SELECT access FROM gmail_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)
                 ORDER BY updated_ms DESC LIMIT 1",
                params![account_id, canonical_bot],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "none".into());
        if level == "none" {
            db.execute(
                "DELETE FROM gmail_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![account_id, canonical_bot],
            )?;
        } else {
            db.execute(
                "DELETE FROM gmail_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2) AND bot_name != ?2",
                params![account_id, canonical_bot],
            )?;
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_id, bot_name) DO UPDATE
                 SET access = excluded.access, updated_ms = excluded.updated_ms",
                params![account_id, canonical_bot, level, now_ms],
            )?;
        }
        db.execute(
            "UPDATE gmail_accounts SET updated_ms = ?2 WHERE id = ?1",
            params![account_id, now_ms],
        )?;
        updated.push(json!({
            "account_id": account_id,
            "email": email,
            "label": label,
            "previous": previous,
            "access": level,
        }));
    }
    Ok(Ok(updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fleet_policy::{
            principals::{ParkPin, Principal, Purpose, Target},
            tests::{WORKSPACE, envelope, policy},
        },
        gmail_oauth::TokenBundle,
        outbound::{self, Email},
        parks,
    };
    use axum::routing::get as axum_get;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    fn seed_account(
        history: &History,
        vault: &Vault,
        id: &str,
        email: &str,
        label: &str,
        scopes: &str,
        enabled: bool,
    ) -> String {
        let token_key = format!("gmail token {id}");
        let ts = now();
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO gmail_accounts
                 (id, email, label, scopes, enabled, vault_token_key, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![id, email, label, scopes, i64::from(enabled), token_key, ts],
            )
            .unwrap();
        gmail_oauth::save_token_bundle(
            vault,
            history,
            &token_key,
            &TokenBundle {
                issuer: Default::default(),
                refresh_token: format!("refresh-{id}"),
                access_token: Some(format!("access-{id}")),
                expires_at_ms: ts + 3_600_000,
            },
        )
        .unwrap();
        token_key
    }

    fn seed_grant(history: &History, account_id: &str, bot_name: &str, access: &str) {
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET access = excluded.access",
                params![account_id, bot_name, access, now()],
            )
            .unwrap();
    }

    #[test]
    fn migration_v131_tables_and_grant_check_constraint() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert!(version >= 131);

        db.execute(
            "INSERT INTO gmail_accounts (id, email, label, scopes, enabled, vault_token_key, created_ms, updated_ms)
             VALUES ('acc1', 'ops@example.com', 'Ops', 'readonly', 1, 'gmail token acc1', 1, 1)",
            [],
        )
        .unwrap();

        // Valid grant succeeds
        db.execute(
            "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
             VALUES ('acc1', 'sentinel', 'read_draft', 1)",
            [],
        )
        .unwrap();

        // Invalid access value rejected by CHECK constraint
        assert!(
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc1', 'badbot', 'admin', 1)",
                [],
            )
            .is_err()
        );
    }

    #[test]
    fn mime_plain_text_html_stripping_quoted_chains_and_attachments() {
        let html_body = "<html><head><style>.x{color:#123456;}</style></head><body><p>Hello &amp; welcome!</p><p>Your code is <b>482910</b>.</p><div>On Mon, Jan 1, 2026 Alice wrote:<br>&gt; Previous thread text</div></body></html>";
        let encoded_html = URL_SAFE_NO_PAD.encode(html_body.as_bytes());
        let raw = RawMessage {
            id: "msg1".into(),
            thread_id: "thr1".into(),
            snippet: "Hello &amp; welcome".into(),
            payload: Some(RawPart {
                mime_type: "multipart/mixed".into(),
                filename: String::new(),
                headers: vec![
                    RawHeader { name: "From".into(), value: "noreply@service.test".into() },
                    RawHeader { name: "To".into(), value: "alice@example.com".into() },
                    RawHeader { name: "Subject".into(), value: "Verify login".into() },
                    RawHeader { name: "Date".into(), value: "Mon, 1 Jan 2026 10:00:00 +0000".into() },
                ],
                body: None,
                parts: vec![
                    RawPart {
                        mime_type: "text/html".into(),
                        filename: String::new(),
                        headers: vec![],
                        body: Some(RawBody {
                            attachment_id: None,
                            size: html_body.len() as u64,
                            data: Some(encoded_html),
                        }),
                        parts: vec![],
                    },
                    RawPart {
                        mime_type: "application/pdf".into(),
                        filename: "invoice-2026.pdf".into(),
                        headers: vec![],
                        body: Some(RawBody {
                            attachment_id: Some("ATT_ID_BINARY_NOT_DOWNLOADED".into()),
                            size: 98_432,
                            data: None,
                        }),
                        parts: vec![],
                    },
                ],
            }),
        };

        let detail = extract_detail(&raw);
        assert_eq!(detail.from, "noreply@service.test");
        assert_eq!(detail.subject, "Verify login");
        assert!(detail.body.contains("Hello & welcome!"));
        assert!(detail.body.contains("Your code is 482910."));
        assert!(!detail.body.contains("#123456"));
        assert!(!detail.body.contains("Previous thread text"));
        assert!(!detail.body_truncated);
        assert_eq!(detail.attachments.len(), 1);
        assert_eq!(detail.attachments[0].filename, "invoice-2026.pdf");
        assert_eq!(detail.attachments[0].size, 98_432);
    }

    #[test]
    fn otp_wait_code_regex_and_default_extraction() {
        assert_eq!(
            extract_default_otp("Your verification code is 739104. It expires in 10 minutes."),
            Some("739104".into())
        );
        assert_eq!(
            extract_default_otp("Use G-519204 to verify your Google account."),
            Some("519204".into())
        );
        assert_eq!(
            extract_default_otp("Security code: 123-456 for sign-in."),
            Some("123-456".into())
        );
        // Should not match hex color codes like #123456
        assert_eq!(extract_default_otp("Background color is #123456."), None);

        // Custom regex with capture group 1
        let re = MiniRegex::compile(r"(?i)token:\s*([A-Z0-9]{8})").unwrap();
        assert_eq!(re.extract("Your TOKEN: AB12CD34 is ready"), Some("AB12CD34".into()));

        // Custom regex without capture group returns full match
        let re2 = MiniRegex::compile(r"\b[0-9]{5}\b").unwrap();
        assert_eq!(re2.extract("PIN is 90210!"), Some("90210".into()));

        // Capture group backtracking for greedy repeat and alternation
        let re_star = MiniRegex::compile(r"(.*)a").unwrap();
        assert_eq!(re_star.extract("xxab"), Some("xx".into()));

        let re_alt_b = MiniRegex::compile(r"(a|ab)b").unwrap();
        assert_eq!(re_alt_b.extract("abb"), Some("a".into()));

        let re_alt_c = MiniRegex::compile(r"(a|ab)c").unwrap();
        assert_eq!(re_alt_c.extract("abc"), Some("ab".into()));

        // OTP extraction with backtracking capture group
        let re_otp = MiniRegex::compile(r"(?i)code:\s*([0-9]+)-[a-z]+").unwrap();
        assert_eq!(re_otp.extract("Your code: 482910-done"), Some("482910".into()));

        // Catastrophic backtracking remains strictly bounded by step budget
        let re_evil = MiniRegex::compile(r"(a+)+b").unwrap();
        assert_eq!(re_evil.extract(&"a".repeat(40)), None);
    }

    #[test]
    fn strict_per_bot_grant_enforcement_and_disconnect_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        let token_a = seed_account(&history, &vault, "acc_a", "work@example.com", "Work", "readonly", true);
        let _token_b = seed_account(&history, &vault, "acc_b", "personal@example.com", "Personal", "readonly", true);
        let _token_off = seed_account(&history, &vault, "acc_off", "off@example.com", "Disabled", "readonly", false);

        seed_grant(&history, "acc_a", "scout", "read");
        seed_grant(&history, "acc_b", "scout", "none");
        seed_grant(&history, "acc_off", "scout", "read");
        seed_grant(&history, "acc_a", "chief", "read_draft");
        seed_grant(&history, "acc_b", "chief", "read");

        let db = history.db().unwrap();

        // Grants preserve read_draft without downgrading to read.
        let grants = account_grants(&db, "acc_a").unwrap();
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0].bot_name, "chief");
        assert_eq!(grants[0].access, "read_draft");
        assert_eq!(grants[1].bot_name, "scout");
        assert_eq!(grants[1].access, "read");

        // Ungranted bot is strictly denied
        assert!(resolve_granted_account(&db, "stranger", None, None).is_err());

        // Scout has exactly 1 enabled granted account (acc_b is 'none', acc_off is disabled) -> auto-selected
        let resolved = resolve_granted_account(&db, "scout", None, None).unwrap();
        assert_eq!(resolved.id, "acc_a");
        // Explicitly asking for 'none' or disabled account is denied
        assert!(resolve_granted_account(&db, "scout", None, Some("personal@example.com")).is_err());
        assert!(resolve_granted_account(&db, "scout", None, Some("off@example.com")).is_err());

        // Chief has 2 granted accounts -> omitting account prompts disambiguation, specifying label works
        assert!(resolve_granted_account(&db, "chief", None, None).is_err());
        assert_eq!(
            resolve_granted_account(&db, "chief", None, Some("Personal")).unwrap().id,
            "acc_b"
        );
        drop(db);

        // Disconnect removes DB account, cascades grants, AND removes token from Vault
        assert!(vault.lookup(&history, &token_a).unwrap().is_some());
        assert!(disconnect_account_record(&history, Some(&vault), "acc_a").unwrap());
        assert!(vault.lookup(&history, &token_a).unwrap().is_none());
        let db = history.db().unwrap();
        assert!(account_by_id(&db, "acc_a").unwrap().is_none());
        assert!(account_grants(&db, "acc_a").unwrap().is_empty());
        // Scout now has 0 granted enabled accounts -> denied
        assert!(resolve_granted_account(&db, "scout", None, None).is_err());
    }

    #[tokio::test]
    async fn mock_gmail_api_search_read_thread_wait_code_and_approved_send() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault
            .put_connector(
                &history,
                gmail_oauth::OAUTH_CLIENT_VAULT_KEY,
                r#"{"client_id":"cid","client_secret":"csec"}"#.into(),
            )
            .unwrap();

        let sent_payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_capture = sent_payloads.clone();
        let wait_polls = Arc::new(AtomicUsize::new(0));
        let wait_polls_ref = wait_polls.clone();

        let otp_plain = URL_SAFE_NO_PAD.encode(b"Your login verification code is 654321.");
        let otp_plain_2 = otp_plain.clone();
        let mock_app = Router::new()
            .route(
                "/gmail/v1/users/me/messages",
                axum_get(move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                    let wait_polls_ref = wait_polls_ref.clone();
                    async move {
                        let query = q.get("q").cloned().unwrap_or_default();
                        if query.contains("from:otp@bank.test") {
                            let n = wait_polls_ref.fetch_add(1, Ordering::Relaxed);
                            if n == 0 {
                                return Json(json!({ "messages": [] }));
                            }
                            return Json(json!({ "messages": [{ "id": "m_otp" }] }));
                        }
                        Json(json!({ "messages": [{ "id": "m1" }] }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/{id}",
                axum_get(move |Path(id): Path<String>| {
                    let otp_plain = otp_plain.clone();
                    async move {
                        Json(json!({
                            "id": id,
                            "threadId": "t1",
                            "snippet": "Verification code",
                            "payload": {
                                "mimeType": "text/plain",
                                "headers": [
                                    { "name": "From", "value": "otp@bank.test" },
                                    { "name": "To", "value": "ops@example.com" },
                                    { "name": "Subject", "value": "Login Code" },
                                    { "name": "Date", "value": "Tue, 2 Jan 2026 12:00:00 +0000" }
                                ],
                                "body": { "size": 39, "data": otp_plain }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/threads/{id}",
                axum_get(move |Path(id): Path<String>| {
                    let otp_plain_2 = otp_plain_2.clone();
                    async move {
                        Json(json!({
                            "id": id,
                            "messages": [{
                                "id": "m1",
                                "threadId": id,
                                "snippet": "Verification code",
                                "payload": {
                                    "mimeType": "text/plain",
                                    "headers": [
                                        { "name": "From", "value": "otp@bank.test" },
                                        { "name": "To", "value": "ops@example.com" },
                                        { "name": "Subject", "value": "Login Code" },
                                        { "name": "Date", "value": "Tue, 2 Jan 2026 12:00:00 +0000" }
                                    ],
                                    "body": { "size": 39, "data": otp_plain_2 }
                                }
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/send",
                post(move |Json(body): Json<Value>| {
                    let sent_capture = sent_capture.clone();
                    async move {
                        sent_capture.lock().unwrap().push(body);
                        Json(json!({ "id": "gmail-sent-001", "threadId": "t_sent" }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let api = GmailApi {
            api_base: format!("http://{addr}"),
            oauth: OAuthEndpoints {
                auth_url: format!("http://{addr}/auth"),
                token_url: format!("http://{addr}/token"),
                profile_url: format!("http://{addr}/profile"),
                userinfo_url: format!("http://{addr}/userinfo"),
                https_only: false,
            },
        };

        // Seed readonly account + grant to bot "ops"
        seed_account(&history, &vault, "acc_ro", "ro@example.com", "RO", "readonly", true);
        seed_grant(&history, "acc_ro", "ops", "read");

        // Search
        let search_res = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ops",
            None,
            Ask::Search {
                query: "login".into(),
                account: None,
                limit: Some(5),
            },
        )
        .await
        .unwrap();
        assert_eq!(search_res["count"], 1);
        assert_eq!(search_res["messages"][0]["id"], "m1");

        // Read
        let read_res = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ops",
            None,
            Ask::Read {
                message_id: "m1".into(),
                account: None,
            },
        )
        .await
        .unwrap();
        assert!(read_res["message"]["body"].as_str().unwrap().contains("654321"));

        // Thread
        let thread_res = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ops",
            None,
            Ask::Thread {
                thread_id: "t1".into(),
                account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(thread_res["messages"].as_array().unwrap().len(), 1);

        // Wait-code (polls twice: empty first, then finds 654321 on second poll)
        let wait_res = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ops",
            None,
            Ask::WaitCode {
                from: Some("otp@bank.test".into()),
                account: None,
                since_secs: Some(180),
                pattern: None,
                timeout_secs: Some(5),
                poll_secs: Some(1),
            },
        )
        .await
        .unwrap();
        assert_eq!(wait_res["found"], true);
        assert_eq!(wait_res["code"], "654321");

        // Test send_approved_email security gates:
        // 1) Stage an outbound email draft for ro@example.com -> unapproved must fail!
        let mut db = history.db().unwrap();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        let msg_row: i64 = tx
            .query_row(
                "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,detail,at_ms,launch_key)
                 VALUES ('c1','a1',1,'ops','task','sent','t','d',1,'11111111111111111111111111111111') RETURNING id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        tx.execute(
            "INSERT INTO email_drafts(message,launch,recipients,subject,body,fingerprint)
             VALUES(?1,'11111111111111111111111111111111','bob@example.com','Hello','Approved test email.',X'00')",
            [msg_row],
        )
        .unwrap();
        let ro_version = outbound::stage_legacy(
            &tx,
            msg_row,
            "workspace:operator",
            0,
            Payload::Email(Email {
                sender: "ro@example.com".into(),
                to: vec!["bob@example.com".into()],
                cc: vec![],
                bcc: vec![],
                subject: "Hello".into(),
                in_reply_to: None,
                thread_id: None,
                body: "Approved test email.".into(),
            }),
        )
        .unwrap();
        tx.commit().unwrap();
        drop(db);

        // Unapproved draft MUST be rejected
        assert!(
            send_approved_email_with_api(
                &history,
                &vault,
                &api,
                &ro_version.park.id,
                "<msg1@outbound.swarmhub.invalid>",
                1_700_000_000_000,
            )
            .await
            .is_err()
        );

        // Approve the draft for ro@example.com -> still rejected because account is readonly!
        let fp_dir = tempfile::tempdir().unwrap();
        let fixture = crate::fleet_policy::tests::Fixture::new(fp_dir.path(), WORKSPACE, false);
        let signed = fixture.sign_decision(envelope(
            WORKSPACE,
            Principal::Operator,
            Purpose::AuthorizeOutbound,
            Target::Park {
                park: ParkPin {
                    id: ro_version.park.id.clone(),
                    revision: format!("{}-{}", ro_version.draft_id, ro_version.version),
                    manifest_digest: ro_version.park.manifest_digest.clone(),
                },
                policy: policy(1, vec![]).reference().unwrap(),
            },
            "nonce-ro-1",
        ));
        let signed_json = serde_json::to_string(&signed).unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO outbound_approvals(park_id,workspace,nonce,signed,recorded_ms)
                 VALUES(?1,?2,?3,?4,?5)",
                params![ro_version.park.id, WORKSPACE, "nonce-ro-1", signed_json, now()],
            )
            .unwrap();
        }
        assert!(
            send_approved_email_with_api(
                &history,
                &vault,
                &api,
                &ro_version.park.id,
                "<msg1@outbound.swarmhub.invalid>",
                1_700_000_000_000,
            )
            .await
            .is_err()
        );

        {
            let db = history.db().unwrap();
            let rec = account_by_id(&db, "acc_ro").unwrap().unwrap();
            let view = to_account_view(&db, rec).unwrap();
            assert!(!view.can_send);
            assert_eq!(view.scopes, "readonly");
        }

        // Enabling read_send exposes real scopes + can_send and allows approved send.
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE gmail_accounts SET scopes = 'read_send' WHERE id = 'acc_ro'",
                [],
            )
            .unwrap();
        {
            let db = history.db().unwrap();
            let rec = account_by_id(&db, "acc_ro").unwrap().unwrap();
            let view = to_account_view(&db, rec).unwrap();
            assert!(view.can_send);
            assert_eq!(view.scopes, "read_send");
        }
        let reply = send_approved_email_with_api(
            &history,
            &vault,
            &api,
            &ro_version.park.id,
            "<msg1@outbound.swarmhub.invalid>",
            1_700_000_000_000,
        )
        .await
        .unwrap();
        match reply {
            outbound_gmail::SendReply::Response { status: 200, id } => {
                assert_eq!(id.as_deref(), Some("gmail-sent-001"));
            }
            other => panic!("expected 200 Accepted, got {other:?}"),
        }
        let sent = sent_payloads.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let decoded_raw = decode_gmail_base64(sent[0]["raw"].as_str().unwrap()).unwrap();
        assert!(decoded_raw.contains("From: ro@example.com"));
        assert!(decoded_raw.contains("To: bob@example.com"));
        assert!(decoded_raw.contains("Message-ID: <msg1@outbound.swarmhub.invalid>"));

        server.abort();
    }

    #[test]
    fn gmail_session_errors_preserve_spool_guidance_and_other_refusals() {
        let missing = crate::helpers::UNREGISTERED;
        let message = session_error(missing.into());
        assert!(message.contains("Gmail"));
        assert!(message.contains("Relaunch the bot from SwarmHub"));
        assert!(!message.contains(missing));
        assert_eq!(
            session_error(format!("{missing}\nMore guidance")),
            format!("{message}\nMore guidance")
        );
        let denied = "This bot can only read documents and reply.";
        assert_eq!(session_error(denied.into()), denied);
    }

    #[test]
    fn cli_and_mcp_parsing() {
        assert_eq!(
            parse_cli_args(&["search".into(), "from:github".into(), "--limit".into(), "5".into()]).unwrap(),
            Some(Ask::Search {
                query: "from:github".into(),
                account: None,
                limit: Some(5),
            })
        );
        assert_eq!(
            parse_cli_args(&[
                "wait-code".into(),
                "--from".into(),
                "auth@x.com".into(),
                "--match".into(),
                r"\d{6}".into(),
                "--timeout".into(),
                "45".into(),
            ])
            .unwrap(),
            Some(Ask::WaitCode {
                from: Some("auth@x.com".into()),
                account: None,
                since_secs: None,
                pattern: Some(r"\d{6}".into()),
                timeout_secs: Some(45),
                poll_secs: None,
            })
        );
        assert!(
            parse_mcp_call("gmail_search", &json!({"query": "invoice", "limit": 3}))
                .unwrap()
                .is_some()
        );
        assert!(
            parse_mcp_call("gmail_wait_code", &json!({"from": "a@b.com", "timeout_secs": 30}))
                .unwrap()
                .is_some()
        );
        assert_eq!(mcp_definitions().len(), 4);
    }

    #[tokio::test]
    async fn propose_email_non_comms_bot_signed_direct_send_without_comms() {
        const WORKSPACE: &str = "ws-propose-email-direct";

        let _dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&_dir.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault
            .put_connector(
                &history,
                gmail_oauth::OAUTH_CLIENT_VAULT_KEY,
                r#"{"client_id":"cid","client_secret":"csec"}"#.into(),
            )
            .unwrap();
        let sent_payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_capture = sent_payloads.clone();

        let mock_app = Router::new().route(
            "/gmail/v1/users/me/messages/send",
            post(move |Json(body): Json<Value>| {
                let sent_capture = sent_capture.clone();
                async move {
                    sent_capture.lock().unwrap().push(body);
                    Json(json!({ "id": "gmail-reactor-direct-001", "threadId": "t_reactor" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });
        let api = GmailApi {
            api_base: format!("http://{addr}"),
            oauth: OAuthEndpoints {
                auth_url: format!("http://{addr}/auth"),
                token_url: format!("http://{addr}/token"),
                profile_url: format!("http://{addr}/profile"),
                userinfo_url: format!("http://{addr}/userinfo"),
                https_only: false,
            },
        };

        // Connect a Gmail account with send scope and grant it to a non-Comms bot ("Reactor").
        seed_account(
            &history,
            &vault,
            "acc_personal",
            "konrad@example.com",
            "Personal",
            "read_send",
            true,
        );
        seed_grant(&history, "acc_personal", "Reactor", "read_draft");

        let mut db = history.db().unwrap();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        tx.execute(
            "INSERT INTO bots(id, name, agent_name, main, template, instructions, noted_launch, created_ms, updated_ms)
             VALUES ('reactor-id', 'Reactor', 'Reactor', 0, 'claude', '', 'launch-reactor-mail', 1000, 1000)",
            [],
        )
        .unwrap();
        let msg_row: i64 = tx
            .query_row(
                "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,detail,at_ms,launch_key)
                 VALUES ('c1','reactor-id',1,'Reactor','task','sent','draft email','d',1,'launch-reactor-mail') RETURNING id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        tx.execute(
            "INSERT INTO email_drafts(message,launch,recipients,subject,body,fingerprint)
             VALUES(?1,'launch-reactor-mail','supplier@example.com','Frame Order','Please confirm delivery date.',X'01')",
            [msg_row],
        )
        .unwrap();
        // Stage owned directly by Reactor's bot ID (zero Comms involvement).
        let version = outbound::stage_legacy(
            &tx,
            msg_row,
            "reactor-id",
            0,
            Payload::Email(Email {
                sender: "konrad@example.com".into(),
                to: vec!["supplier@example.com".into()],
                cc: vec![],
                bcc: vec![],
                subject: "Frame Order".into(),
                in_reply_to: None,
                thread_id: None,
                body: "Please confirm delivery date.".into(),
            }),
        )
        .unwrap();
        let fp_dir = tempfile::tempdir().unwrap();
        let fixture = crate::fleet_policy::tests::Fixture::new(fp_dir.path(), WORKSPACE, false);
        let signed = fixture.sign_decision(envelope(
            WORKSPACE,
            Principal::Operator,
            Purpose::AuthorizeOutbound,
            Target::Park {
                park: ParkPin {
                    id: version.park.id.clone(),
                    revision: format!("{}-{}", version.draft_id, version.version),
                    manifest_digest: version.park.manifest_digest.clone(),
                },
                policy: policy(1, vec![]).reference().unwrap(),
            },
            "nonce-reactor-direct-1",
        ));
        let signed_json = serde_json::to_string(&signed).unwrap();
        tx.execute(
            "INSERT INTO outbound_approvals(park_id,workspace,nonce,signed,recorded_ms)
             VALUES(?1,?2,?3,?4,?5)",
            params![version.park.id, WORKSPACE, "nonce-reactor-direct-1", signed_json, now()],
        )
        .unwrap();
        tx.commit().unwrap();
        drop(db);

        let reply = send_approved_email_with_api(
            &history,
            &vault,
            &api,
            &version.park.id,
            "<reactor-direct@outbound.swarmhub.invalid>",
            1_700_000_000_000,
        )
        .await
        .unwrap();
        match reply {
            outbound_gmail::SendReply::Response { status: 200, id } => {
                assert_eq!(id.as_deref(), Some("gmail-reactor-direct-001"));
            }
            other => panic!("expected 200 Accepted, got {other:?}"),
        }
        let sent = sent_payloads.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let decoded_raw = decode_gmail_base64(sent[0]["raw"].as_str().unwrap()).unwrap();
        assert!(decoded_raw.contains("From: konrad@example.com"));
        assert!(decoded_raw.contains("To: supplier@example.com"));
        assert!(decoded_raw.contains("Frame Order") || decoded_raw.contains("=?UTF-8?B?"));
        server.abort();
    }

    #[tokio::test]
    async fn update_grants_route_preserves_read_draft_and_account_view_exposes_can_send() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_account(&history, &vault, "acc_send", "send@example.com", "Send", "read_send", true);

        let mut w = crate::steer_turn_tests::test_workspace(temp.path().join("core.sock"), history);
        w.vault = Some(vault);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        w.port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{}", w.port);
        let token = w.token.clone();
        let app = crate::workspace_router(w);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let put_bytes = http
            .put(format!("{base}/api/integrations/gmail/accounts/acc_send/grants"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({ "bot_name": "Chief", "access": "read_draft" }).to_string())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let put_res: Value = serde_json::from_slice(&put_bytes).unwrap();
        assert_eq!(put_res["grants"][0]["bot_name"], "Chief");
        assert_eq!(put_res["grants"][0]["access"], "read_draft");

        let list_bytes = http
            .get(format!("{base}/api/integrations/gmail/accounts"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let list_res: Value = serde_json::from_slice(&list_bytes).unwrap();
        let account = &list_res["accounts"][0];
        assert_eq!(account["id"], "acc_send");
        assert_eq!(account["scopes"], "read_send");
        assert_eq!(account["can_send"], true);
        assert_eq!(account["grants"][0]["access"], "read_draft");

        server.abort();
    }

    #[allow(dead_code)]
    fn _ensure_parks_import_used() -> Option<parks::State> {
        None
    }

    #[test]
    fn set_bot_grant_rejects_ambiguous_account_match() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Shop"]);
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO gmail_accounts(id,email,label,scopes,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('one@example.com','two@example.com','Gmail 1','readonly',1,'km1',100,100),
                   ('gm2','one@example.com','Gmail 2','readonly',1,'km2',200,200)",
            [],
        )
        .unwrap();
        let err = set_bot_grant(&db, "Shop", "read", Some("one@example.com"), 300)
            .unwrap()
            .unwrap_err();
        assert!(err.contains("Multiple Gmail accounts match"), "{err}");
        assert!(err.contains("exact account id"), "{err}");
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM gmail_bot_grants", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}
