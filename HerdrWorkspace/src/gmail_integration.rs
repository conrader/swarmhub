//! Native Gmail integration: management API, Gmail REST client, MIME/plain-text extraction,
//! fast OTP `wait_code`, strict per-bot grants, MCP tools, CLI subcommand, and approved email send.

use crate::{
    ApiError, Workspace, bots,
    core::Failure,
    gmail_oauth::{self, OAuthEndpoints},
    helpers::{Action, cli as road},
    history::{History, StoreError, now},
    outbound::{self, Payload, gmail as outbound_gmail},
    triggers,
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
use std::collections::HashSet;
use std::time::{Duration, Instant};

const GMAIL_API_BASE: &str = "https://gmail.googleapis.com";
const GMAIL_POLL_INTERVAL: Duration = Duration::from_secs(60);
const GMAIL_HISTORY_PAGE_SIZE: usize = 100;
const GMAIL_MAX_HISTORY_PAGES_PER_TICK: usize = 5;
const GMAIL_MAX_EMPTY_HISTORY_PAGES_PER_TICK: usize = 50;
const GMAIL_MAX_MESSAGES_PER_TICK: usize = 50;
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
const MAX_DIRECT_SENDS_PER_HOUR: i64 = 20;
const DIRECT_SEND_RATE_WINDOW_MS: i64 = 3_600_000;
const DIRECT_SEND_DEDUP_BUCKET_MS: i64 = 3_600_000;
const MAX_DRAFTS_PER_DAY: i64 = 100;
const DRAFT_RATE_WINDOW_MS: i64 = 86_400_000;
const MAX_DIRECT_BODY_BYTES: usize = 24 * 1024;

pub(crate) const CLI_USAGE: &str = "Gmail (accounts granted to your bot in Integrations):
  swarmhub-herdr gmail search QUERY [--account ACCOUNT] [--limit N]
  swarmhub-herdr gmail read MESSAGE_ID [--account ACCOUNT]
  swarmhub-herdr gmail thread THREAD_ID [--account ACCOUNT]
  swarmhub-herdr gmail wait-code [--from SENDER] [--account ACCOUNT] [--since SECS] [--match REGEX] [--timeout SECS] [--poll SECS]
  swarmhub-herdr gmail draft --to ADDR[,ADDR] [--subject TEXT] --body TEXT [--cc ADDR] [--bcc ADDR] [--in-reply-to MSG_ID] [--thread-id ID] [--account ACCOUNT]
  swarmhub-herdr gmail send --to ADDR[,ADDR] --subject TEXT --body TEXT [--cc ADDR] [--bcc ADDR] [--in-reply-to MSG_ID] [--thread-id ID] [--account ACCOUNT] [--idempotency-key KEY]";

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
    Send {
        to: String,
        subject: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cc: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bcc: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        in_reply_to: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    Draft {
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<String>,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cc: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bcc: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        in_reply_to: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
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
    pub can_draft: bool,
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DraftCreated {
    pub draft_id: String,
    pub message_id: String,
    pub thread_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThreadReplyContext {
    pub last_message_id: Option<String>,
    pub subject: Option<String>,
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

pub(crate) fn valid_gmail_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GrantAccess {
    None,
    Read,
    DraftOnly,
    SendOnly,
    ReadDraft,
    ReadSend,
}

impl GrantAccess {
    pub(crate) fn parse(access: &str) -> Option<Self> {
        match access {
            "none" => Some(Self::None),
            "read" => Some(Self::Read),
            "draft_only" => Some(Self::DraftOnly),
            "send_only" => Some(Self::SendOnly),
            "read_draft" => Some(Self::ReadDraft),
            "read_send" => Some(Self::ReadSend),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Read => "read",
            Self::DraftOnly => "draft_only",
            Self::SendOnly => "send_only",
            Self::ReadDraft => "read_draft",
            Self::ReadSend => "read_send",
        }
    }

    pub(crate) fn can_read(self) -> bool {
        matches!(self, Self::Read | Self::ReadDraft | Self::ReadSend)
    }

    pub(crate) fn can_draft(self) -> bool {
        matches!(
            self,
            Self::DraftOnly | Self::SendOnly | Self::ReadDraft | Self::ReadSend
        )
    }

    pub(crate) fn can_send_direct(self) -> bool {
        matches!(self, Self::SendOnly | Self::ReadSend)
    }
}

fn valid_access(access: &str) -> bool {
    GrantAccess::parse(access).is_some()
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
    let can_draft = gmail_oauth::scopes_allow_draft(&rec.scopes);
    Ok(AccountView {
        id: rec.id,
        email: rec.email,
        label: rec.label,
        scopes: rec.scopes,
        can_send,
        can_draft,
        enabled: rec.enabled,
        last_history_id: rec.last_history_id,
        last_sync_ms: rec.last_sync_ms,
        last_error: rec.last_error,
        created_ms: rec.created_ms,
        updated_ms: rec.updated_ms,
        grants,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SendableAccount {
    pub id: String,
    pub email: String,
    pub label: String,
    /// The account may send (`gmail.send`).
    pub can_send: bool,
    /// The account may save drafts (`gmail.compose`).
    pub can_draft: bool,
}

/// What the person does with an email card. Each action needs its own Gmail permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PersonAction {
    Send,
    SaveDraft,
}

impl PersonAction {
    fn allowed(self, scopes: &str) -> bool {
        match self {
            Self::Send => gmail_oauth::scopes_allow_send(scopes),
            Self::SaveDraft => gmail_oauth::scopes_allow_draft(scopes),
        }
    }

    /// Why the account the person chose cannot do this.
    fn refusal(self, scopes: &str) -> &'static str {
        match self {
            Self::Send if gmail_oauth::scopes_allow_draft(scopes) => {
                "The selected Gmail account can save drafts but not send. Reconnect it with send permission enabled."
            }
            Self::Send => {
                "The selected Gmail account is read-only. Reconnect it with send permission enabled."
            }
            Self::SaveDraft => {
                "The selected Gmail account cannot save drafts. Reconnect Gmail in Integrations to allow drafts."
            }
        }
    }

    fn unavailable(self) -> &'static str {
        match self {
            Self::Send => "No connected Gmail account with send permission is available.",
            Self::SaveDraft => "No connected Gmail account with draft permission is available.",
        }
    }
}

/// An email card can use the account: the person can send from it, save a draft in it, or both.
fn card_scopes(scopes: &str) -> bool {
    gmail_oauth::scopes_allow_send(scopes) || gmail_oauth::scopes_allow_draft(scopes)
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedSendAccount {
    pub id: String,
    pub email: String,
    pub vault_token_key: String,
}

#[derive(Debug)]
pub(crate) enum PersonSendAccountError {
    BadRequest(&'static str),
    Conflict(&'static str),
    Store(StoreError),
}

/// The enabled accounts an email card can offer, each with what it may do.
pub(crate) fn list_sendable_accounts(db: &Connection) -> Result<Vec<SendableAccount>, StoreError> {
    let mut stmt = db.prepare(
        "SELECT id, email, label, scopes
         FROM gmail_accounts
         WHERE enabled = 1
         ORDER BY created_ms ASC, email COLLATE NOCASE",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(id, email, label, scopes)| SendableAccount {
            id,
            email,
            label,
            can_send: gmail_oauth::scopes_allow_send(&scopes),
            can_draft: gmail_oauth::scopes_allow_draft(&scopes),
        })
        .filter(|acc| acc.can_send || acc.can_draft)
        .collect())
}

fn bot_sendable_grant_tiers(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
) -> Result<std::collections::HashMap<String, u8>, StoreError> {
    let grants = bot_enabled_grants(db, bot_name, bot_id)?;
    let mut tiers = std::collections::HashMap::new();
    for (acc, access) in grants {
        if !card_scopes(&acc.scopes) {
            continue;
        }
        let tier = if access.can_send_direct() {
            1u8
        } else if access.can_draft() {
            2u8
        } else {
            continue;
        };
        tiers
            .entry(acc.id)
            .and_modify(|existing: &mut u8| {
                if tier < *existing {
                    *existing = tier;
                }
            })
            .or_insert(tier);
    }
    Ok(tiers)
}

/// Orders all enabled sendable Gmail accounts for a specific email draft while computing
/// the preferred/default From account:
///   1. Explicit `requested_from` persisted on the draft (if sendable)
///   2. Bot's send/draft-granted sendable account (preferring `send_only`/`read_send`, then `draft_only`/`read_draft`)
///   3. Comms `comms_preferred_from` (if sendable)
///
/// All enabled sendable accounts remain in the returned list so the person can still override.
pub(crate) fn list_sendable_accounts_for_draft(
    db: &Connection,
    requested_from: Option<&str>,
    bot: Option<(&str, Option<&str>)>,
    comms_preferred_from: Option<&str>,
) -> Result<(Vec<SendableAccount>, Option<SendableAccount>), StoreError> {
    let mut accounts = list_sendable_accounts(db)?;
    if accounts.is_empty() {
        return Ok((accounts, None));
    }

    let req = requested_from.map(str::trim).filter(|s| !s.is_empty());
    let comms = comms_preferred_from.map(str::trim).filter(|s| !s.is_empty());
    let bot_tiers = match bot {
        Some((bot_name, bot_id)) => bot_sendable_grant_tiers(db, bot_name, bot_id)?,
        None => std::collections::HashMap::new(),
    };

    let req_match = req.and_then(|r| {
        accounts
            .iter()
            .find(|acc| acc.id == r || acc.email.eq_ignore_ascii_case(r))
            .cloned()
    });
    let bot_match = if bot_tiers.is_empty() {
        None
    } else {
        // Between equal grants, an account that can also send comes first.
        let mut best: Option<((u8, bool), SendableAccount)> = None;
        for acc in &accounts {
            if let Some(&tier) = bot_tiers.get(&acc.id) {
                let rank = (tier, !acc.can_send);
                if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
                    best = Some((rank, acc.clone()));
                }
            }
        }
        best.map(|(_, acc)| acc)
    };
    let comms_match = comms.and_then(|c| {
        accounts
            .iter()
            .find(|acc| acc.email.eq_ignore_ascii_case(c))
            .cloned()
    });

    let preferred = req_match.clone().or(bot_match).or(comms_match.clone());

    accounts.sort_by_key(|acc| {
        if req_match.as_ref().is_some_and(|m| m.id == acc.id) {
            0u8
        } else if let Some(&tier) = bot_tiers.get(&acc.id) {
            tier // 1 for send_only/read_send, 2 for draft_only/read_draft
        } else if comms_match.as_ref().is_some_and(|m| m.id == acc.id) {
            3u8
        } else {
            4u8
        }
    });

    Ok((accounts, preferred))
}

/// The account an action on an email card uses: the one the person chose, else the draft's own From, else the
/// bot's granted account, else the Comms sender, else the only account that allows the action.
pub(crate) fn resolve_person_account(
    db: &Connection,
    action: PersonAction,
    requested: Option<&str>,
    draft_from: Option<&str>,
    bot: Option<(&str, Option<&str>)>,
    comms_preferred_from: Option<&str>,
) -> Result<ResolvedSendAccount, PersonSendAccountError> {
    let mut stmt = db
        .prepare(
            "SELECT id, email, label, scopes, enabled, vault_token_key, last_history_id, last_sync_ms, last_error, created_ms, updated_ms
             FROM gmail_accounts
             ORDER BY created_ms ASC, email COLLATE NOCASE",
        )
        .map_err(|e| PersonSendAccountError::Store(StoreError::from(e)))?;
    let all = stmt
        .query_map([], read_account_row)
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|e| PersonSendAccountError::Store(StoreError::from(e)))?;

    let to_resolved = |acc: AccountRecord| ResolvedSendAccount {
        id: acc.id,
        email: acc.email,
        vault_token_key: acc.vault_token_key,
    };

    let resolve_explicit = |spec: &str, accounts: &[AccountRecord]| -> Result<ResolvedSendAccount, PersonSendAccountError> {
        if spec.len() > 254 || spec.chars().any(crate::email_drafts::control) {
            return Err(PersonSendAccountError::BadRequest(
                "Invalid Gmail account identifier.",
            ));
        }
        let Some(matched) = accounts
            .iter()
            .find(|acc| acc.id == spec || acc.email.eq_ignore_ascii_case(spec))
            .cloned()
        else {
            return Err(PersonSendAccountError::BadRequest(
                "The selected Gmail account was not found.",
            ));
        };
        if !matched.enabled {
            return Err(PersonSendAccountError::Conflict(
                "The selected Gmail account is disabled.",
            ));
        }
        if !action.allowed(&matched.scopes) {
            return Err(PersonSendAccountError::Conflict(action.refusal(&matched.scopes)));
        }
        Ok(to_resolved(matched))
    };

    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return resolve_explicit(req, &all);
    }

    if let Some(from) = draft_from.map(str::trim).filter(|s| !s.is_empty()) {
        return resolve_explicit(from, &all);
    }

    let sendable: Vec<AccountRecord> = all
        .into_iter()
        .filter(|acc| acc.enabled && action.allowed(&acc.scopes))
        .collect();

    if let Some((bot_name, bot_id)) = bot {
        let tiers = bot_sendable_grant_tiers(db, bot_name, bot_id)
            .map_err(PersonSendAccountError::Store)?;
        // `min_by_key` keeps the first of equal tiers, so the oldest account wins.
        if let Some(matched) = sendable
            .iter()
            .filter(|acc| tiers.contains_key(&acc.id))
            .min_by_key(|acc| tiers[&acc.id])
            .cloned()
        {
            return Ok(to_resolved(matched));
        }
    }

    if let Some(from) = comms_preferred_from.map(str::trim).filter(|s| !s.is_empty())
        && let Some(matched) = sendable
            .iter()
            .find(|acc| acc.email.eq_ignore_ascii_case(from))
            .cloned()
    {
        return Ok(to_resolved(matched));
    }

    match sendable.len() {
        0 => Err(PersonSendAccountError::Conflict(action.unavailable())),
        1 => Ok(to_resolved(sendable.into_iter().next().unwrap())),
        _ => Err(PersonSendAccountError::BadRequest(
            "Multiple Gmail accounts are connected. Specify account_id to choose the From account.",
        )),
    }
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

fn bot_enabled_grants(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
) -> Result<Vec<(AccountRecord, GrantAccess)>, rusqlite::Error> {
    let mut stmt = db.prepare(
        "SELECT a.id, a.email, a.label, a.scopes, a.enabled, a.vault_token_key,
                a.last_history_id, a.last_sync_ms, a.last_error, a.created_ms, a.updated_ms,
                g.access
         FROM gmail_accounts a
         JOIN gmail_bot_grants g ON g.account_id = a.id
         WHERE a.enabled = 1
           AND (lower(g.bot_name) = lower(?1) OR (?2 IS NOT NULL AND lower(g.bot_name) = lower(?2)))
         ORDER BY a.created_ms ASC, a.email COLLATE NOCASE",
    )?;
    let rows = stmt
        .query_map(params![bot_name, bot_id], |row| {
            let account = read_account_row(row)?;
            let raw_access: String = row.get(11)?;
            Ok((account, raw_access))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for (account, raw_access) in rows {
        if let Some(access) = GrantAccess::parse(&raw_access) {
            out.push((account, access));
        }
    }
    Ok(out)
}

fn account_matches_requested(acc: &AccountRecord, req: &str) -> bool {
    acc.id == req
        || acc.email.eq_ignore_ascii_case(req)
        || (!acc.label.is_empty() && acc.label.eq_ignore_ascii_case(req))
}

fn resolve_granted_account(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
    requested: Option<&str>,
) -> Result<AccountRecord, String> {
    let all_grants = bot_enabled_grants(db, bot_name, bot_id)
        .map_err(|_| "Could not check Gmail permissions.".to_owned())?;
    let readable: Vec<AccountRecord> = all_grants
        .iter()
        .filter(|(_, access)| access.can_read())
        .map(|(acc, _)| acc.clone())
        .collect();
    let non_read_send_tier = all_grants
        .iter()
        .find(|(_, access)| matches!(access, GrantAccess::DraftOnly | GrantAccess::SendOnly))
        .map(|(_, access)| *access);

    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(matched) = readable
            .into_iter()
            .find(|acc| account_matches_requested(acc, req))
        {
            return Ok(matched);
        }
        if let Some((_, access)) = all_grants.iter().find(|(acc, access)| {
            matches!(access, GrantAccess::DraftOnly | GrantAccess::SendOnly)
                && account_matches_requested(acc, req)
        }) {
            return Err(format!(
                "Gmail read access denied for bot `{bot_name}` on account `{req}`: grant is `{}` (cannot read or search Gmail).",
                access.as_str()
            ));
        }
        return Err(format!(
            "Gmail access denied: account `{req}` is not connected, is disabled, or is not granted to `{bot_name}`."
        ));
    }

    if readable.is_empty() {
        if let Some(access) = non_read_send_tier {
            return Err(format!(
                "Gmail read access denied for bot `{bot_name}`: grant is `{}` (cannot read or search Gmail).",
                access.as_str()
            ));
        }
        return Err(format!(
            "Gmail access denied for bot `{bot_name}`. Ask the operator to enable a Gmail account and grant access in Integrations."
        ));
    }

    if readable.len() == 1 {
        return Ok(readable.into_iter().next().unwrap());
    }

    let names: Vec<String> = readable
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum DirectSendError {
    Forbidden(String),
    RateLimited(String),
    InvalidInput(String),
    Conflict(String),
    Upstream(String),
    Internal(String),
}

impl DirectSendError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::InvalidInput(_) => StatusCode::BAD_REQUEST,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Upstream(_) => StatusCode::BAD_GATEWAY,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_code(&self) -> &'static str {
        match self {
            Self::Forbidden(_) => "gmail_send_denied",
            Self::RateLimited(_) => "gmail_send_rate_limited",
            Self::InvalidInput(_) => "invalid_input",
            Self::Conflict(_) => "gmail_send_in_progress",
            Self::Upstream(_) => "gmail_upstream_error",
            Self::Internal(_) => "gmail_internal_error",
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::Forbidden(m)
            | Self::RateLimited(m)
            | Self::InvalidInput(m)
            | Self::Conflict(m)
            | Self::Upstream(m)
            | Self::Internal(m) => m,
        }
    }

    fn into_response(self) -> axum::response::Response {
        let status = self.status_code();
        let code = self.error_code();
        let detail = self.into_message();
        (status, Json(json!({ "error": code, "detail": detail }))).into_response()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BotAccountAction {
    DirectSend,
    NativeDraft,
}

fn resolve_bot_action_account(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
    requested: Option<&str>,
    action: BotAccountAction,
) -> Result<(AccountRecord, GrantAccess), DirectSendError> {
    let all_grants = bot_enabled_grants(db, bot_name, bot_id)
        .map_err(|_| DirectSendError::Internal("Could not check Gmail permissions.".to_owned()))?;
    let (label, required_desc, eligible): (&str, &str, Vec<(AccountRecord, GrantAccess)>) =
        match action {
            BotAccountAction::DirectSend => (
                "Gmail direct send",
                "`send_only` or `read_send`",
                all_grants
                    .iter()
                    .filter(|(_, access)| access.can_send_direct())
                    .cloned()
                    .collect(),
            ),
            BotAccountAction::NativeDraft => (
                "Gmail draft",
                "`draft_only`, `send_only`, `read_draft`, or `read_send`",
                all_grants
                    .iter()
                    .filter(|(_, access)| access.can_draft())
                    .cloned()
                    .collect(),
            ),
        };

    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(matched) = eligible
            .into_iter()
            .find(|(acc, _)| account_matches_requested(acc, req))
        {
            Ok(matched)
        } else if let Some((_, access)) = all_grants
            .iter()
            .find(|(acc, _)| account_matches_requested(acc, req))
        {
            Err(DirectSendError::Forbidden(format!(
                "{label} denied for bot `{bot_name}` on account `{req}`: grant is `{}` (requires {required_desc} in Integrations).",
                access.as_str()
            )))
        } else {
            Err(DirectSendError::Forbidden(format!(
                "{label} denied: account `{req}` is not connected, is disabled, or is not granted {required_desc} to `{bot_name}`."
            )))
        }
    } else if eligible.is_empty() {
        if let Some((_, access)) = all_grants.first() {
            return Err(DirectSendError::Forbidden(format!(
                "{label} denied for bot `{bot_name}`: grant is `{}` (requires {required_desc} in Integrations).",
                access.as_str()
            )));
        }
        Err(DirectSendError::Forbidden(format!(
            "{label} denied for bot `{bot_name}`. Ask the operator to grant {required_desc} in Integrations."
        )))
    } else if eligible.len() == 1 {
        Ok(eligible.into_iter().next().unwrap())
    } else {
        let names: Vec<String> = eligible
            .iter()
            .map(|(a, _)| {
                if a.label.is_empty() {
                    a.email.clone()
                } else {
                    format!("{} ({})", a.email, a.label)
                }
            })
            .collect();
        Err(DirectSendError::InvalidInput(format!(
            "Multiple Gmail accounts grant {label} to `{bot_name}`: {}. Specify `account`.",
            names.join(", ")
        )))
    }
}

fn resolve_direct_send_account(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
    requested: Option<&str>,
) -> Result<AccountRecord, DirectSendError> {
    let (selected, _) =
        resolve_bot_action_account(db, bot_name, bot_id, requested, BotAccountAction::DirectSend)?;

    if !gmail_oauth::scopes_allow_send(&selected.scopes) {
        return Err(DirectSendError::Forbidden(format!(
            "Gmail direct send denied on `{}`: this Gmail account is read-only (missing gmail.send OAuth scope). Reconnect with send scope enabled.",
            selected.email
        )));
    }
    Ok(selected)
}

fn resolve_draft_account(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
    requested: Option<&str>,
) -> Result<(AccountRecord, GrantAccess), DirectSendError> {
    let (selected, access) =
        resolve_bot_action_account(db, bot_name, bot_id, requested, BotAccountAction::NativeDraft)?;
    if !gmail_oauth::scopes_allow_draft(&selected.scopes) {
        return Err(DirectSendError::Forbidden(
            "Reconnect Gmail in Integrations to allow drafts.".to_owned(),
        ));
    }
    Ok((selected, access))
}

pub(crate) fn has_enabled_gmail_accounts(db: &Connection) -> Result<bool, rusqlite::Error> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM gmail_accounts WHERE enabled = 1)",
        [],
        |row| row.get(0),
    )
}

pub(crate) fn ensure_bot_can_propose_email(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
) -> Result<(), String> {
    let has_accounts = has_enabled_gmail_accounts(db)
        .map_err(|_| "Could not check Gmail permissions.".to_owned())?;
    if !has_accounts {
        return Ok(());
    }
    let grants = bot_enabled_grants(db, bot_name, bot_id)
        .map_err(|_| "Could not check Gmail permissions.".to_owned())?;
    if grants.iter().any(|(_, access)| access.can_draft()) {
        return Ok(());
    }
    if grants.iter().any(|(_, access)| *access == GrantAccess::Read) {
        return Err(format!(
            "Gmail draft permission denied for bot `{bot_name}`: grant is `read` (requires `draft_only`, `send_only`, `read_draft`, or `read_send` in Integrations to propose emails)."
        ));
    }
    Err(format!(
        "Gmail draft permission denied for bot `{bot_name}`: ask the operator to grant `draft_only`, `send_only`, `read_draft`, or `read_send` access in Integrations."
    ))
}

fn validate_propose_sender_spec(label: &str, raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.len() > 254 || raw.chars().any(crate::email_drafts::control) {
        return Err(format!(
            "Invalid `{label}` sender in email draft: must be plain text up to 254 bytes without control characters."
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(trimmed.to_owned()))
}

/// Validates and resolves optional explicit `from` / `account` fields on `propose-email`.
///
/// - When enabled Gmail accounts exist:
///   - For registered bots (`bot = Some((name, id))`), verifies the bot holds a draft-capable
///     grant (`draft_only`, `send_only`, `read_draft`, or `read_send`) and that any explicitly
///     requested account is enabled, can send or save drafts, and is granted to the bot.
///   - For non-bot sessions (`bot = None`), validates any explicitly requested account against
///     enabled Gmail accounts that can send or save drafts.
///   - Returns `Ok(Some(canonical_email))` when an explicit sender was specified, or `Ok(None)`
///     when omitted (so downstream read/pending/send will prioritize the bot's granted default).
/// - When no enabled Gmail accounts exist (legacy/no-Gmail setups):
///   - Rejects conflicting `from` and `account` values and preserves the trimmed sender string.
pub(crate) fn resolve_propose_email_sender(
    db: &Connection,
    bot: Option<(&str, Option<&str>)>,
    requested_from: Option<&str>,
    requested_account: Option<&str>,
) -> Result<Option<String>, String> {
    let req_from = validate_propose_sender_spec("from", requested_from)?;
    let req_account = validate_propose_sender_spec("account", requested_account)?;

    let has_accounts = has_enabled_gmail_accounts(db)
        .map_err(|_| "Could not check Gmail permissions.".to_owned())?;
    if !has_accounts {
        if let (Some(f), Some(a)) = (&req_from, &req_account)
            && !f.eq_ignore_ascii_case(a)
        {
            return Err("Conflicting `from` and `account` values in email draft.".to_owned());
        }
        return Ok(req_from.or(req_account));
    }

    if req_from.is_none() && req_account.is_none() {
        if let Some((bot_name, bot_id)) = bot {
            ensure_bot_can_propose_email(db, bot_name, bot_id)?;
        }
        return Ok(None);
    }

    if let Some((bot_name, bot_id)) = bot {
        let grants = bot_enabled_grants(db, bot_name, bot_id)
            .map_err(|_| "Could not check Gmail permissions.".to_owned())?;
        let resolve_one = |spec: &str| -> Result<AccountRecord, String> {
            let matching: Vec<&(AccountRecord, GrantAccess)> = grants
                .iter()
                .filter(|(acc, _)| acc.id == spec || acc.email.eq_ignore_ascii_case(spec))
                .collect();
            if matching.is_empty() {
                return Err(format!(
                    "Gmail draft permission denied: account `{spec}` is not connected, is disabled, or is not granted to `{bot_name}`."
                ));
            }
            if let Some((acc, _)) = matching.iter().find(|(_, access)| access.can_draft()) {
                if !card_scopes(&acc.scopes) {
                    return Err(format!(
                        "Gmail draft account `{}` is read-only (missing gmail.send OAuth scope). Reconnect it with send permission enabled.",
                        acc.email
                    ));
                }
                return Ok(acc.clone());
            }
            let access = matching[0].1;
            Err(format!(
                "Gmail draft permission denied for bot `{bot_name}` on account `{spec}`: grant is `{}` (requires `draft_only`, `send_only`, `read_draft`, or `read_send` in Integrations).",
                access.as_str()
            ))
        };

        let resolved = match (&req_from, &req_account) {
            (Some(f), Some(a)) => {
                let acc_f = resolve_one(f)?;
                let acc_a = resolve_one(a)?;
                if acc_f.id != acc_a.id {
                    return Err(
                        "Conflicting `from` and `account` values in email draft.".to_owned(),
                    );
                }
                acc_f
            }
            (Some(spec), None) | (None, Some(spec)) => resolve_one(spec)?,
            (None, None) => unreachable!(),
        };
        return Ok(Some(resolved.email));
    }

    // Non-bot session with enabled Gmail accounts: validate against enabled sendable accounts.
    let mut stmt = db
        .prepare(
            "SELECT id, email, label, scopes, enabled, vault_token_key, last_history_id, last_sync_ms, last_error, created_ms, updated_ms
             FROM gmail_accounts
             ORDER BY created_ms ASC, email COLLATE NOCASE",
        )
        .map_err(|_| "Could not check Gmail accounts.".to_owned())?;
    let all = stmt
        .query_map([], read_account_row)
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|_| "Could not check Gmail accounts.".to_owned())?;

    let resolve_one = |spec: &str| -> Result<AccountRecord, String> {
        let Some(acc) = all
            .iter()
            .find(|acc| acc.id == spec || acc.email.eq_ignore_ascii_case(spec))
            .cloned()
        else {
            return Err(format!("The requested Gmail account `{spec}` was not found."));
        };
        if !acc.enabled {
            return Err(format!("The requested Gmail account `{}` is disabled.", acc.email));
        }
        if !card_scopes(&acc.scopes) {
            return Err(format!(
                "Gmail draft account `{}` is read-only (missing gmail.send OAuth scope). Reconnect it with send permission enabled.",
                acc.email
            ));
        }
        Ok(acc)
    };

    let resolved = match (&req_from, &req_account) {
        (Some(f), Some(a)) => {
            let acc_f = resolve_one(f)?;
            let acc_a = resolve_one(a)?;
            if acc_f.id != acc_a.id {
                return Err("Conflicting `from` and `account` values in email draft.".to_owned());
            }
            acc_f
        }
        (Some(spec), None) | (None, Some(spec)) => resolve_one(spec)?,
        (None, None) => unreachable!(),
    };
    Ok(Some(resolved.email))
}

fn bot_can_draft_account(
    db: &Connection,
    account_id: &str,
    bot_name: &str,
    bot_id: &str,
) -> Result<bool, rusqlite::Error> {
    let mut stmt = db.prepare(
        "SELECT access FROM gmail_bot_grants
         WHERE account_id = ?1
           AND (lower(bot_name) = lower(?2) OR lower(bot_name) = lower(?3))",
    )?;
    let rows = stmt
        .query_map(params![account_id, bot_name, bot_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|raw| GrantAccess::parse(&raw))
        .any(GrantAccess::can_draft))
}

pub(crate) fn gmail_mcp_caps_for_launch(db: &Connection, launch: &str) -> (bool, bool, bool) {
    match bots::of_launch(db, launch) {
        Ok(bots::Who::Bot(bot)) => {
            let Ok(grants) = bot_enabled_grants(db, &bot.name, Some(&bot.id)) else {
                return (false, false, false);
            };
            let can_read = grants.iter().any(|(_, access)| access.can_read());
            let can_draft = grants
                .iter()
                .any(|(acc, access)| access.can_draft() && card_scopes(&acc.scopes));
            let can_send = grants
                .iter()
                .any(|(acc, access)| access.can_send_direct() && gmail_oauth::scopes_allow_send(&acc.scopes));
            (can_read, can_draft, can_send)
        }
        Ok(bots::Who::Helper) | Ok(bots::Who::Nobody) | Err(_) => (false, false, false),
    }
}

pub(crate) fn prompt_hint_for_bot(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
    cmd: &str,
) -> Result<Option<String>, rusqlite::Error> {
    let grants = bot_enabled_grants(db, bot_name, bot_id)?;
    let format_acc = |a: &AccountRecord| {
        if a.label.is_empty() {
            a.email.clone()
        } else {
            format!("{} ({})", a.email, a.label)
        }
    };
    let read_accounts: Vec<String> = grants
        .iter()
        .filter(|(_, access)| access.can_read())
        .map(|(a, _)| format_acc(a))
        .collect();
    let direct_send_accounts: Vec<String> = grants
        .iter()
        .filter(|(a, access)| access.can_send_direct() && gmail_oauth::scopes_allow_send(&a.scopes))
        .map(|(a, _)| format_acc(a))
        .collect();
    let draft_accounts: Vec<String> = grants
        .iter()
        .filter(|(_, access)| access.can_draft())
        .map(|(a, _)| format_acc(a))
        .collect();
    if read_accounts.is_empty() && draft_accounts.is_empty() && direct_send_accounts.is_empty() {
        return Ok(None);
    }
    let mut parts = Vec::new();
    if !read_accounts.is_empty() {
        parts.push(format!(
            "read/search ({}) via `gmail_search`/`gmail_read`/`gmail_thread`/`gmail_wait_code`",
            read_accounts.join(", ")
        ));
    }
    if !direct_send_accounts.is_empty() {
        parts.push(format!(
            "send directly ({}) via `gmail_send` or `{cmd} gmail send` (rate-limited, deduplicated, audited)",
            direct_send_accounts.join(", ")
        ));
    }
    if !draft_accounts.is_empty() {
        parts.push(format!(
            "propose or draft any email for the person ({}) via `gmail_draft` (or `{cmd} gmail draft`, `{cmd} propose-email < draft.json`: all make the same Email card, where the person chooses Save as draft in Gmail or Send)",
            draft_accounts.join(", ")
        ));
    }
    let mut hint = format!("- Gmail: {}.", parts.join("; "));
    if read_accounts.is_empty() {
        hint.push_str(" You cannot read or search Gmail.");
    }
    if direct_send_accounts.is_empty() && draft_accounts.is_empty() {
        hint.push_str(" You cannot send or propose outgoing emails.");
    } else if direct_send_accounts.is_empty() {
        hint.push_str(" Direct autonomous send is disabled; emails require human click approval.");
    }
    if !draft_accounts.is_empty() {
        hint.push_str(" Never write an email as a fenced `draft` block: it is only a preview, without Send or Save.");
    }
    Ok(Some(hint))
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

#[derive(Serialize)]
struct CreateDraftRequest<'a> {
    message: &'a outbound_gmail::Message,
}

#[derive(Deserialize)]
struct CreateDraftApiResponse {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    message: Option<DraftMessageApiResponse>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DraftMessageApiResponse {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryListResponse {
    #[serde(default)]
    history: Vec<HistoryRecord>,
    #[serde(default)]
    next_page_token: Option<String>,
    #[serde(default)]
    history_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryRecord {
    #[serde(default)]
    id: String,
    #[serde(default)]
    messages_added: Vec<HistoryMessageAdded>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryMessageAdded {
    message: HistoryMessageRef,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryMessageRef {
    #[serde(default)]
    id: String,
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    label_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInboundMessage {
    id: String,
    #[serde(default)]
    thread_id: String,
    #[serde(default)]
    label_ids: Vec<String>,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    internal_date: Option<String>,
    #[serde(default)]
    payload: Option<RawPart>,
}

#[derive(Clone, Debug)]
struct InboundMessageMetadata {
    id: String,
    thread_id: String,
    from: String,
    to: String,
    subject: String,
    date: String,
    snippet: String,
    label_ids: Vec<String>,
    received_at_ms: i64,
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

    pub(crate) async fn thread_reply_context(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        thread_id: &str,
    ) -> Result<ThreadReplyContext, ApiError> {
        if !valid_gmail_id(thread_id) {
            return Err(Failure::Input("Invalid Gmail thread ID.").into());
        }
        let url = format!(
            "{}/gmail/v1/users/me/threads/{thread_id}?format=metadata&metadataHeaders=Message-ID&metadataHeaders=Subject",
            self.api_base
        );
        let bytes = self.authed_get(history, vault, vault_token_key, &url).await?;
        let raw: RawThread = serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::ConnectedFiles("Gmail thread response was invalid."))?;
        let last_message_id = raw
            .messages
            .iter()
            .rev()
            .map(|m| header_value(m.payload.as_ref(), "Message-ID"))
            .find(|v| !v.is_empty());
        let subject = raw
            .messages
            .iter()
            .rev()
            .map(|m| header_value(m.payload.as_ref(), "Subject"))
            .find(|v| !v.is_empty());
        Ok(ThreadReplyContext {
            last_message_id,
            subject,
        })
    }

    pub(crate) async fn create_draft(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        message: &outbound_gmail::Message,
    ) -> Result<DraftCreated, DirectSendError> {
        let client = gmail_oauth::http_client(self.oauth.https_only).map_err(|_| {
            DirectSendError::Upstream("Could not initialize Gmail HTTP client.".to_owned())
        })?;
        let body = serde_json::to_vec(&CreateDraftRequest { message }).map_err(|_| {
            DirectSendError::Internal("Could not encode Gmail draft payload.".to_owned())
        })?;
        let mut token =
            gmail_oauth::refresh_access_token(history, vault, &self.oauth, vault_token_key, false)
                .await
                .map_err(|e| DirectSendError::Upstream(api_error_summary(&e)))?;
        let url = format!("{}/gmail/v1/users/me/drafts", self.api_base);
        for attempt in 0..2 {
            let response = client
                .post(&url)
                .bearer_auth(&token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone())
                .send()
                .await
                .map_err(|_| {
                    DirectSendError::Upstream(
                        "Could not reach the Gmail API to save the draft.".to_owned(),
                    )
                })?;
            if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                token = gmail_oauth::refresh_access_token(
                    history,
                    vault,
                    &self.oauth,
                    vault_token_key,
                    true,
                )
                .await
                .map_err(|e| DirectSendError::Upstream(api_error_summary(&e)))?;
                continue;
            }
            let status = response.status();
            let bytes = response.bytes().await.map_err(|_| {
                DirectSendError::Upstream("Gmail API returned an unreadable draft response.".to_owned())
            })?;
            if !status.is_success() {
                return Err(DirectSendError::Upstream(format!(
                    "Gmail API rejected draft creation with HTTP status {}.",
                    status.as_u16()
                )));
            }
            let parsed: CreateDraftApiResponse = serde_json::from_slice(&bytes).map_err(|_| {
                DirectSendError::Upstream("Gmail API returned an invalid draft response.".to_owned())
            })?;
            let draft_id = parsed
                .id
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    DirectSendError::Upstream("Gmail API draft response missing draft id.".to_owned())
                })?;
            let message_id = parsed
                .message
                .as_ref()
                .and_then(|m| m.id.as_deref())
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let thread_id = parsed
                .message
                .as_ref()
                .and_then(|m| m.thread_id.as_deref())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .or_else(|| message.thread_id.clone())
                .unwrap_or_default();
            return Ok(DraftCreated {
                draft_id,
                message_id,
                thread_id,
            });
        }
        Err(DirectSendError::Upstream(
            "Gmail authorization failed. Reconnect this account.".to_owned(),
        ))
    }

    async fn fetch_profile(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
    ) -> Result<GmailProfile, ApiError> {
        let url = format!("{}/gmail/v1/users/me/profile", self.api_base);
        let bytes = self.authed_get(history, vault, vault_token_key, &url).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::ConnectedFiles("Gmail profile JSON was invalid."))
    }

    async fn list_history_page(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        start_history_id: &str,
        page_token: Option<&str>,
    ) -> Result<HistoryListResponse, ApiError> {
        let encoded_start = utf8_percent_encode(start_history_id.trim(), NON_ALPHANUMERIC);
        let mut url = format!(
            "{}/gmail/v1/users/me/history?startHistoryId={encoded_start}&historyTypes=messageAdded&labelId=INBOX&maxResults={GMAIL_HISTORY_PAGE_SIZE}",
            self.api_base
        );
        if let Some(token) = page_token.map(str::trim).filter(|s| !s.is_empty()) {
            let encoded_page = utf8_percent_encode(token, NON_ALPHANUMERIC);
            url.push_str(&format!("&pageToken={encoded_page}"));
        }
        let bytes = self.authed_get(history, vault, vault_token_key, &url).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::ConnectedFiles("Gmail history response was invalid JSON."))
    }

    async fn get_message_metadata(
        &self,
        history: &History,
        vault: &Vault,
        vault_token_key: &str,
        message_id: &str,
    ) -> Result<InboundMessageMetadata, ApiError> {
        if !valid_gmail_id(message_id) {
            return Err(Failure::Input("Invalid Gmail message ID.").into());
        }
        let url = format!(
            "{}/gmail/v1/users/me/messages/{message_id}?format=metadata&metadataHeaders=From&metadataHeaders=To&metadataHeaders=Subject&metadataHeaders=Date",
            self.api_base
        );
        let bytes = self.authed_get(history, vault, vault_token_key, &url).await?;
        let raw: RawInboundMessage = serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::ConnectedFiles("Gmail message metadata was invalid."))?;
        let payload = raw.payload.as_ref();
        let received_at_ms = raw
            .internal_date
            .as_deref()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or_else(now);
        Ok(InboundMessageMetadata {
            id: raw.id,
            thread_id: raw.thread_id,
            from: header_value(payload, "From"),
            to: header_value(payload, "To"),
            subject: header_value(payload, "Subject"),
            date: header_value(payload, "Date"),
            snippet: decode_html_entities(&raw.snippet),
            label_ids: raw.label_ids,
            received_at_ms,
        })
    }
}

// =============================================================================
// Inbound Gmail Trigger Poller
// =============================================================================

/// Starts the background poller that watches enabled connected Gmail accounts for new
/// inbound `INBOX` messages and emits `source = "gmail"` trigger events to authorized bots.
pub(crate) fn start_polling(w: Workspace) {
    tokio::spawn(async move {
        let api = GmailApi::default();
        let mut tick = tokio::time::interval(GMAIL_POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(vault) = w.vault.as_ref() else {
                continue;
            };
            poll_enabled_accounts_once(&w.history, vault, &api).await;
        }
    });
}

fn enabled_accounts(db: &Connection) -> rusqlite::Result<Vec<AccountRecord>> {
    let mut stmt = db.prepare(
        "SELECT id, email, label, scopes, enabled, vault_token_key, last_history_id, last_sync_ms, last_error, created_ms, updated_ms
         FROM gmail_accounts
         WHERE enabled = 1
         ORDER BY created_ms ASC, id ASC",
    )?;
    let rows = stmt
        .query_map([], read_account_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

async fn poll_enabled_accounts_once(history: &History, vault: &Vault, api: &GmailApi) {
    let accounts = match history.db().and_then(|db| Ok(enabled_accounts(&db)?)) {
        Ok(list) => list,
        Err(_) => return,
    };
    for account in accounts {
        poll_account_once(history, vault, api, &account).await;
    }
}

async fn baseline_account(
    history: &History,
    vault: &Vault,
    api: &GmailApi,
    account: &AccountRecord,
) {
    match api
        .fetch_profile(history, vault, &account.vault_token_key)
        .await
    {
        Ok(profile) => {
            if let Some(cursor) = profile
                .history_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                record_account_sync(history, &account.id, Some(cursor), None);
            } else {
                record_account_sync(
                    history,
                    &account.id,
                    None,
                    Some("Gmail profile response missing historyId"),
                );
            }
        }
        Err(err) => {
            let msg = api_error_summary(&err);
            record_account_sync(history, &account.id, None, Some(&msg));
        }
    }
}

struct PendingHistoryMessage {
    id: String,
    record_history_id: Option<String>,
}

async fn poll_account_once(
    history: &History,
    vault: &Vault,
    api: &GmailApi,
    account: &AccountRecord,
) {
    let Some(start_history_id) = account
        .last_history_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        // First-sync baseline: record current profile historyId without emitting historical mail.
        baseline_account(history, vault, api, account).await;
        return;
    };

    let mut page_token: Option<String> = None;
    let mut latest_history_id: Option<String> = None;
    let mut last_page_record_id: Option<String> = None;
    let has_more_pages;
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut pending_messages: Vec<PendingHistoryMessage> = Vec::new();

    let mut non_empty_pages: usize = 0;
    let mut empty_pages: usize = 0;

    loop {
        let page = match api
            .list_history_page(
                history,
                vault,
                &account.vault_token_key,
                start_history_id,
                page_token.as_deref(),
            )
            .await
        {
            Ok(p) => p,
            Err(ApiError::NotFound) => {
                // Saved historyId expired or too old (HTTP 404): re-baseline cleanly without flooding.
                baseline_account(history, vault, api, account).await;
                return;
            }
            Err(err) => {
                let msg = api_error_summary(&err);
                record_account_sync(history, &account.id, None, Some(&msg));
                return;
            }
        };

        if let Some(hid) = page
            .history_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            latest_history_id = Some(hid.to_owned());
        }

        let page_had_records = !page.history.is_empty();
        for record in page.history {
            let rec_id = (!record.id.trim().is_empty()).then(|| record.id.trim().to_owned());
            for added in record.messages_added {
                let mid = added.message.id.trim();
                if !valid_gmail_id(mid) {
                    continue;
                }
                if seen_ids.insert(mid.to_owned()) {
                    pending_messages.push(PendingHistoryMessage {
                        id: mid.to_owned(),
                        record_history_id: rec_id.clone(),
                    });
                }
            }
            if rec_id.is_some() {
                last_page_record_id = rec_id;
            }
        }

        if page_had_records {
            non_empty_pages += 1;
        } else {
            empty_pages += 1;
        }

        match page
            .next_page_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(tok)
                if non_empty_pages < GMAIL_MAX_HISTORY_PAGES_PER_TICK
                    && empty_pages < GMAIL_MAX_EMPTY_HISTORY_PAGES_PER_TICK =>
            {
                page_token = Some(tok.to_owned());
            }
            Some(_) => {
                has_more_pages = true;
                break;
            }
            None => {
                has_more_pages = false;
                break;
            }
        }
    }

    let full_pages_cursor = if has_more_pages {
        last_page_record_id.as_deref()
    } else {
        latest_history_id
            .as_deref()
            .or(last_page_record_id.as_deref())
    };

    if pending_messages.is_empty() {
        record_account_sync(history, &account.id, full_pages_cursor, None);
        return;
    }

    // Skip per-message metadata fetches when no enabled gmail trigger has a read grant for this account.
    let targets_res = match history.db() {
        Ok(db) => account_has_eligible_gmail_triggers(&db, &account.id).map_err(|err| {
            format!("Failed to check Gmail trigger eligibility: {err}")
        }),
        Err(_) => Err("Failed to open history database for Gmail trigger check.".to_owned()),
    };
    let has_targets = match targets_res {
        Ok(has) => has,
        Err(msg) => {
            record_account_sync(history, &account.id, None, Some(&msg));
            return;
        }
    };
    if !has_targets {
        record_account_sync(history, &account.id, full_pages_cursor, None);
        return;
    }

    let mut truncated_messages = false;
    let mut last_completed_record_id: Option<String> = None;
    let mut current_record_id: Option<String> = None;
    let mut any_woke = false;

    for (idx, item) in pending_messages.into_iter().enumerate() {
        if item.record_history_id != current_record_id {
            if current_record_id.is_some() {
                last_completed_record_id = current_record_id.clone();
            }
            if idx >= GMAIL_MAX_MESSAGES_PER_TICK && last_completed_record_id.is_some() {
                truncated_messages = true;
                break;
            }
            current_record_id = item.record_history_id.clone();
        } else if idx >= GMAIL_MAX_MESSAGES_PER_TICK * 2 {
            // Hard safety ceiling if a single history record contains an abnormal burst of messages.
            truncated_messages = true;
            break;
        }

        let meta = match api
            .get_message_metadata(history, vault, &account.vault_token_key, &item.id)
            .await
        {
            Ok(m) => m,
            Err(ApiError::NotFound) => continue,
            Err(err) => {
                let msg = api_error_summary(&err);
                record_account_sync(
                    history,
                    &account.id,
                    last_completed_record_id.as_deref(),
                    Some(&msg),
                );
                if any_woke {
                    bots::desk::kick();
                }
                return;
            }
        };

        if is_inbound_inbox_message(&meta.label_ids) {
            let mut woke = false;
            let emit_res = bots::write(history, |ctx| {
                woke = forward_gmail_to_triggers(ctx, account, &meta)?;
                Ok(())
            });
            if emit_res.is_err() {
                record_account_sync(
                    history,
                    &account.id,
                    last_completed_record_id.as_deref(),
                    Some("Failed to record Gmail trigger event."),
                );
                if any_woke {
                    bots::desk::kick();
                }
                return;
            }
            if woke {
                any_woke = true;
            }
        }
    }

    let next_cursor = if truncated_messages {
        last_completed_record_id
            .as_deref()
            .or(current_record_id.as_deref())
    } else {
        full_pages_cursor
    };
    record_account_sync(history, &account.id, next_cursor, None);
    if any_woke {
        bots::desk::kick();
    }
}

fn parse_webhook_config(raw: &Value) -> triggers::webhooks::WebhookConfig {
    serde_json::from_value(triggers::source_config(raw)).unwrap_or_default()
}

fn trigger_accepts_gmail(cfg: &triggers::webhooks::WebhookConfig) -> bool {
    cfg.accept_sources
        .iter()
        .any(|s| s.trim().eq_ignore_ascii_case("gmail"))
        || cfg
            .filters
            .iter()
            .any(|f| f.field == "source" && f.equals.trim().eq_ignore_ascii_case("gmail"))
}

fn lookup_gmail_bot_grant_access(
    db: &Connection,
    account_id: &str,
    bot_key: &str,
) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "SELECT access FROM gmail_bot_grants
         WHERE account_id = ?1 AND lower(bot_name) = lower(?2)
         ORDER BY updated_ms DESC
         LIMIT 1",
        params![account_id, bot_key],
        |row| row.get::<_, String>(0),
    )
    .optional()
}

fn bot_may_read_gmail_trigger(
    db: &Connection,
    account_id: &str,
    owner_bot_id: &str,
    owner_bot_name: &str,
) -> rusqlite::Result<bool> {
    let id = owner_bot_id.trim();
    if !id.is_empty() {
        if let Some(raw) = lookup_gmail_bot_grant_access(db, account_id, id)? {
            return Ok(GrantAccess::parse(&raw)
                .map(GrantAccess::can_read)
                .unwrap_or(false));
        }
    }
    let name = owner_bot_name.trim();
    if !name.is_empty() && !name.eq_ignore_ascii_case(id) {
        if let Some(raw) = lookup_gmail_bot_grant_access(db, account_id, name)? {
            return Ok(GrantAccess::parse(&raw)
                .map(GrantAccess::can_read)
                .unwrap_or(false));
        }
    }
    Ok(false)
}

fn account_has_eligible_gmail_triggers(
    db: &Connection,
    account_id: &str,
) -> rusqlite::Result<bool> {
    for trigger in triggers::list(db)? {
        if !trigger.enabled || trigger.circuit_open || trigger.source_kind != "webhook" {
            continue;
        }
        let cfg = parse_webhook_config(&trigger.config);
        if !trigger_accepts_gmail(&cfg) {
            continue;
        }
        if bot_may_read_gmail_trigger(db, account_id, &trigger.owner_bot, &trigger.owner_name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_inbound_inbox_message(label_ids: &[String]) -> bool {
    let has_inbox = label_ids.iter().any(|l| l.eq_ignore_ascii_case("INBOX"));
    if !has_inbox {
        return false;
    }
    !label_ids.iter().any(|l| {
        l.eq_ignore_ascii_case("DRAFT")
            || l.eq_ignore_ascii_case("TRASH")
            || l.eq_ignore_ascii_case("SPAM")
    })
}

/// Forwards a newly discovered inbound Gmail message to any enabled webhook trigger configured
/// for `gmail` (via `accept_sources: ["gmail"]` or filter `source == "gmail"`) whose owning bot
/// holds an active read-capable grant (`read`, `read_draft`, or `read_send`) for that account.
fn forward_gmail_to_triggers(
    ctx: &bots::Ctx<'_>,
    account: &AccountRecord,
    msg: &InboundMessageMetadata,
) -> rusqlite::Result<bool> {
    let all_triggers = triggers::list(ctx.db)?;
    if all_triggers.is_empty() {
        return Ok(false);
    }

    let payload = json!({
        "source": "gmail",
        "account_id": account.id,
        "account_email": account.email,
        "message_id": msg.id,
        "thread_id": msg.thread_id,
        "from": msg.from,
        "to": msg.to,
        "subject": msg.subject,
        "date": msg.date,
        "snippet": msg.snippet,
        "label_ids": msg.label_ids,
        "received_at_ms": msg.received_at_ms,
    });

    let from_display = if msg.from.trim().is_empty() {
        "(unknown sender)"
    } else {
        msg.from.trim()
    };
    let subject_display = if msg.subject.trim().is_empty() {
        "(no subject)"
    } else {
        msg.subject.trim()
    };
    let subject_preview: String = subject_display.chars().take(160).collect();
    let snippet_preview: String = msg.snippet.trim().chars().take(140).collect();
    let summary = if snippet_preview.is_empty() {
        format!(
            "Gmail ({}) from {}: {}",
            account.email, from_display, subject_preview
        )
    } else {
        format!(
            "Gmail ({}) from {}: {} — {}",
            account.email, from_display, subject_preview, snippet_preview
        )
    };
    let dedupe_key = format!("gmail:{}:{}", account.id, msg.id);

    let mut woke = false;
    for trigger in all_triggers {
        if !trigger.enabled || trigger.circuit_open || trigger.source_kind != "webhook" {
            continue;
        }
        let cfg = parse_webhook_config(&trigger.config);
        if !trigger_accepts_gmail(&cfg) || !triggers::webhooks::filters_match(&cfg.filters, &payload)
        {
            continue;
        }
        if !bot_may_read_gmail_trigger(
            ctx.db,
            &account.id,
            &trigger.owner_bot,
            &trigger.owner_name,
        )? {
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
        let owner_bot: Option<(String, String)> = db
            .query_row(
                "SELECT b.id, b.name
                 FROM outbound_drafts d
                 JOIN bots b ON b.id = d.owner
                 WHERE d.id = ?1",
                [&version.draft_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)?;
        if let Some((bot_id, bot_name)) = owner_bot {
            let allowed = bot_can_draft_account(&db, &account.id, &bot_name, &bot_id)
                .map_err(StoreError::from)?;
            if !allowed {
                return Err(ApiError::Conflict(
                    "This bot does not have draft permission on this Gmail account (requires draft_only, send_only, read_draft, or read_send).",
                ));
            }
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

#[derive(Debug)]
pub(crate) enum PersonSendOutcome {
    /// Gmail accepted the message (2xx). Contains optional provider message ID.
    Sent(Option<String>),
    /// Pre-send error or definitive 4xx rejection: Gmail did not send the message.
    DefiniteFailure(&'static str),
    /// Network drop, timeout, or ambiguous 5xx response after request submission.
    Uncertain(&'static str),
}

pub(crate) async fn send_person_email_with_api(
    history: &History,
    vault: &Vault,
    api: &GmailApi,
    account: &ResolvedSendAccount,
    email: &outbound::Email,
    rfc_message_id: &str,
    sent_at_ms: i64,
) -> PersonSendOutcome {
    let Some(gmail_msg) = outbound_gmail::Message::from_snapshot(email, rfc_message_id, sent_at_ms)
    else {
        return PersonSendOutcome::DefiniteFailure("Could not encode email to RFC-2822.");
    };
    let reply = api
        .send_raw(history, vault, &account.vault_token_key, &gmail_msg)
        .await;
    match reply {
        outbound_gmail::SendReply::Response { status, id } if (200..300).contains(&status) => {
            record_account_sync(history, &account.id, None, None);
            PersonSendOutcome::Sent(id)
        }
        outbound_gmail::SendReply::Response { status, .. } if (400..500).contains(&status) => {
            PersonSendOutcome::DefiniteFailure("Gmail rejected the email send request.")
        }
        outbound_gmail::SendReply::NotSubmitted => PersonSendOutcome::DefiniteFailure(
            "Could not reach the Gmail API to send this email.",
        ),
        outbound_gmail::SendReply::Uncertain | outbound_gmail::SendReply::Response { .. } => {
            PersonSendOutcome::Uncertain(
                "Delivery could not be confirmed; check Gmail Sent before resending.",
            )
        }
    }
}

/// Saves the email of a card as a real Gmail draft, inside its thread when it has one. An error may leave a draft
/// in Gmail when the answer got lost, so the text for the person must not promise that nothing was saved.
pub(crate) async fn save_person_draft_with_api(
    history: &History,
    vault: &Vault,
    api: &GmailApi,
    account: &ResolvedSendAccount,
    email: &outbound::Email,
    rfc_message_id: &str,
    saved_at_ms: i64,
) -> Result<DraftCreated, String> {
    let message = outbound_gmail::Message::from_snapshot(email, rfc_message_id, saved_at_ms)
        .ok_or_else(|| "Could not encode email to RFC-2822.".to_owned())?;
    let created = api
        .create_draft(history, vault, &account.vault_token_key, &message)
        .await
        .map_err(DirectSendError::into_message)?;
    record_account_sync(history, &account.id, None, None);
    Ok(created)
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
        if let Some(semi) = rest.as_bytes()[..rest.len().min(12)]
            .iter()
            .position(|&b| b == b';')
        {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotSendHttp {
    bot_name: String,
    to: String,
    subject: String,
    body: String,
    #[serde(default)]
    cc: Option<String>,
    #[serde(default)]
    bcc: Option<String>,
    #[serde(default)]
    in_reply_to: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotDraftHttp {
    bot_name: String,
    to: String,
    #[serde(default)]
    subject: Option<String>,
    body: String,
    #[serde(default)]
    cc: Option<String>,
    #[serde(default)]
    bcc: Option<String>,
    #[serde(default)]
    in_reply_to: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    account: Option<String>,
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
        .route("/api/integrations/gmail/draft", post(bot_draft_route))
        .route("/api/integrations/gmail/send", post(bot_send_route))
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
            return Err(Failure::Input(
                "Grant access must be one of: none, read, draft_only, send_only, read_draft, read_send.",
            )
            .into());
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

fn parse_email_list(raw: Option<&str>, allow_empty: bool) -> Result<Vec<String>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return if allow_empty {
            Ok(Vec::new())
        } else {
            Err("At least one valid recipient email address is required in `to`.".to_owned())
        };
    };
    if raw.len() > 1024 || raw.chars().any(crate::email_drafts::control) {
        return Err("Recipient list must be plain email addresses separated by commas.".to_owned());
    }
    let addresses: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if addresses.is_empty() && !allow_empty {
        return Err("At least one valid recipient email address is required in `to`.".to_owned());
    }
    if !addresses.iter().all(|addr| crate::email_drafts::mailbox(addr)) {
        return Err("Use simple email addresses separated by commas, without names or brackets.".to_owned());
    }
    Ok(addresses)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn format_direct_send_recipients(to: &[String], cc: &[String], bcc: &[String]) -> String {
    let mut parts = vec![format!("to: {}", to.join(", "))];
    if !cc.is_empty() {
        parts.push(format!("cc: {}", cc.join(", ")));
    }
    if !bcc.is_empty() {
        parts.push(format!("bcc: {}", bcc.join(", ")));
    }
    parts.join("; ")
}

fn parse_audited_recipients(raw: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let split_addrs = |list: &str| -> Vec<String> {
        list.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let mut to = Vec::new();
    let mut cc = Vec::new();
    let mut bcc = Vec::new();
    let mut saw_labeled = false;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("to:") {
            saw_labeled = true;
            to.extend(split_addrs(rest));
        } else if let Some(rest) = part.strip_prefix("cc:") {
            saw_labeled = true;
            cc.extend(split_addrs(rest));
        } else if let Some(rest) = part.strip_prefix("bcc:") {
            saw_labeled = true;
            bcc.extend(split_addrs(rest));
        }
    }
    if !saw_labeled && !raw.trim().is_empty() {
        to = split_addrs(raw);
    }
    (to, cc, bcc)
}

struct ValidatedEmailInput {
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    subject: String,
    body: String,
    in_reply_to: Option<String>,
    thread_id: Option<String>,
}

fn validate_email_inputs(
    to: &str,
    subject: &str,
    body: &str,
    cc: Option<&str>,
    bcc: Option<&str>,
    in_reply_to: Option<&str>,
    thread_id: Option<&str>,
) -> Result<ValidatedEmailInput, DirectSendError> {
    let to_vec = parse_email_list(Some(to), false).map_err(DirectSendError::InvalidInput)?;
    let cc_vec = parse_email_list(cc, true).map_err(DirectSendError::InvalidInput)?;
    let bcc_vec = parse_email_list(bcc, true).map_err(DirectSendError::InvalidInput)?;
    let total_recipients = to_vec.len() + cc_vec.len() + bcc_vec.len();
    if total_recipients == 0 || total_recipients > 10 {
        return Err(DirectSendError::InvalidInput(
            "Gmail supports between 1 and 10 total recipients.".to_owned(),
        ));
    }
    let subject = subject.trim().to_owned();
    if subject.len() > 240 || subject.chars().any(crate::email_drafts::control) {
        return Err(DirectSendError::InvalidInput(
            "Subject must be one line of plain text up to 240 bytes.".to_owned(),
        ));
    }
    let body = body.replace("\r\n", "\n");
    if body.trim().is_empty()
        || body.len() > MAX_DIRECT_BODY_BYTES
        || body
            .chars()
            .any(|c| crate::email_drafts::control(c) && !matches!(c, '\n' | '\t'))
    {
        return Err(DirectSendError::InvalidInput(
            "Body must be non-empty plain text up to 24 KiB.".to_owned(),
        ));
    }
    let in_reply_to = in_reply_to
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    if let Some(ref reply_id) = in_reply_to {
        if !outbound::message_id(reply_id) {
            return Err(DirectSendError::InvalidInput(
                "Invalid `in_reply_to` RFC-2822 Message-ID.".to_owned(),
            ));
        }
    }
    let thread_id = thread_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    if let Some(ref tid) = thread_id {
        if !valid_gmail_id(tid) {
            return Err(DirectSendError::InvalidInput("Invalid `thread_id`.".to_owned()));
        }
    }
    Ok(ValidatedEmailInput {
        to: to_vec,
        cc: cc_vec,
        bcc: bcc_vec,
        subject,
        body,
        in_reply_to,
        thread_id,
    })
}

fn strip_reply_prefixes(subject: &str) -> &str {
    let mut s = subject.trim();
    loop {
        if s.len() >= 3 && s.as_bytes()[..3].eq_ignore_ascii_case(b"re:") {
            s = s[3..].trim_start();
        } else {
            break;
        }
    }
    s
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn keep_thread_subject(requested_subject: &str, thread_subject: &str) -> String {
    let req = requested_subject.trim();
    let thread_clean = thread_subject.trim();
    if thread_clean.is_empty() || thread_clean.chars().any(crate::email_drafts::control) {
        return req.to_owned();
    }
    let thread_base = strip_reply_prefixes(thread_clean);
    if thread_base.is_empty() {
        return req.to_owned();
    }
    if !req.is_empty() && strip_reply_prefixes(req).eq_ignore_ascii_case(thread_base) {
        return req.to_owned();
    }
    let reply = if thread_clean.len() >= 3 && thread_clean.as_bytes()[..3].eq_ignore_ascii_case(b"re:")
    {
        thread_clean.to_owned()
    } else {
        format!("Re: {thread_clean}")
    };
    truncate_utf8(&reply, 240)
}

async fn resolve_reply_threading(
    api: &GmailApi,
    history: &History,
    vault: &Vault,
    account: &AccountRecord,
    can_read: bool,
    input: &mut ValidatedEmailInput,
) -> Result<(), DirectSendError> {
    let Some(tid) = input.thread_id.as_deref() else {
        return Ok(());
    };
    if can_read {
        let ctx = api
            .thread_reply_context(history, vault, &account.vault_token_key, tid)
            .await
            .map_err(|e| DirectSendError::Upstream(api_error_summary(&e)))?;
        if input.in_reply_to.is_none() {
            let candidate = ctx.last_message_id.filter(|mid| outbound::message_id(mid));
            let Some(msg_id) = candidate else {
                return Err(DirectSendError::InvalidInput(
                    "Could not find a valid Message-ID on the last message of this thread. Pass `in_reply_to` (<id@domain>) explicitly."
                        .to_owned(),
                ));
            };
            input.in_reply_to = Some(msg_id);
        }
        if let Some(thread_subject) = ctx.subject.as_deref() {
            input.subject = keep_thread_subject(&input.subject, thread_subject);
        }
    } else if input.in_reply_to.is_none() {
        return Err(DirectSendError::InvalidInput(
            "Drafting a reply with `thread_id` requires `in_reply_to` (<id@domain>) because this bot does not have read access on this Gmail account."
                .to_owned(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_direct_send(
    history: &History,
    vault: &Vault,
    api: &GmailApi,
    bot_name: &str,
    bot_id: Option<&str>,
    to: String,
    subject: String,
    body: String,
    cc: Option<String>,
    bcc: Option<String>,
    in_reply_to: Option<String>,
    thread_id: Option<String>,
    account_req: Option<String>,
    idempotency_key: Option<String>,
) -> Result<Value, DirectSendError> {
    let bot_name_trimmed = bot_name.trim();
    let account = {
        let db = history
            .db()
            .map_err(|_| DirectSendError::Internal("Could not open workspace database.".to_owned()))?;
        resolve_direct_send_account(&db, bot_name_trimmed, bot_id, account_req.as_deref())?
    };

    let ValidatedEmailInput {
        to: to_vec,
        cc: cc_vec,
        bcc: bcc_vec,
        subject,
        body,
        in_reply_to,
        thread_id,
    } = validate_email_inputs(
        &to,
        &subject,
        &body,
        cc.as_deref(),
        bcc.as_deref(),
        in_reply_to.as_deref(),
        thread_id.as_deref(),
    )?;

    let ts = now();
    let dedup_key = if let Some(key) = idempotency_key
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty())
    {
        if key.len() > 128 || key.chars().any(crate::email_drafts::control) {
            return Err(DirectSendError::InvalidInput(
                "`idempotency_key` must be plain text up to 128 bytes.".to_owned(),
            ));
        }
        format!("key:{}", sha256_hex(key.as_bytes()))
    } else {
        let bucket = ts / DIRECT_SEND_DEDUP_BUCKET_MS;
        let canonical = format!(
            "{}\0{}\0{}\0{}\0{}\0{}",
            to_vec.join(",").to_ascii_lowercase(),
            cc_vec.join(",").to_ascii_lowercase(),
            bcc_vec.join(",").to_ascii_lowercase(),
            subject,
            body,
            bucket
        );
        format!("hash:{}", sha256_hex(canonical.as_bytes()))
    };

    let recipients_summary = format_direct_send_recipients(&to_vec, &cc_vec, &bcc_vec);
    let bot_key = bot_name_trimmed.to_ascii_lowercase();
    let bot_id_str = bot_id.unwrap_or("").to_owned();

    // Reserve audit row atomically with dedup + per-bot/per-mailbox rate cap.
    let audit_id: i64 = {
        let mut db = history
            .db()
            .map_err(|_| DirectSendError::Internal("Could not open workspace database.".to_owned()))?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| {
                DirectSendError::Internal("Could not begin Gmail send audit transaction.".to_owned())
            })?;
        let existing: Option<(i64, String, Option<String>, i64, String, String, String)> = tx
            .query_row(
                "SELECT id, status, provider_message_id, updated_ms, recipients, subject, bot_name
                 FROM gmail_direct_sends
                 WHERE account_id = ?1 AND lower(bot_name) = ?2 AND dedup_key = ?3
                   AND dedup_key IS NOT NULL AND dedup_key != ''",
                params![account.id, bot_key, dedup_key],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| {
                DirectSendError::Internal("Could not check Gmail send deduplication state.".to_owned())
            })?;
        if let Some((
            existing_id,
            status,
            provider_id,
            updated_ms,
            orig_recipients,
            orig_subject,
            orig_bot_name,
        )) = existing
        {
            match status.as_str() {
                "sent" => {
                    let (orig_to, orig_cc, orig_bcc) = parse_audited_recipients(&orig_recipients);
                    return Ok(json!({
                        "sent": true,
                        "deduplicated": true,
                        "audit_id": existing_id,
                        "account": account.email,
                        "bot_name": orig_bot_name,
                        "to": orig_to,
                        "cc": orig_cc,
                        "bcc": orig_bcc,
                        "recipients": orig_recipients,
                        "subject": orig_subject,
                        "provider_message_id": provider_id,
                        "sent_at_ms": updated_ms,
                    }));
                }
                "pending" => {
                    return Err(DirectSendError::Conflict(
                        "Duplicate Gmail direct send is already in progress.".to_owned(),
                    ));
                }
                _ => {
                    tx.execute("DELETE FROM gmail_direct_sends WHERE id = ?1", [existing_id])
                        .map_err(|_| {
                            DirectSendError::Internal("Could not clear prior failed send record.".to_owned())
                        })?;
                }
            }
        }
        let window_start = ts - DIRECT_SEND_RATE_WINDOW_MS;
        let recent_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM gmail_direct_sends
                 WHERE account_id = ?1 AND lower(bot_name) = ?2
                   AND status IN ('pending', 'sent')
                   AND created_ms >= ?3",
                params![account.id, bot_key, window_start],
                |row| row.get(0),
            )
            .map_err(|_| {
                DirectSendError::Internal("Could not check Gmail direct send rate limit.".to_owned())
            })?;
        if recent_count >= MAX_DIRECT_SENDS_PER_HOUR {
            return Err(DirectSendError::RateLimited(format!(
                "Gmail direct send rate limit reached for bot `{bot_name_trimmed}` on `{}` (max {MAX_DIRECT_SENDS_PER_HOUR}/hour). Wait before sending more.",
                account.email
            )));
        }
        let row_id: i64 = tx
            .query_row(
                "INSERT INTO gmail_direct_sends
                 (account_id, sender_email, bot_name, bot_id, recipients, subject, dedup_key, status, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8)
                 RETURNING id",
                params![
                    account.id,
                    account.email,
                    bot_name_trimmed,
                    bot_id_str,
                    recipients_summary,
                    subject,
                    dedup_key,
                    ts
                ],
                |row| row.get(0),
            )
            .map_err(|_| {
                DirectSendError::Internal("Could not record Gmail direct send audit entry.".to_owned())
            })?;
        tx.commit().map_err(|_| {
            DirectSendError::Internal("Could not commit Gmail direct send reservation.".to_owned())
        })?;
        row_id
    };

    let email = outbound::Email {
        sender: account.email.clone(),
        to: to_vec.clone(),
        cc: cc_vec.clone(),
        bcc: bcc_vec.clone(),
        subject: subject.clone(),
        in_reply_to,
        thread_id,
        body,
    };
    let rfc_message_id = format!("<direct-{audit_id}-{ts}@outbound.swarmhub.invalid>");
    let Some(gmail_msg) = outbound_gmail::Message::from_snapshot(&email, &rfc_message_id, ts) else {
        if let Ok(db) = history.db() {
            let _ = db.execute(
                "UPDATE gmail_direct_sends SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                params![audit_id, "Could not encode email to RFC-2822.", now()],
            );
        }
        return Err(DirectSendError::InvalidInput(
            "Could not encode email to RFC-2822.".to_owned(),
        ));
    };

    let reply = api
        .send_raw(history, vault, &account.vault_token_key, &gmail_msg)
        .await;
    let done_ts = now();
    match reply {
        outbound_gmail::SendReply::Response { status, id } if (200..300).contains(&status) => {
            if let Ok(db) = history.db() {
                let _ = db.execute(
                    "UPDATE gmail_direct_sends
                     SET status = 'sent', provider_message_id = ?2, error = NULL, updated_ms = ?3
                     WHERE id = ?1",
                    params![audit_id, id, done_ts],
                );
            }
            record_account_sync(history, &account.id, None, None);
            Ok(json!({
                "sent": true,
                "deduplicated": false,
                "audit_id": audit_id,
                "account": account.email,
                "bot_name": bot_name_trimmed,
                "to": to_vec,
                "cc": cc_vec,
                "bcc": bcc_vec,
                "recipients": recipients_summary,
                "subject": subject,
                "provider_message_id": id,
                "sent_at_ms": done_ts,
            }))
        }
        outbound_gmail::SendReply::Response { status, .. } => {
            let err_msg = format!("Gmail API rejected direct send with HTTP status {status}.");
            if let Ok(db) = history.db() {
                let _ = db.execute(
                    "UPDATE gmail_direct_sends SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![audit_id, &err_msg, done_ts],
                );
            }
            Err(DirectSendError::Upstream(err_msg))
        }
        outbound_gmail::SendReply::NotSubmitted => {
            let err_msg =
                "Could not submit email to Gmail API (token refresh or connection failed)."
                    .to_owned();
            if let Ok(db) = history.db() {
                let _ = db.execute(
                    "UPDATE gmail_direct_sends SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![audit_id, &err_msg, done_ts],
                );
            }
            Err(DirectSendError::Upstream(err_msg))
        }
        outbound_gmail::SendReply::Uncertain => {
            let err_msg =
                "Gmail API delivery status is uncertain due to a transport error; check Sent mail before retrying."
                    .to_owned();
            if let Ok(db) = history.db() {
                let _ = db.execute(
                    "UPDATE gmail_direct_sends SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![audit_id, &err_msg, done_ts],
                );
            }
            Err(DirectSendError::Upstream(err_msg))
        }
    }
}

/// Saves a draft straight into Gmail. Only the signed-in operator route `POST /api/integrations/gmail/draft` uses it.
/// A bot's `gmail_draft` makes an Email card instead (`propose_draft_card`).
#[allow(clippy::too_many_arguments)]
async fn execute_create_draft(
    history: &History,
    vault: &Vault,
    api: &GmailApi,
    bot_name: &str,
    bot_id: Option<&str>,
    to: String,
    subject: Option<String>,
    body: String,
    cc: Option<String>,
    bcc: Option<String>,
    in_reply_to: Option<String>,
    thread_id: Option<String>,
    account_req: Option<String>,
) -> Result<Value, DirectSendError> {
    let bot_name_trimmed = bot_name.trim();
    let (account, access) = {
        let db = history
            .db()
            .map_err(|_| DirectSendError::Internal("Could not open workspace database.".to_owned()))?;
        resolve_draft_account(&db, bot_name_trimmed, bot_id, account_req.as_deref())?
    };

    let subject_provided = subject.is_some();
    let raw_subject = subject.unwrap_or_default();
    let mut input = validate_email_inputs(
        &to,
        &raw_subject,
        &body,
        cc.as_deref(),
        bcc.as_deref(),
        in_reply_to.as_deref(),
        thread_id.as_deref(),
    )?;

    if !subject_provided && input.thread_id.is_none() {
        return Err(DirectSendError::InvalidInput(
            "Missing required `subject` for a new Gmail draft.".to_owned(),
        ));
    }

    resolve_reply_threading(api, history, vault, &account, access.can_read(), &mut input).await?;

    if !subject_provided && input.subject.is_empty() {
        return Err(DirectSendError::InvalidInput(
            "Missing required `subject` for this Gmail draft.".to_owned(),
        ));
    }

    let ts = now();
    let recipients_summary = format_direct_send_recipients(&input.to, &input.cc, &input.bcc);
    let bot_key = bot_name_trimmed.to_ascii_lowercase();
    let bot_id_str = bot_id.unwrap_or("").to_owned();

    // Reserve audit row atomically with independent per-bot/per-mailbox daily draft cap (no body text).
    let audit_id: i64 = {
        let mut db = history
            .db()
            .map_err(|_| DirectSendError::Internal("Could not open workspace database.".to_owned()))?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| {
                DirectSendError::Internal("Could not begin Gmail draft audit transaction.".to_owned())
            })?;
        let window_start = ts - DRAFT_RATE_WINDOW_MS;
        let recent_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM gmail_draft_audit
                 WHERE account_id = ?1 AND lower(bot_name) = ?2
                   AND status IN ('pending', 'created')
                   AND created_ms >= ?3",
                params![account.id, bot_key, window_start],
                |row| row.get(0),
            )
            .map_err(|_| {
                DirectSendError::Internal("Could not check Gmail draft rate limit.".to_owned())
            })?;
        if recent_count >= MAX_DRAFTS_PER_DAY {
            return Err(DirectSendError::RateLimited(format!(
                "Gmail draft daily limit reached for bot `{bot_name_trimmed}` on `{}` (max {MAX_DRAFTS_PER_DAY}/day). Wait before creating more drafts.",
                account.email
            )));
        }
        let row_id: i64 = tx
            .query_row(
                "INSERT INTO gmail_draft_audit
                 (account_id, sender_email, bot_name, bot_id, recipients, subject, thread_id, status, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8)
                 RETURNING id",
                params![
                    account.id,
                    account.email,
                    bot_name_trimmed,
                    bot_id_str,
                    recipients_summary,
                    input.subject,
                    input.thread_id,
                    ts
                ],
                |row| row.get(0),
            )
            .map_err(|_| {
                DirectSendError::Internal("Could not record Gmail draft audit entry.".to_owned())
            })?;
        tx.commit().map_err(|_| {
            DirectSendError::Internal("Could not commit Gmail draft reservation.".to_owned())
        })?;
        row_id
    };

    let email = outbound::Email {
        sender: account.email.clone(),
        to: input.to.clone(),
        cc: input.cc.clone(),
        bcc: input.bcc.clone(),
        subject: input.subject.clone(),
        in_reply_to: input.in_reply_to,
        thread_id: input.thread_id,
        body: input.body,
    };
    let rfc_message_id = format!("<draft-{audit_id}-{ts}@outbound.swarmhub.invalid>");
    let Some(gmail_msg) = outbound_gmail::Message::from_snapshot(&email, &rfc_message_id, ts) else {
        if let Ok(db) = history.db() {
            let _ = db.execute(
                "UPDATE gmail_draft_audit SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                params![audit_id, "Could not encode email to RFC-2822.", now()],
            );
        }
        return Err(DirectSendError::InvalidInput(
            "Could not encode email to RFC-2822.".to_owned(),
        ));
    };

    match api
        .create_draft(history, vault, &account.vault_token_key, &gmail_msg)
        .await
    {
        Ok(created) => {
            let done_ts = now();
            let stored_thread = if created.thread_id.is_empty() {
                None
            } else {
                Some(created.thread_id.as_str())
            };
            if let Ok(db) = history.db() {
                let _ = db.execute(
                    "UPDATE gmail_draft_audit
                     SET status = 'created', provider_draft_id = ?2, provider_message_id = ?3,
                         thread_id = COALESCE(?4, thread_id), error = NULL, updated_ms = ?5
                     WHERE id = ?1",
                    params![
                        audit_id,
                        created.draft_id,
                        created.message_id,
                        stored_thread,
                        done_ts
                    ],
                );
            }
            record_account_sync(history, &account.id, None, None);
            Ok(json!({
                "drafted": true,
                "draft_id": created.draft_id,
                "message_id": created.message_id,
                "thread_id": created.thread_id,
                "audit_id": audit_id,
                "account": account.email,
                "bot_name": bot_name_trimmed,
                "to": input.to,
                "cc": input.cc,
                "bcc": input.bcc,
                "recipients": recipients_summary,
                "subject": input.subject,
                "created_at_ms": done_ts,
            }))
        }
        Err(err) => {
            let err_msg = err.clone().into_message();
            if let Ok(db) = history.db() {
                let _ = db.execute(
                    "UPDATE gmail_draft_audit SET status = 'failed', error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![audit_id, &err_msg, now()],
                );
            }
            Err(err)
        }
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
    if let Ask::Send {
        to,
        subject,
        body,
        cc,
        bcc,
        in_reply_to,
        thread_id,
        account,
        idempotency_key,
    } = ask
    {
        return execute_direct_send(
            history,
            vault,
            api,
            bot_name,
            bot_id,
            to,
            subject,
            body,
            cc,
            bcc,
            in_reply_to,
            thread_id,
            account,
            idempotency_key,
        )
        .await
        .map_err(DirectSendError::into_message);
    }
    if let Ask::Draft {
        to,
        subject,
        body,
        cc,
        bcc,
        in_reply_to,
        thread_id,
        account,
    } = ask
    {
        return execute_create_draft(
            history,
            vault,
            api,
            bot_name,
            bot_id,
            to,
            subject,
            body,
            cc,
            bcc,
            in_reply_to,
            thread_id,
            account,
        )
        .await
        .map_err(DirectSendError::into_message);
    }
    let requested_account = match &ask {
        Ask::Search { account, .. }
        | Ask::Read { account, .. }
        | Ask::Thread { account, .. }
        | Ask::WaitCode { account, .. } => account.as_deref(),
        Ask::Send { .. } | Ask::Draft { .. } => unreachable!(),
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
        Ask::Send { .. } | Ask::Draft { .. } => unreachable!(),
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

async fn bot_draft_route(
    State(w): State<Workspace>,
    Json(body): Json<BotDraftHttp>,
) -> impl IntoResponse {
    bot_draft_with_api(&w.history, w.vault.as_ref(), &GmailApi::default(), body).await
}

async fn bot_draft_with_api(
    history: &History,
    vault: Option<&Vault>,
    api: &GmailApi,
    body: BotDraftHttp,
) -> axum::response::Response {
    let bot_name = body.bot_name.trim();
    if !valid_bot_name(bot_name) {
        return DirectSendError::InvalidInput("Invalid bot_name.".to_owned()).into_response();
    }
    let Some(vault) = vault else {
        return DirectSendError::Internal("SwarmHub Vault is not configured.".to_owned())
            .into_response();
    };
    let bot_id = match history.db() {
        Ok(db) => match bots::of_agent(&db, bot_name) {
            Ok(found) => found.map(|b| b.id),
            Err(_) => {
                return DirectSendError::Internal("Could not look up calling bot.".to_owned())
                    .into_response();
            }
        },
        Err(_) => {
            return DirectSendError::Internal("Could not open workspace database.".to_owned())
                .into_response();
        }
    };
    match execute_create_draft(
        history,
        vault,
        api,
        bot_name,
        bot_id.as_deref(),
        body.to,
        body.subject,
        body.body,
        body.cc,
        body.bcc,
        body.in_reply_to,
        body.thread_id,
        body.account,
    )
    .await
    {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn bot_send_route(
    State(w): State<Workspace>,
    Json(body): Json<BotSendHttp>,
) -> impl IntoResponse {
    bot_send_with_api(&w.history, w.vault.as_ref(), &GmailApi::default(), body).await
}

async fn bot_send_with_api(
    history: &History,
    vault: Option<&Vault>,
    api: &GmailApi,
    body: BotSendHttp,
) -> axum::response::Response {
    let bot_name = body.bot_name.trim();
    if !valid_bot_name(bot_name) {
        return DirectSendError::InvalidInput("Invalid bot_name.".to_owned()).into_response();
    }
    let Some(vault) = vault else {
        return DirectSendError::Internal("SwarmHub Vault is not configured.".to_owned())
            .into_response();
    };
    let bot_id = match history.db() {
        Ok(db) => match bots::of_agent(&db, bot_name) {
            Ok(found) => found.map(|b| b.id),
            Err(_) => {
                return DirectSendError::Internal("Could not look up calling bot.".to_owned())
                    .into_response();
            }
        },
        Err(_) => {
            return DirectSendError::Internal("Could not open workspace database.".to_owned())
                .into_response();
        }
    };
    match execute_direct_send(
        history,
        vault,
        api,
        bot_name,
        bot_id.as_deref(),
        body.to,
        body.subject,
        body.body,
        body.cc,
        body.bcc,
        body.in_reply_to,
        body.thread_id,
        body.account,
        body.idempotency_key,
    )
    .await
    {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn run_bot_http(
    w: &Workspace,
    bot_name: &str,
    ask: Ask,
) -> Result<Json<Value>, ApiError> {
    let bot_name = bot_name.trim();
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
        bot_name,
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
    answer_with_api(w, core_id, launch, ask, &GmailApi::default()).await
}

pub(crate) async fn answer_with_api(
    w: &Workspace,
    core_id: Result<String, String>,
    launch: &str,
    ask: Ask,
    api: &GmailApi,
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
    let value = if matches!(ask, Ask::Draft { .. }) {
        propose_draft_card(w, api, launch, &bot_name, bot_id.as_deref(), ask)
            .await
            .map_err(DirectSendError::into_message)?
    } else {
        execute_bot_ask(
            &w.history,
            w.vault.as_ref(),
            api,
            &bot_name,
            bot_id.as_deref(),
            ask,
        )
        .await?
    };
    serde_json::to_string_pretty(&value).map_err(|_| "Failed to format Gmail response.".to_owned())
}

/// `gmail_draft`: puts the email on the same card as `propose-email`. Nothing is written to Gmail here, but a reply
/// reads its thread now, so the card already shows the subject and holds the headers that both buttons use.
async fn propose_draft_card(
    w: &Workspace,
    api: &GmailApi,
    launch: &str,
    bot_name: &str,
    bot_id: Option<&str>,
    ask: Ask,
) -> Result<Value, DirectSendError> {
    let Ask::Draft { to, subject, body, cc, bcc, in_reply_to, thread_id, account } = ask else {
        return Err(DirectSendError::Internal("Expected an email draft.".to_owned()));
    };
    let mut input = validate_email_inputs(
        &to,
        subject.as_deref().unwrap_or(""),
        &body,
        cc.as_deref(),
        bcc.as_deref(),
        in_reply_to.as_deref(),
        thread_id.as_deref(),
    )?;
    if subject.is_none() && input.thread_id.is_none() {
        return Err(DirectSendError::InvalidInput(
            "Missing required `subject` for a new email.".to_owned(),
        ));
    }
    // A thread belongs to one mailbox. Without a thread or an `account`, the person picks From on the card.
    let account_req = account.as_deref().map(str::trim).filter(|v| !v.is_empty());
    let chosen = if account_req.is_some() || input.thread_id.is_some() {
        let db = w
            .history
            .db()
            .map_err(|_| DirectSendError::Internal("Could not open workspace database.".to_owned()))?;
        let (record, access) = resolve_bot_action_account(
            &db,
            bot_name,
            bot_id,
            account_req,
            BotAccountAction::NativeDraft,
        )?;
        if !card_scopes(&record.scopes) {
            return Err(DirectSendError::Forbidden(
                "This Gmail account is read-only. Reconnect Gmail in Integrations to allow drafts or sending."
                    .to_owned(),
            ));
        }
        Some((record, access))
    } else {
        None
    };
    if let Some((record, access)) = &chosen
        && input.thread_id.is_some()
    {
        let vault = w
            .vault
            .as_ref()
            .ok_or_else(|| DirectSendError::Internal("SwarmHub Vault is not configured.".to_owned()))?;
        resolve_reply_threading(api, &w.history, vault, record, access.can_read(), &mut input).await?;
    }
    if subject.is_none() && input.subject.is_empty() {
        return Err(DirectSendError::InvalidInput(
            "Missing required `subject` for this email.".to_owned(),
        ));
    }
    let list = |addresses: &[String]| (!addresses.is_empty()).then(|| addresses.join(", "));
    let proposal = crate::email_drafts::ProposeDraft {
        to: input.to.join(", "),
        subject: input.subject.clone(),
        body: input.body,
        from: chosen.map(|(record, _)| record.email),
        account: None,
        cc: list(&input.cc),
        bcc: list(&input.bcc),
        in_reply_to: input.in_reply_to,
        thread_id: input.thread_id.clone(),
    };
    let from = proposal.from.clone();
    let proposed = {
        let mut db = w
            .history
            .db()
            .map_err(|_| DirectSendError::Internal("Could not open workspace database.".to_owned()))?;
        crate::email_drafts::propose_for_launch(&mut db, launch, proposal)
            .map_err(DirectSendError::InvalidInput)?
    };
    w.history.notify_changed();
    Ok(json!({
        "proposed": true,
        "already_proposed": !proposed.created,
        "card_id": proposed.message,
        "saved_in_gmail": false,
        "sent": false,
        "account": from,
        "to": input.to,
        "cc": input.cc,
        "bcc": input.bcc,
        "subject": input.subject,
        "thread_id": input.thread_id,
        "note": "The person now has an Email card with Save as draft in Gmail and Send. Do not write the email again in your answer.",
    }))
}

// =============================================================================
// MCP Tool Definitions & Parser
// =============================================================================

pub(crate) fn mcp_draft_definition() -> Value {
    json!({
        "name": "gmail_draft",
        "description": "Propose or draft an email for the person: the one tool for every email the person should see first, new or reply. Puts an Email card in the chat and the Inbox with Save as draft in Gmail, Send, Edit and Dismiss. Nothing reaches Gmail until the person presses a button. Same card as `swarmhub-herdr propose-email`. Allowed for bots granted `draft_only`, `send_only`, `read_draft`, or `read_send`.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "Comma-separated recipient email address(es)." },
                "subject": { "type": "string", "description": "Single-line plain-text subject (max 240 bytes). Required for new drafts; for replies with thread_id, preserves the thread's subject." },
                "body": { "type": "string", "description": "Plain-text email body (max 24 KiB)." },
                "cc": { "type": "string", "description": "Optional comma-separated CC address(es)." },
                "bcc": { "type": "string", "description": "Optional comma-separated BCC address(es)." },
                "in_reply_to": { "type": "string", "description": "Optional RFC-2822 Message-ID (<id@domain>) to reply to (required when thread_id is set without read access)." },
                "thread_id": { "type": "string", "description": "Optional Gmail thread ID to reply in; both Save as draft and Send keep the email in this thread." },
                "account": { "type": "string", "description": "Optional Gmail email, label, or account ID (required when multiple draft-capable accounts are granted)." }
            },
            "required": ["to", "body"],
            "additionalProperties": false
        }
    })
}

pub(crate) fn mcp_send_definition() -> Value {
    json!({
        "name": "gmail_send",
        "description": "Send a plain-text email at once, without review (to propose or draft one, use `gmail_draft`). Sends from a connected Gmail account granted `send_only` or `read_send` to this bot (rate-limited, deduplicated, and durably audited). Requires gmail.send OAuth scope.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "Comma-separated recipient email address(es)." },
                "subject": { "type": "string", "description": "Single-line plain-text subject (max 240 bytes)." },
                "body": { "type": "string", "description": "Plain-text email body (max 24 KiB)." },
                "cc": { "type": "string", "description": "Optional comma-separated CC address(es)." },
                "bcc": { "type": "string", "description": "Optional comma-separated BCC address(es)." },
                "in_reply_to": { "type": "string", "description": "Optional RFC-2822 Message-ID (<id@domain>) to reply to." },
                "thread_id": { "type": "string", "description": "Optional Gmail thread ID to attach this message to." },
                "account": { "type": "string", "description": "Optional Gmail email, label, or account ID (required when multiple send accounts are granted)." },
                "idempotency_key": { "type": "string", "description": "Optional unique key to deduplicate retries safely." }
            },
            "required": ["to", "subject", "body"],
            "additionalProperties": false
        }
    })
}

pub(crate) fn mcp_definitions_for_caps(
    can_read: bool,
    can_draft: bool,
    can_send_direct: bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    if can_read {
        out.extend(mcp_definitions());
    }
    if can_draft {
        out.push(mcp_draft_definition());
    }
    if can_send_direct {
        out.push(mcp_send_definition());
    }
    out
}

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
        "gmail_draft" => {
            let subject = match args.get("subject") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_str()
                        .ok_or_else(|| "Argument `subject` must be a string.".to_owned())?
                        .to_owned(),
                ),
            };
            Ask::Draft {
                to: req_str("to")?,
                subject,
                body: req_str("body")?,
                cc: opt_str("cc"),
                bcc: opt_str("bcc"),
                in_reply_to: opt_str("in_reply_to"),
                thread_id: opt_str("thread_id"),
                account: opt_str("account"),
            }
        }
        "gmail_send" => Ask::Send {
            to: req_str("to")?,
            subject: req_str("subject")?,
            body: req_str("body")?,
            cc: opt_str("cc"),
            bcc: opt_str("bcc"),
            in_reply_to: opt_str("in_reply_to"),
            thread_id: opt_str("thread_id"),
            account: opt_str("account"),
            idempotency_key: opt_str("idempotency_key"),
        },
        _ => return Ok(None),
    };
    Ok(Some(ask))
}

// =============================================================================
// CLI Subcommand: `swarmhub-herdr gmail search|read|thread|wait-code|send`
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
    let mut to = None;
    let mut subject = None;
    let mut body = None;
    let mut cc = None;
    let mut bcc = None;
    let mut in_reply_to = None;
    let mut thread_id = None;
    let mut idempotency_key = None;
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
            "--to" => {
                to = Some(iter.next().ok_or("Missing value after --to.")?.clone());
            }
            "--subject" => {
                subject = Some(iter.next().ok_or("Missing value after --subject.")?.clone());
            }
            "--body" => {
                body = Some(iter.next().ok_or("Missing value after --body.")?.clone());
            }
            "--cc" => {
                cc = Some(iter.next().ok_or("Missing value after --cc.")?.clone());
            }
            "--bcc" => {
                bcc = Some(iter.next().ok_or("Missing value after --bcc.")?.clone());
            }
            "--in-reply-to" => {
                in_reply_to = Some(iter.next().ok_or("Missing value after --in-reply-to.")?.clone());
            }
            "--thread-id" => {
                thread_id = Some(iter.next().ok_or("Missing value after --thread-id.")?.clone());
            }
            "--idempotency-key" => {
                idempotency_key =
                    Some(iter.next().ok_or("Missing value after --idempotency-key.")?.clone());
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
        "draft" => {
            if !positional.is_empty() {
                return Err("Usage: swarmhub-herdr gmail draft --to ADDR [--subject TEXT] --body TEXT [--cc ADDR] [--bcc ADDR] [--in-reply-to MSG_ID] [--thread-id ID] [--account ACCOUNT]".into());
            }
            if idempotency_key.is_some() {
                return Err("Unknown flag `--idempotency-key` for `gmail draft`.".into());
            }
            Ask::Draft {
                to: to.ok_or("Missing required --to flag for `gmail draft`.")?,
                subject,
                body: body.ok_or("Missing required --body flag for `gmail draft`.")?,
                cc,
                bcc,
                in_reply_to,
                thread_id,
                account,
            }
        }
        "send" => {
            if !positional.is_empty() {
                return Err("Usage: swarmhub-herdr gmail send --to ADDR --subject TEXT --body TEXT [--cc ADDR] [--bcc ADDR] [--in-reply-to MSG_ID] [--thread-id ID] [--account ACCOUNT] [--idempotency-key KEY]".into());
            }
            Ask::Send {
                to: to.ok_or("Missing required --to flag for `gmail send`.")?,
                subject: subject.ok_or("Missing required --subject flag for `gmail send`.")?,
                body: body.ok_or("Missing required --body flag for `gmail send`.")?,
                cc,
                bcc,
                in_reply_to,
                thread_id,
                account,
                idempotency_key,
            }
        }
        other => {
            return Err(format!(
                "Unknown gmail subcommand `{other}`. Use: search, read, thread, wait-code, draft, send."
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
            "alex@example.com",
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
                sender: "alex@example.com".into(),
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
        assert!(decoded_raw.contains("From: alex@example.com"));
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

        // Bulk-set multiple bots to draft_only while keeping Chief at read_draft.
        let bulk_bytes = http
            .put(format!("{base}/api/integrations/gmail/accounts/acc_send/grants"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(
                json!({
                    "grants": [
                        { "bot_name": "Ops", "access": "draft_only" },
                        { "bot_name": "Reactor", "access": "draft_only" }
                    ]
                })
                .to_string(),
            )
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let bulk_res: Value = serde_json::from_slice(&bulk_bytes).unwrap();
        let grants = bulk_res["grants"].as_array().unwrap();
        assert_eq!(grants.len(), 3);
        assert_eq!(grants[0], json!({ "bot_name": "Chief", "access": "read_draft" }));
        assert_eq!(grants[1], json!({ "bot_name": "Ops", "access": "draft_only" }));
        assert_eq!(grants[2], json!({ "bot_name": "Reactor", "access": "draft_only" }));

        server.abort();
    }

    #[test]
    fn decode_html_entities_handles_multibyte_utf8_straddling_byte_12() {
        // Polish 'ś' (2 bytes) at bytes 11..13 after '&' (straddles byte index 12)
        let polish_straddle = "&1234567890ś";
        assert_eq!(decode_html_entities(polish_straddle), polish_straddle);
        let polish_with_semi = "&1234567890ś;";
        assert_eq!(decode_html_entities(polish_with_semi), polish_with_semi);

        // Object replacement character '\u{fffc}' (3 bytes) at bytes 10..13 after '&'
        let fffc_straddle = "&123456789\u{fffc}";
        assert_eq!(decode_html_entities(fffc_straddle), fffc_straddle);
        let fffc_with_semi = "&123456789\u{fffc};";
        assert_eq!(decode_html_entities(fffc_with_semi), fffc_with_semi);
        let fffc_straddle_11 = "&1234567890\u{fffc}";
        assert_eq!(decode_html_entities(fffc_straddle_11), fffc_straddle_11);

        // Valid entities before and after multibyte UTF-8 text and straddling '&' sequences
        let mixed = "Zażółć &amp; gęślą &lt;jaźń&gt; &#39;test&#x27; \u{fffc} &1234567890ś &amp; &123456789\u{fffc} &#X27;ok&#39;";
        assert_eq!(
            decode_html_entities(mixed),
            "Zażółć & gęślą <jaźń> 'test' \u{fffc} &1234567890ś & &123456789\u{fffc} 'ok'"
        );
    }

    #[test]
    fn migration_v159_preserves_existing_grants_and_allows_draft_only() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let scripts = crate::history::migrations();
        for script in scripts
            .iter()
            .take_while(|s| crate::history::declared_version(s).unwrap() <= 158)
        {
            db.execute_batch(script).unwrap();
        }
        let pre_version: usize = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pre_version, 158);

        db.execute(
            "INSERT INTO gmail_accounts (id, email, label, scopes, enabled, vault_token_key, created_ms, updated_ms)
             VALUES ('acc_mig', 'alex@example.com', 'Primary', 'read_send', 1, 'gmail token acc_mig', 1, 1)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES
             ('acc_mig', 'Comms', 'read_draft', 10),
             ('acc_mig', 'Scout', 'read', 20),
             ('acc_mig', 'Muted', 'none', 30)",
            [],
        )
        .unwrap();
        // Before v159, 'draft_only' is rejected by the old CHECK constraint.
        assert!(
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc_mig', 'Reactor', 'draft_only', 40)",
                [],
            )
            .is_err()
        );

        crate::history::migrate(&db, None).unwrap();
        let post_version: usize = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(post_version, crate::history::latest_version());
        assert!(post_version >= 159);

        // Existing grants are preserved verbatim.
        let preserved = account_grants(&db, "acc_mig").unwrap();
        assert_eq!(
            preserved,
            vec![
                BotGrantView { bot_name: "Comms".into(), access: "read_draft".into() },
                BotGrantView { bot_name: "Muted".into(), access: "none".into() },
                BotGrantView { bot_name: "Scout".into(), access: "read".into() },
            ]
        );

        // 'draft_only', 'send_only', and 'read_send' are now accepted, while unknown values remain rejected.
        for (bot, access) in [
            ("Reactor", "draft_only"),
            ("Sender", "send_only"),
            ("Executive", "read_send"),
        ] {
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc_mig', ?1, ?2, 40)",
                params![bot, access],
            )
            .unwrap();
        }
        assert!(
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc_mig', 'BadBot', 'admin', 50)",
                [],
            )
            .is_err()
        );
    }

    #[test]
    fn grant_access_capabilities_mcp_exposure_and_prompt_hints() {
        assert!(!GrantAccess::None.can_read() && !GrantAccess::None.can_draft() && !GrantAccess::None.can_send_direct());
        assert!(GrantAccess::Read.can_read() && !GrantAccess::Read.can_draft() && !GrantAccess::Read.can_send_direct());
        assert!(!GrantAccess::DraftOnly.can_read() && GrantAccess::DraftOnly.can_draft() && !GrantAccess::DraftOnly.can_send_direct());
        assert!(!GrantAccess::SendOnly.can_read() && GrantAccess::SendOnly.can_draft() && GrantAccess::SendOnly.can_send_direct());
        assert!(GrantAccess::ReadDraft.can_read() && GrantAccess::ReadDraft.can_draft() && !GrantAccess::ReadDraft.can_send_direct());
        assert!(GrantAccess::ReadSend.can_read() && GrantAccess::ReadSend.can_draft() && GrantAccess::ReadSend.can_send_direct());
        assert_eq!(GrantAccess::parse("draft_only"), Some(GrantAccess::DraftOnly));
        assert_eq!(GrantAccess::parse("send_only"), Some(GrantAccess::SendOnly));
        assert_eq!(GrantAccess::parse("read_send"), Some(GrantAccess::ReadSend));
        assert!(mcp_definitions_for_caps(false, false, false).is_empty());
        assert_eq!(mcp_definitions_for_caps(true, false, false).len(), 4);
        assert_eq!(mcp_definitions_for_caps(false, true, false).len(), 1);
        assert_eq!(mcp_definitions_for_caps(false, true, false)[0]["name"], "gmail_draft");
        assert_eq!(mcp_definitions_for_caps(false, false, true).len(), 1);
        assert_eq!(mcp_definitions_for_caps(false, false, true)[0]["name"], "gmail_send");
        assert_eq!(mcp_definitions_for_caps(true, true, true).len(), 6);

        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_account(&history, &vault, "acc_main", "alex@example.com", "Personal", "read_send_compose", true);

        seed_grant(&history, "acc_main", "Drafter", "draft_only");
        seed_grant(&history, "acc_main", "Sender", "send_only");
        seed_grant(&history, "acc_main", "Reader", "read");
        seed_grant(&history, "acc_main", "Comms", "read_draft");
        seed_grant(&history, "acc_main", "Exec", "read_send");
        seed_grant(&history, "acc_main", "Blocked", "none");

        let db = history.db().unwrap();
        for (id, name, launch) in [
            ("b-draft", "Drafter", "launch-drafter-0001"),
            ("b-send", "Sender", "launch-sender-0001"),
            ("b-read", "Reader", "launch-reader-0001"),
            ("b-comms", "Comms", "launch-comms-0001"),
            ("b-exec", "Exec", "launch-exec-0001"),
            ("b-none", "Blocked", "launch-blocked-0001"),
        ] {
            db.execute(
                "INSERT INTO bots(id, name, agent_name, main, template, instructions, noted_launch, created_ms, updated_ms)
                 VALUES (?1, ?2, ?2, 0, 'claude', '', ?3, 1000, 1000)",
                params![id, name, launch],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms, launch_key)
                 VALUES ('c1', ?1, 1, ?2, 'task', 'sent', 'task', 'd', 1, ?3)",
                params![id, name, launch],
            )
            .unwrap();
        }

        // MCP capability exposure across all 6 tiers.
        assert_eq!(gmail_mcp_caps_for_launch(&db, "launch-blocked-0001"), (false, false, false));
        assert_eq!(gmail_mcp_caps_for_launch(&db, "launch-drafter-0001"), (false, true, false));
        assert_eq!(gmail_mcp_caps_for_launch(&db, "launch-sender-0001"), (false, true, true));
        assert_eq!(gmail_mcp_caps_for_launch(&db, "launch-reader-0001"), (true, false, false));
        assert_eq!(gmail_mcp_caps_for_launch(&db, "launch-comms-0001"), (true, true, false));
        assert_eq!(gmail_mcp_caps_for_launch(&db, "launch-exec-0001"), (true, true, true));

        // Prompt hints accurately describe capabilities.
        let draft_hint = prompt_hint_for_bot(&db, "Drafter", Some("b-draft"), "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(draft_hint.contains("propose-email"), "{draft_hint}");
        assert!(draft_hint.contains("cannot read or search Gmail"), "{draft_hint}");
        assert!(!draft_hint.contains("`gmail_send`"), "{draft_hint}");
        assert!(draft_hint.contains("`gmail_draft`") && draft_hint.contains("Save as draft in Gmail or Send"), "{draft_hint}");
        assert!(draft_hint.contains("Never write an email as a fenced `draft` block"), "{draft_hint}");

        let send_hint = prompt_hint_for_bot(&db, "Sender", Some("b-send"), "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(send_hint.contains("`gmail_send`"), "{send_hint}");
        assert!(send_hint.contains("cannot read or search Gmail"), "{send_hint}");

        let read_hint = prompt_hint_for_bot(&db, "Reader", Some("b-read"), "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(read_hint.contains("gmail_search"), "{read_hint}");
        assert!(read_hint.contains("cannot send or propose outgoing emails"), "{read_hint}");

        let exec_hint = prompt_hint_for_bot(&db, "Exec", Some("b-exec"), "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(exec_hint.contains("gmail_search"), "{exec_hint}");
        assert!(exec_hint.contains("`gmail_send`"), "{exec_hint}");

        assert!(
            prompt_hint_for_bot(&db, "Blocked", Some("b-none"), "swarmhub-herdr")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn draft_only_allows_propose_and_signed_send_while_strictly_denying_all_reads() {
        const WORKSPACE: &str = "ws-draft-only-matrix";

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

        let api_hits = Arc::new(AtomicUsize::new(0));
        let read_hits = api_hits.clone();
        let sent_payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_capture = sent_payloads.clone();

        let mock_app = Router::new()
            .route(
                "/gmail/v1/users/me/messages",
                get(move || {
                    let read_hits = read_hits.clone();
                    async move {
                        read_hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "messages": [{ "id": "m1", "threadId": "t1" }] }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/{id}",
                get({
                    let read_hits = api_hits.clone();
                    move || {
                        let read_hits = read_hits.clone();
                        async move {
                            read_hits.fetch_add(1, Ordering::SeqCst);
                            Json(json!({
                                "id": "m1",
                                "threadId": "t1",
                                "snippet": "Code is 123456",
                                "payload": {
                                    "mimeType": "text/plain",
                                    "headers": [
                                        { "name": "From", "value": "alerts@example.com" },
                                        { "name": "To", "value": "alex@example.com" },
                                        { "name": "Subject", "value": "Secret" },
                                        { "name": "Date", "value": "Mon, 1 Jan 2026 10:00:00 +0000" }
                                    ],
                                    "body": { "size": 14, "data": URL_SAFE_NO_PAD.encode(b"Code is 123456") }
                                }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/threads/{id}",
                get({
                    let read_hits = api_hits.clone();
                    move || {
                        let read_hits = read_hits.clone();
                        async move {
                            read_hits.fetch_add(1, Ordering::SeqCst);
                            Json(json!({ "id": "t1", "messages": [] }))
                        }
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/send",
                post(move |Json(body): Json<Value>| {
                    let sent_capture = sent_capture.clone();
                    async move {
                        sent_capture.lock().unwrap().push(body);
                        Json(json!({ "id": "gmail-draftonly-sent-01", "threadId": "t_do" }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });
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

        seed_account(&history, &vault, "acc_k", "alex@example.com", "Alex", "read_send", true);
        seed_grant(&history, "acc_k", "DraftBot", "draft_only");
        seed_grant(&history, "acc_k", "ReadBot", "read");
        seed_grant(&history, "acc_k", "FullBot", "read_draft");
        seed_grant(&history, "acc_k", "NoneBot", "none");

        // Register bots and journal launches for propose-email tests.
        {
            let db = history.db().unwrap();
            for (id, name, launch) in [
                ("id-draft", "DraftBot", "launch-draftbot"),
                ("id-read", "ReadBot", "launch-readbot"),
                ("id-full", "FullBot", "launch-fullbot"),
                ("id-none", "NoneBot", "launch-nonebot"),
            ] {
                db.execute(
                    "INSERT INTO bots(id, name, agent_name, main, template, instructions, noted_launch, created_ms, updated_ms)
                     VALUES (?1, ?2, ?2, 0, 'claude', '', ?3, 1000, 1000)",
                    params![id, name, launch],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,detail,at_ms,launch_key)
                     VALUES ('c1', ?1, 1, ?2, 'task', 'sent', 'task', 'd', 1, ?3)",
                    params![id, name, launch],
                )
                .unwrap();
            }
        }

        // 1) DraftBot (draft_only) is STRICTLY DENIED on all four read operations with ZERO Gmail API hits!
        for ask in [
            Ask::Search { query: "invoice".into(), account: None, limit: Some(5) },
            Ask::Read { message_id: "m1".into(), account: None },
            Ask::Thread { thread_id: "t1".into(), account: None },
            Ask::WaitCode {
                from: None,
                account: None,
                since_secs: Some(60),
                pattern: None,
                timeout_secs: Some(1),
                poll_secs: Some(1),
            },
        ] {
            let err = execute_bot_ask(&history, Some(&vault), &api, "DraftBot", Some("id-draft"), ask)
                .await
                .unwrap_err();
            assert!(err.contains("draft_only"), "expected draft_only error, got: {err}");
        }
        // Also denied when explicitly targeting the account by email or label.
        let explicit_err = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "DraftBot",
            Some("id-draft"),
            Ask::Search { query: "invoice".into(), account: Some("alex@example.com".into()), limit: None },
        )
        .await
        .unwrap_err();
        assert!(explicit_err.contains("draft_only"), "{explicit_err}");
        // NoneBot is also strictly denied on reads.
        assert!(
            execute_bot_ask(
                &history,
                Some(&vault),
                &api,
                "NoneBot",
                Some("id-none"),
                Ask::Search { query: "invoice".into(), account: None, limit: None },
            )
            .await
            .is_err()
        );
        assert_eq!(api_hits.load(Ordering::SeqCst), 0, "denied bots must never hit Gmail API");

        // 2) ReadBot (read) and FullBot (read_draft) CAN read.
        let read_res = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ReadBot",
            Some("id-read"),
            Ask::Search { query: "invoice".into(), account: None, limit: Some(5) },
        )
        .await
        .unwrap();
        assert_eq!(read_res["account"], "alex@example.com");
        let full_res = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "FullBot",
            Some("id-full"),
            Ask::Read { message_id: "m1".into(), account: None },
        )
        .await
        .unwrap();
        assert_eq!(full_res["account"], "alex@example.com");

        // 3) propose-email matrix:
        //    - DraftBot (draft_only) -> ALLOWED
        //    - FullBot (read_draft)  -> ALLOWED
        //    - ReadBot (read)        -> DENIED
        //    - NoneBot (none)        -> DENIED
        let draft_json = json!({
            "to": "vendor@example.com",
            "subject": "Quote request",
            "body": "Please send an updated quote."
        })
        .to_string();
        {
            let mut db = history.db().unwrap();
            assert_eq!(
                crate::email_drafts::publish_for_launch(&mut db, "launch-draftbot", &draft_json)
                    .unwrap(),
                true
            );
            assert_eq!(
                crate::email_drafts::publish_for_launch(&mut db, "launch-fullbot", &draft_json)
                    .unwrap(),
                true
            );
            let read_propose_err =
                crate::email_drafts::publish_for_launch(&mut db, "launch-readbot", &draft_json)
                    .unwrap_err();
            assert!(read_propose_err.contains("read"), "{read_propose_err}");
            assert!(read_propose_err.contains("draft_only"), "{read_propose_err}");

            let none_propose_err =
                crate::email_drafts::publish_for_launch(&mut db, "launch-nonebot", &draft_json)
                    .unwrap_err();
            assert!(none_propose_err.contains("draft_only"), "{none_propose_err}");
        }

        // 4) DraftBot's proposed email: ZERO autonomous send without human signed approval;
        //    WITH human signed approval it sends cleanly via Gmail API!
        let (draft_msg_id, draft_version) = {
            let mut db = history.db().unwrap();
            let msg_id: i64 = db
                .query_row(
                    "SELECT message FROM email_drafts WHERE launch = 'launch-draftbot'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            let version = outbound::stage_legacy(
                &tx,
                msg_id,
                "id-draft",
                0,
                Payload::Email(Email {
                    sender: "alex@example.com".into(),
                    to: vec!["vendor@example.com".into()],
                    cc: vec![],
                    bcc: vec![],
                    subject: "Quote request".into(),
                    in_reply_to: None,
                    thread_id: None,
                    body: "Please send an updated quote.".into(),
                }),
            )
            .unwrap();
            tx.commit().unwrap();
            (msg_id, version)
        };
        assert!(draft_msg_id > 0);

        // Unapproved send MUST fail (zero autonomous send!).
        assert!(
            send_approved_email_with_api(
                &history,
                &vault,
                &api,
                &draft_version.park.id,
                "<draftonly-unapproved@outbound.swarmhub.invalid>",
                1_700_000_000_000,
            )
            .await
            .is_err()
        );
        assert!(sent_payloads.lock().unwrap().is_empty());

        // Sign operator approval -> send succeeds for DraftBot (draft_only)!
        let fp_dir = tempfile::tempdir().unwrap();
        let fixture = crate::fleet_policy::tests::Fixture::new(fp_dir.path(), WORKSPACE, false);
        let signed = fixture.sign_decision(envelope(
            WORKSPACE,
            Principal::Operator,
            Purpose::AuthorizeOutbound,
            Target::Park {
                park: ParkPin {
                    id: draft_version.park.id.clone(),
                    revision: format!("{}-{}", draft_version.draft_id, draft_version.version),
                    manifest_digest: draft_version.park.manifest_digest.clone(),
                },
                policy: policy(1, vec![]).reference().unwrap(),
            },
            "nonce-draftonly-1",
        ));
        let signed_json = serde_json::to_string(&signed).unwrap();
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO outbound_approvals(park_id,workspace,nonce,signed,recorded_ms)
                 VALUES(?1,?2,?3,?4,?5)",
                params![draft_version.park.id, WORKSPACE, "nonce-draftonly-1", signed_json, now()],
            )
            .unwrap();
        }

        let reply = send_approved_email_with_api(
            &history,
            &vault,
            &api,
            &draft_version.park.id,
            "<draftonly-approved@outbound.swarmhub.invalid>",
            1_700_000_000_000,
        )
        .await
        .unwrap();
        match reply {
            outbound_gmail::SendReply::Response { status: 200, id } => {
                assert_eq!(id.as_deref(), Some("gmail-draftonly-sent-01"));
            }
            other => panic!("expected 200 Accepted, got {other:?}"),
        }
        assert_eq!(sent_payloads.lock().unwrap().len(), 1);

        // 5) If ReadBot (read only) somehow had a staged draft, send_approved_email_with_api rejects it too!
        let read_version = {
            let mut db = history.db().unwrap();
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            let msg_row: i64 = tx
                .query_row(
                    "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,detail,at_ms,launch_key)
                     VALUES ('c1','id-read',2,'ReadBot','reply','received','draft','Email draft',2,NULL) RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            tx.execute(
                "INSERT INTO email_drafts(message,launch,recipients,subject,body,fingerprint)
                 VALUES(?1,'launch-readbot','vendor@example.com','Blocked','Should not send.',X'02')",
                [msg_row],
            )
            .unwrap();
            let v = outbound::stage_legacy(
                &tx,
                msg_row,
                "id-read",
                0,
                Payload::Email(Email {
                    sender: "alex@example.com".into(),
                    to: vec!["vendor@example.com".into()],
                    cc: vec![],
                    bcc: vec![],
                    subject: "Blocked".into(),
                    in_reply_to: None,
                    thread_id: None,
                    body: "Should not send.".into(),
                }),
            )
            .unwrap();
            let signed_read = fixture.sign_decision(envelope(
                WORKSPACE,
                Principal::Operator,
                Purpose::AuthorizeOutbound,
                Target::Park {
                    park: ParkPin {
                        id: v.park.id.clone(),
                        revision: format!("{}-{}", v.draft_id, v.version),
                        manifest_digest: v.park.manifest_digest.clone(),
                    },
                    policy: policy(1, vec![]).reference().unwrap(),
                },
                "nonce-readbot-blocked",
            ));
            tx.execute(
                "INSERT INTO outbound_approvals(park_id,workspace,nonce,signed,recorded_ms)
                 VALUES(?1,?2,?3,?4,?5)",
                params![
                    v.park.id,
                    WORKSPACE,
                    "nonce-readbot-blocked",
                    serde_json::to_string(&signed_read).unwrap(),
                    now()
                ],
            )
            .unwrap();
            tx.commit().unwrap();
            v
        };
        assert!(
            send_approved_email_with_api(
                &history,
                &vault,
                &api,
                &read_version.park.id,
                "<readbot-blocked@outbound.swarmhub.invalid>",
                1_700_000_000_000,
            )
            .await
            .is_err()
        );
        assert_eq!(sent_payloads.lock().unwrap().len(), 1);

        server.abort();
    }

    #[tokio::test]
    async fn direct_send_six_tier_enforcement_idempotency_rate_limit_audit_and_http_403() {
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

        let read_hits = Arc::new(AtomicUsize::new(0));
        let send_hits = Arc::new(AtomicUsize::new(0));
        let send_hits_c = send_hits.clone();
        let read_hits_c = read_hits.clone();

        let mock_app = Router::new()
            .route(
                "/gmail/v1/users/me/messages",
                get(move || {
                    let read_hits_c = read_hits_c.clone();
                    async move {
                        read_hits_c.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "messages": [{ "id": "m1", "threadId": "t1" }] }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/send",
                post(move |Json(_body): Json<Value>| {
                    let send_hits_c = send_hits_c.clone();
                    async move {
                        let n = send_hits_c.fetch_add(1, Ordering::SeqCst) + 1;
                        Json(json!({ "id": format!("gmail-direct-{n}"), "threadId": "t_dir" }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });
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

        seed_account(&history, &vault, "acc_live", "alex@example.com", "Alex", "read_send", true);
        seed_account(&history, &vault, "acc_ro", "ro@example.com", "RO", "readonly", true);

        seed_grant(&history, "acc_live", "NoneBot", "none");
        seed_grant(&history, "acc_live", "ReadBot", "read");
        seed_grant(&history, "acc_live", "DraftBot", "draft_only");
        seed_grant(&history, "acc_live", "SendOnlyBot", "send_only");
        seed_grant(&history, "acc_live", "ReadDraftBot", "read_draft");
        seed_grant(&history, "acc_live", "ReadSendBot", "read_send");
        seed_grant(&history, "acc_ro", "ScopeBlockedBot", "send_only");

        let make_send = |key: &str| Ask::Send {
            to: "partner@example.com".into(),
            subject: format!("Update {key}"),
            body: format!("Automated update {key}."),
            cc: None,
            bcc: None,
            in_reply_to: None,
            thread_id: None,
            account: Some("alex@example.com".into()),
            idempotency_key: Some(key.into()),
        };

        // 1) none, read, draft_only, read_draft MUST ALL be denied direct gmail_send!
        for bot in ["NoneBot", "ReadBot", "DraftBot", "ReadDraftBot", "StrangerBot"] {
            let err = execute_bot_ask(&history, Some(&vault), &api, bot, None, make_send("k-denied"))
                .await
                .unwrap_err();
            assert!(err.contains("denied"), "expected denial for {bot}, got: {err}");
        }
        // Account without gmail.send OAuth scope MUST fail closed even with send_only grant!
        let ro_err = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ScopeBlockedBot",
            None,
            Ask::Send {
                to: "partner@example.com".into(),
                subject: "Blocked".into(),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("ro@example.com".into()),
                idempotency_key: Some("k-ro".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(ro_err.contains("read-only"), "{ro_err}");
        assert_eq!(send_hits.load(Ordering::SeqCst), 0);

        // 2) send_only MUST strictly deny ALL 4 read operations!
        for ask in [
            Ask::Search { query: "invoice".into(), account: None, limit: Some(5) },
            Ask::Read { message_id: "m1".into(), account: None },
            Ask::Thread { thread_id: "t1".into(), account: None },
            Ask::WaitCode {
                from: None,
                account: None,
                since_secs: Some(60),
                pattern: None,
                timeout_secs: Some(1),
                poll_secs: Some(1),
            },
        ] {
            let err = execute_bot_ask(&history, Some(&vault), &api, "SendOnlyBot", None, ask)
                .await
                .unwrap_err();
            assert!(err.contains("send_only"), "expected send_only denial, got: {err}");
        }
        assert_eq!(read_hits.load(Ordering::SeqCst), 0);

        // 3) send_only succeeds on direct send, persists durable SQLite audit receipt, and deduplicates retries!
        let first = execute_bot_ask(&history, Some(&vault), &api, "SendOnlyBot", Some("bot-so"), make_send("idem-1"))
            .await
            .unwrap();
        assert_eq!(first["sent"], true);
        assert_eq!(first["deduplicated"], false);
        assert_eq!(first["provider_message_id"], "gmail-direct-1");
        assert_eq!(send_hits.load(Ordering::SeqCst), 1);

        // Retry with same idempotency key returns existing receipt with ZERO extra Gmail API calls!
        let retry = execute_bot_ask(&history, Some(&vault), &api, "SendOnlyBot", Some("bot-so"), make_send("idem-1"))
            .await
            .unwrap();
        assert_eq!(retry["sent"], true);
        assert_eq!(retry["deduplicated"], true);
        assert_eq!(retry["audit_id"], first["audit_id"]);
        assert_eq!(retry["provider_message_id"], "gmail-direct-1");
        assert_eq!(send_hits.load(Ordering::SeqCst), 1);

        // Verify durable audit row in gmail_direct_sends.
        {
            let db = history.db().unwrap();
            let (sender_email, bot_name, recipients, subject, provider_id, status): (
                String, String, String, String, String, String,
            ) = db
                .query_row(
                    "SELECT sender_email, bot_name, recipients, subject, provider_message_id, status
                     FROM gmail_direct_sends WHERE id = ?1",
                    [first["audit_id"].as_i64().unwrap()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .unwrap();
            assert_eq!(sender_email, "alex@example.com");
            assert_eq!(bot_name, "SendOnlyBot");
            assert_eq!(recipients, "to: partner@example.com");
            assert_eq!(subject, "Update idem-1");
            assert_eq!(provider_id, "gmail-direct-1");
            assert_eq!(status, "sent");
            assert_eq!(first["to"], json!(["partner@example.com"]));
            assert_eq!(first["cc"], json!([]));
            assert_eq!(first["bcc"], json!([]));
            assert_eq!(first["recipients"], "to: partner@example.com");
        }

        // 4) Per-bot/per-mailbox rate cap (20/hour): 19 more unique sends succeed, 21st fails closed!
        for i in 2..=MAX_DIRECT_SENDS_PER_HOUR {
            let res = execute_bot_ask(
                &history,
                Some(&vault),
                &api,
                "SendOnlyBot",
                Some("bot-so"),
                make_send(&format!("idem-{i}")),
            )
            .await
            .unwrap();
            assert_eq!(res["sent"], true);
        }
        assert_eq!(send_hits.load(Ordering::SeqCst), MAX_DIRECT_SENDS_PER_HOUR as usize);
        let rate_err = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "SendOnlyBot",
            Some("bot-so"),
            make_send("idem-overflow"),
        )
        .await
        .unwrap_err();
        assert!(rate_err.contains("rate limit"), "{rate_err}");
        assert_eq!(send_hits.load(Ordering::SeqCst), MAX_DIRECT_SENDS_PER_HOUR as usize);

        // 5) read_send bot has its own separate rate cap AND can BOTH read AND send directly!
        let rs_read = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ReadSendBot",
            None,
            Ask::Search { query: "status".into(), account: None, limit: Some(3) },
        )
        .await
        .unwrap();
        assert_eq!(rs_read["account"], "alex@example.com");
        assert_eq!(read_hits.load(Ordering::SeqCst), 1);

        let rs_send = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ReadSendBot",
            None,
            make_send("rs-1"),
        )
        .await
        .unwrap();
        assert_eq!(rs_send["sent"], true);
        assert_eq!(send_hits.load(Ordering::SeqCst), (MAX_DIRECT_SENDS_PER_HOUR + 1) as usize);

        // 6) HTTP POST /api/integrations/gmail/send fails closed with 403 Forbidden for ungranted/draft_only bots!
        let mut w = crate::steer_turn_tests::test_workspace(_dir.path().join("core.sock"), history);
        w.vault = Some(vault);
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        w.port = ws_listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{}", w.port);
        let token = w.token.clone();
        let app = crate::workspace_router(w);
        let ws_server = tokio::spawn(async move { axum::serve(ws_listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        for bot in ["NoneBot", "ReadBot", "DraftBot", "ReadDraftBot"] {
            let resp = http
                .post(format!("{base}/api/integrations/gmail/send"))
                .bearer_auth(&token)
                .header("Origin", &base)
                .header("Content-Type", "application/json")
                .body(
                    json!({
                        "bot_name": bot,
                        "to": "partner@example.com",
                        "subject": "Blocked",
                        "body": "Must 403"
                    })
                    .to_string(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "expected 403 for {bot}");
        }

        // CLI & MCP parsers support `gmail send` / `gmail_send`.
        assert!(matches!(
            parse_mcp_call(
                "gmail_send",
                &json!({"to": "a@b.com", "subject": "Hi", "body": "Hello", "idempotency_key": "k1"})
            )
            .unwrap(),
            Some(Ask::Send { .. })
        ));
        let cli_args: Vec<String> = [
            "send", "--to", "a@b.com", "--subject", "Hi", "--body", "Hello", "--idempotency-key", "k1",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert!(matches!(parse_cli_args(&cli_args).unwrap(), Some(Ask::Send { .. })));

        ws_server.abort();
        mock_server.abort();
    }

    #[tokio::test]
    async fn direct_send_audit_cc_bcc_case_insensitive_dedup_indexes_and_http_error_mapping() {
        use axum::body::to_bytes;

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

        let send_hits = Arc::new(AtomicUsize::new(0));
        let fail_upstream = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let send_hits_c = send_hits.clone();
        let fail_upstream_c = fail_upstream.clone();

        let mock_app = Router::new().route(
            "/gmail/v1/users/me/messages/send",
            post(move |Json(_body): Json<Value>| {
                let send_hits_c = send_hits_c.clone();
                let fail_upstream_c = fail_upstream_c.clone();
                async move {
                    if fail_upstream_c.load(Ordering::SeqCst) {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": { "message": "temporary outage" } })),
                        )
                            .into_response();
                    }
                    let n = send_hits_c.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        StatusCode::OK,
                        Json(json!({ "id": format!("gmail-audit-{n}"), "threadId": "t_aud" })),
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });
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

        seed_account(&history, &vault, "acc_audit", "ops@example.com", "Ops", "read_send", true);
        seed_account(&history, &vault, "acc_ro", "ro@example.com", "RO", "readonly", true);
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO bots(id, name, agent_name, main, template, instructions, noted_launch, created_ms, updated_ms)
                 VALUES ('bot-comms-id', 'Comms', 'Comms', 0, 'claude', '', 'launch-comms', 1000, 1000)",
                [],
            )
            .unwrap();
        }
        // Grant by bot_id to prove trimmed `bot_name` resolves `bots::of_agent` in `bot_send_with_api`!
        seed_grant(&history, "acc_audit", "bot-comms-id", "send_only");
        seed_grant(&history, "acc_audit", "DraftOnlyBot", "draft_only");
        seed_grant(&history, "acc_ro", "ReadOnlyScopeBot", "send_only");

        // 1) Verify `cc` and `bcc` are persisted in `gmail_direct_sends.recipients` AND returned in receipt,
        //    and padded `bot_name` ("  Comms  ") trims before `bots::of_agent` lookup.
        let resp = bot_send_with_api(
            &history,
            Some(&vault),
            &api,
            BotSendHttp {
                bot_name: "  Comms  ".into(),
                to: "alice@example.com, bob@example.com".into(),
                subject: "Original Subject".into(),
                body: "Hello team.".into(),
                cc: Some("cc1@example.com, cc2@example.com".into()),
                bcc: Some("audit@example.com".into()),
                in_reply_to: None,
                thread_id: None,
                account: Some("ops@example.com".into()),
                idempotency_key: Some("idem-cc-bcc".into()),
            },
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let first: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(first["sent"], true);
        assert_eq!(first["deduplicated"], false);
        assert_eq!(first["bot_name"], "Comms");
        assert_eq!(first["to"], json!(["alice@example.com", "bob@example.com"]));
        assert_eq!(first["cc"], json!(["cc1@example.com", "cc2@example.com"]));
        assert_eq!(first["bcc"], json!(["audit@example.com"]));
        assert_eq!(
            first["recipients"],
            "to: alice@example.com, bob@example.com; cc: cc1@example.com, cc2@example.com; bcc: audit@example.com"
        );
        assert_eq!(first["subject"], "Original Subject");
        assert_eq!(send_hits.load(Ordering::SeqCst), 1);

        {
            let db = history.db().unwrap();
            let (stored_bot, stored_bot_id, stored_recipients, stored_subject): (
                String,
                String,
                String,
                String,
            ) = db
                .query_row(
                    "SELECT bot_name, bot_id, recipients, subject FROM gmail_direct_sends WHERE id = ?1",
                    [first["audit_id"].as_i64().unwrap()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(stored_bot, "Comms");
            assert_eq!(stored_bot_id, "bot-comms-id");
            assert_eq!(
                stored_recipients,
                "to: alice@example.com, bob@example.com; cc: cc1@example.com, cc2@example.com; bcc: audit@example.com"
            );
            assert_eq!(stored_subject, "Original Subject");

            // 2) Verify SQLite uses BOTH case-insensitive expression indexes AND enforces case-insensitive UNIQUE!
            let dedup_plan: String = db
                .query_row(
                    "EXPLAIN QUERY PLAN
                     SELECT id, status, provider_message_id, updated_ms, recipients, subject, bot_name
                     FROM gmail_direct_sends
                     WHERE account_id = 'acc_audit' AND lower(bot_name) = 'comms' AND dedup_key = 'key:x'
                       AND dedup_key IS NOT NULL AND dedup_key != ''",
                    [],
                    |r| r.get(3),
                )
                .unwrap();
            assert!(
                dedup_plan.contains("gmail_direct_sends_dedup_idx"),
                "expected dedup index use, got: {dedup_plan}"
            );
            let rate_plan: String = db
                .query_row(
                    "EXPLAIN QUERY PLAN
                     SELECT COUNT(*) FROM gmail_direct_sends
                     WHERE account_id = 'acc_audit' AND lower(bot_name) = 'comms'
                       AND status IN ('pending', 'sent') AND created_ms >= 0",
                    [],
                    |r| r.get(3),
                )
                .unwrap();
            assert!(
                rate_plan.contains("gmail_direct_sends_rate_idx"),
                "expected rate index use, got: {rate_plan}"
            );

            // Direct duplicate insert with different case ("comms" vs "Comms") MUST violate UNIQUE index!
            let dup_key: String = db
                .query_row(
                    "SELECT dedup_key FROM gmail_direct_sends WHERE id = ?1",
                    [first["audit_id"].as_i64().unwrap()],
                    |r| r.get(0),
                )
                .unwrap();
            let dup_insert = db.execute(
                "INSERT INTO gmail_direct_sends
                 (account_id, sender_email, bot_name, bot_id, recipients, subject, dedup_key, status, created_ms, updated_ms)
                 VALUES ('acc_audit', 'ops@example.com', 'comms', '', 'to: x@y.com', 'Dup', ?1, 'sent', 1000, 1000)",
                [&dup_key],
            );
            assert!(
                dup_insert.is_err(),
                "expected case-insensitive UNIQUE violation on gmail_direct_sends_dedup_idx"
            );
        }

        // 3) Case-insensitive dedup ("Comms" -> "comms") with DIFFERENT replay fields returns ORIGINAL audited fields!
        let replay = execute_direct_send(
            &history,
            &vault,
            &api,
            "comms",
            Some("bot-comms-id"),
            "different@example.com".into(),
            "Spoofed Replay Subject".into(),
            "Different body.".into(),
            Some("othercc@example.com".into()),
            None,
            None,
            None,
            Some("ops@example.com".into()),
            Some("idem-cc-bcc".into()),
        )
        .await
        .unwrap();
        assert_eq!(replay["sent"], true);
        assert_eq!(replay["deduplicated"], true);
        assert_eq!(replay["audit_id"], first["audit_id"]);
        assert_eq!(replay["bot_name"], "Comms");
        assert_eq!(replay["to"], json!(["alice@example.com", "bob@example.com"]));
        assert_eq!(replay["cc"], json!(["cc1@example.com", "cc2@example.com"]));
        assert_eq!(replay["bcc"], json!(["audit@example.com"]));
        assert_eq!(replay["recipients"], first["recipients"]);
        assert_eq!(replay["subject"], "Original Subject");
        assert_eq!(send_hits.load(Ordering::SeqCst), 1);

        // 4) Structured HTTP status mapping in `bot_send_with_api`:
        // 403 Forbidden (permission denial & read-only scope)
        for (bot, acct) in [
            ("DraftOnlyBot", "ops@example.com"),
            ("ReadOnlyScopeBot", "ro@example.com"),
        ] {
            let r = bot_send_with_api(
                &history,
                Some(&vault),
                &api,
                BotSendHttp {
                    bot_name: bot.into(),
                    to: "alice@example.com".into(),
                    subject: "Denied".into(),
                    body: "Body".into(),
                    cc: None,
                    bcc: None,
                    in_reply_to: None,
                    thread_id: None,
                    account: Some(acct.into()),
                    idempotency_key: None,
                },
            )
            .await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "expected 403 for {bot}");
        }

        // 400 Bad Request (validation errors: bad bot_name, bad email address)
        let bad_bot = bot_send_with_api(
            &history,
            Some(&vault),
            &api,
            BotSendHttp {
                bot_name: "   ".into(),
                to: "alice@example.com".into(),
                subject: "Sub".into(),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: None,
                idempotency_key: None,
            },
        )
        .await;
        assert_eq!(bad_bot.status(), StatusCode::BAD_REQUEST);

        let bad_to = bot_send_with_api(
            &history,
            Some(&vault),
            &api,
            BotSendHttp {
                bot_name: "Comms".into(),
                to: "not-an-email".into(),
                subject: "Sub".into(),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("ops@example.com".into()),
                idempotency_key: None,
            },
        )
        .await;
        assert_eq!(bad_to.status(), StatusCode::BAD_REQUEST);

        // 500 Internal Server Error when Vault is not configured
        let no_vault = bot_send_with_api(
            &history,
            None,
            &api,
            BotSendHttp {
                bot_name: "Comms".into(),
                to: "alice@example.com".into(),
                subject: "Sub".into(),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("ops@example.com".into()),
                idempotency_key: None,
            },
        )
        .await;
        assert_eq!(no_vault.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // 502 Bad Gateway on upstream Gmail 503 with clean human-readable message (no Debug formatting!)
        fail_upstream.store(true, Ordering::SeqCst);
        let upstream_resp = bot_send_with_api(
            &history,
            Some(&vault),
            &api,
            BotSendHttp {
                bot_name: "Comms".into(),
                to: "alice@example.com".into(),
                subject: "Outage".into(),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("ops@example.com".into()),
                idempotency_key: Some("idem-outage".into()),
            },
        )
        .await;
        assert_eq!(upstream_resp.status(), StatusCode::BAD_GATEWAY);
        let upstream_json: Value = serde_json::from_slice(
            &to_bytes(upstream_resp.into_body(), 64 * 1024).await.unwrap(),
        )
        .unwrap();
        let detail = upstream_json["detail"].as_str().unwrap();
        assert!(detail.contains("HTTP status 503"), "{detail}");
        assert!(!detail.contains("Response {"), "must not leak Debug format: {detail}");
        fail_upstream.store(false, Ordering::SeqCst);

        // 429 Too Many Requests when per-bot hourly rate limit is reached
        {
            let db = history.db().unwrap();
            let now_ts = now();
            for i in 1..MAX_DIRECT_SENDS_PER_HOUR {
                db.execute(
                    "INSERT INTO gmail_direct_sends
                     (account_id, sender_email, bot_name, bot_id, recipients, subject, dedup_key, status, created_ms, updated_ms)
                     VALUES ('acc_audit', 'ops@example.com', 'comms', 'bot-comms-id', 'to: a@b.com', 'S', ?1, 'sent', ?2, ?2)",
                    params![format!("key:fill-{i}"), now_ts],
                )
                .unwrap();
            }
        }
        let rate_resp = bot_send_with_api(
            &history,
            Some(&vault),
            &api,
            BotSendHttp {
                bot_name: "Comms".into(),
                to: "alice@example.com".into(),
                subject: "Over cap".into(),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("ops@example.com".into()),
                idempotency_key: Some("idem-over-cap".into()),
            },
        )
        .await;
        assert_eq!(rate_resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // 5) Updated CLI usage strings include `send`, `--in-reply-to`, and `--thread-id`.
        let send_usage_err = parse_cli_args(&["send".into(), "extra-pos".into()]).unwrap_err();
        assert!(
            send_usage_err.contains("[--in-reply-to MSG_ID] [--thread-id ID]"),
            "{send_usage_err}"
        );
        let unknown_err = parse_cli_args(&["bogus".into()]).unwrap_err();
        assert!(unknown_err.contains("send"), "{unknown_err}");

        mock_server.abort();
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

    fn seed_webhook_trigger(history: &History, owner_bot: &str, name: &str, config: Value) -> i64 {
        let db = history.db().unwrap();
        let (trigger, _) = triggers::create(
            &db,
            &triggers::CreateTrigger {
                name: name.into(),
                owner_bot: owner_bot.into(),
                source_kind: "webhook".into(),
                config_json: config.to_string(),
                remediation_scope: Some("investigate_only".into()),
                poll_interval_secs: None,
                cooldown_secs: Some(300),
                max_consecutive_failures: None,
                daily_action_cap: None,
                webhook_secret: None,
            },
            now(),
        )
        .unwrap()
        .unwrap();
        trigger.id
    }

    fn trigger_events_for(history: &History, trigger_id: i64) -> Vec<(String, String, String, Value)> {
        let db = history.db().unwrap();
        let mut stmt = db
            .prepare(
                "SELECT dedupe_key, state, summary, payload_json
                 FROM trigger_events
                 WHERE trigger_id = ?1
                 ORDER BY id ASC",
            )
            .unwrap();
        stmt.query_map([trigger_id], |row| {
            let payload_raw: String = row.get(3)?;
            let payload: Value = serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, payload))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    async fn spawn_mock_gmail(app: Router) -> (GmailApi, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");
        let api = GmailApi {
            api_base: base.clone(),
            oauth: OAuthEndpoints {
                token_url: format!("{base}/token"),
                https_only: false,
                ..OAuthEndpoints::default()
            },
        };
        (api, handle)
    }

    #[tokio::test]
    async fn gmail_trigger_poller_first_sync_baseline_saves_history_without_events() {
        let (_scratch, history) = crate::bots::testing::journal(&["Reader"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_base",
            "inbox@example.com",
            "Inbox",
            "readonly",
            true,
        );
        seed_grant(&history, "acc_base", "Reader", "read");
        let trig_id = seed_webhook_trigger(
            &history,
            "Reader",
            "gmail-watch",
            json!({ "accept_sources": ["gmail"] }),
        );

        let history_calls = Arc::new(AtomicUsize::new(0));
        let history_calls_ref = history_calls.clone();
        let app = Router::new()
            .route(
                "/gmail/v1/users/me/profile",
                axum_get(|| async {
                    Json(json!({
                        "emailAddress": "inbox@example.com",
                        "historyId": "9001"
                    }))
                }),
            )
            .route(
                "/gmail/v1/users/me/history",
                axum_get(move || {
                    let history_calls_ref = history_calls_ref.clone();
                    async move {
                        history_calls_ref.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "history": [], "historyId": "9001" }))
                    }
                }),
            );
        let (api, server) = spawn_mock_gmail(app).await;

        poll_enabled_accounts_once(&history, &vault, &api).await;

        assert_eq!(history_calls.load(Ordering::SeqCst), 0);
        let saved: (Option<String>, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT last_history_id, last_error FROM gmail_accounts WHERE id = 'acc_base'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved.0.as_deref(), Some("9001"));
        assert_eq!(saved.1, None);
        assert!(trigger_events_for(&history, trig_id).is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn gmail_trigger_poller_routes_by_read_grants_and_accept_sources_and_skips_non_inbox() {
        let (_scratch, history) = crate::bots::testing::journal(&[
            "Reader",
            "Drafter",
            "Sender",
            "SendOnly",
            "NoneBot",
            "NoGrant",
            "WhatsAppOnly",
        ]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_poll",
            "ops@example.com",
            "Ops",
            "read_send",
            true,
        );
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE gmail_accounts SET last_history_id = '1000' WHERE id = 'acc_poll'",
                [],
            )
            .unwrap();

        seed_grant(&history, "acc_poll", "Reader", "read");
        seed_grant(&history, "acc_poll", "Drafter", "read_draft");
        seed_grant(&history, "acc_poll", "Sender", "read_send");
        seed_grant(&history, "acc_poll", "SendOnly", "send_only");
        seed_grant(&history, "acc_poll", "NoneBot", "none");
        seed_grant(&history, "acc_poll", "WhatsAppOnly", "read");
        // NoGrant intentionally has no row in gmail_bot_grants.

        let t_read = seed_webhook_trigger(
            &history,
            "Reader",
            "t-read",
            json!({ "accept_sources": ["gmail"] }),
        );
        let t_draft = seed_webhook_trigger(
            &history,
            "Drafter",
            "t-draft",
            json!({ "accept_sources": ["gmail"] }),
        );
        let t_send = seed_webhook_trigger(
            &history,
            "Sender",
            "t-send",
            json!({ "filters": [{ "field": "source", "equals": "gmail" }] }),
        );
        let t_send_only = seed_webhook_trigger(
            &history,
            "SendOnly",
            "t-send-only",
            json!({ "accept_sources": ["gmail"] }),
        );
        let t_none = seed_webhook_trigger(
            &history,
            "NoneBot",
            "t-none",
            json!({ "accept_sources": ["gmail"] }),
        );
        let t_no_grant = seed_webhook_trigger(
            &history,
            "NoGrant",
            "t-no-grant",
            json!({ "accept_sources": ["gmail"] }),
        );
        let t_other_source = seed_webhook_trigger(
            &history,
            "WhatsAppOnly",
            "t-wa-only",
            json!({ "accept_sources": ["whatsapp"] }),
        );

        let app = Router::new()
            .route(
                "/gmail/v1/users/me/history",
                axum_get(
                    |axum::extract::Query(q): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move {
                        assert_eq!(q.get("startHistoryId").map(String::as_str), Some("1000"));
                        assert_eq!(q.get("historyTypes").map(String::as_str), Some("messageAdded"));
                        assert_eq!(q.get("labelId").map(String::as_str), Some("INBOX"));
                        if q.get("pageToken").map(String::as_str) == Some("page-2") {
                            return Json(json!({
                                "history": [
                                    {
                                        "id": "1015",
                                        "messagesAdded": [
                                            { "message": { "id": "m_sent_only" } },
                                            { "message": { "id": "m_draft_only" } }
                                        ]
                                    }
                                ],
                                "historyId": "1020"
                            }));
                        }
                        Json(json!({
                            "history": [
                                {
                                    "id": "1010",
                                    "messagesAdded": [
                                        { "message": { "id": "m_inbox_1" } }
                                    ]
                                }
                            ],
                            "nextPageToken": "page-2",
                            "historyId": "1020"
                        }))
                    },
                ),
            )
            .route(
                "/gmail/v1/users/me/messages/{id}",
                axum_get(|Path(id): Path<String>| async move {
                    match id.as_str() {
                        "m_inbox_1" => Json(json!({
                            "id": "m_inbox_1",
                            "threadId": "thr_1",
                            "labelIds": ["INBOX", "UNREAD"],
                            "snippet": "Hello &amp; invoice attached",
                            "internalDate": "1735689600123",
                            "payload": {
                                "headers": [
                                    { "name": "From", "value": "Alice <alice@vendor.test>" },
                                    { "name": "To", "value": "ops@example.com" },
                                    { "name": "Subject", "value": "Invoice #42" },
                                    { "name": "Date", "value": "Wed, 1 Jan 2025 00:00:00 +0000" }
                                ]
                            }
                        })),
                        "m_sent_only" => Json(json!({
                            "id": "m_sent_only",
                            "threadId": "thr_2",
                            "labelIds": ["SENT"],
                            "snippet": "Sent by me",
                            "internalDate": "1735689605000",
                            "payload": { "headers": [] }
                        })),
                        "m_draft_only" => Json(json!({
                            "id": "m_draft_only",
                            "threadId": "thr_3",
                            "labelIds": ["DRAFT"],
                            "snippet": "Work in progress",
                            "internalDate": "1735689606000",
                            "payload": { "headers": [] }
                        })),
                        other => panic!("unexpected message fetch: {other}"),
                    }
                }),
            );
        let (api, server) = spawn_mock_gmail(app).await;

        poll_enabled_accounts_once(&history, &vault, &api).await;

        for tid in [t_read, t_draft, t_send] {
            let events = trigger_events_for(&history, tid);
            assert_eq!(events.len(), 1, "expected 1 event for trigger {tid}");
            let (dedupe, state, summary, payload) = &events[0];
            assert_eq!(dedupe, "gmail:acc_poll:m_inbox_1");
            assert_ne!(state, "suppressed");
            assert!(summary.contains("Invoice #42"), "{summary}");
            assert!(summary.contains("alice@vendor.test"), "{summary}");
            assert_eq!(payload["source"], "gmail");
            assert_eq!(payload["account_id"], "acc_poll");
            assert_eq!(payload["account_email"], "ops@example.com");
            assert_eq!(payload["message_id"], "m_inbox_1");
            assert_eq!(payload["thread_id"], "thr_1");
            assert_eq!(payload["from"], "Alice <alice@vendor.test>");
            assert_eq!(payload["to"], "ops@example.com");
            assert_eq!(payload["subject"], "Invoice #42");
            assert_eq!(payload["date"], "Wed, 1 Jan 2025 00:00:00 +0000");
            assert_eq!(payload["snippet"], "Hello & invoice attached");
            assert_eq!(payload["label_ids"], json!(["INBOX", "UNREAD"]));
            assert_eq!(payload["received_at_ms"], 1_735_689_600_123_i64);
            let serialized = payload.to_string();
            assert!(!serialized.contains("access-acc_poll"));
            assert!(!serialized.contains("refresh-acc_poll"));
            assert!(!serialized.contains("vault_token_key"));
        }

        for denied_tid in [t_send_only, t_none, t_no_grant, t_other_source] {
            assert!(
                trigger_events_for(&history, denied_tid).is_empty(),
                "expected 0 events for denied/non-gmail trigger {denied_tid}"
            );
        }

        let saved_cursor: Option<String> = history
            .db()
            .unwrap()
            .query_row(
                "SELECT last_history_id FROM gmail_accounts WHERE id = 'acc_poll'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_cursor.as_deref(), Some("1020"));

        server.abort();
    }

    #[tokio::test]
    async fn gmail_trigger_poller_404_rebaselines_without_flooding() {
        let (_scratch, history) = crate::bots::testing::journal(&["Reader"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_404",
            "stale@example.com",
            "Stale",
            "readonly",
            true,
        );
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE gmail_accounts SET last_history_id = '500' WHERE id = 'acc_404'",
                [],
            )
            .unwrap();
        seed_grant(&history, "acc_404", "Reader", "read");
        let trig_id = seed_webhook_trigger(
            &history,
            "Reader",
            "gmail-watch",
            json!({ "accept_sources": ["gmail"] }),
        );

        let app = Router::new()
            .route(
                "/gmail/v1/users/me/history",
                axum_get(|| async { (StatusCode::NOT_FOUND, "historyId too old") }),
            )
            .route(
                "/gmail/v1/users/me/profile",
                axum_get(|| async {
                    Json(json!({
                        "emailAddress": "stale@example.com",
                        "historyId": "2500"
                    }))
                }),
            );
        let (api, server) = spawn_mock_gmail(app).await;

        poll_enabled_accounts_once(&history, &vault, &api).await;

        let saved: (Option<String>, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT last_history_id, last_error FROM gmail_accounts WHERE id = 'acc_404'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved.0.as_deref(), Some("2500"));
        assert_eq!(saved.1, None);
        assert!(trigger_events_for(&history, trig_id).is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn gmail_trigger_poller_dedupes_duplicate_message_ids() {
        let (_scratch, history) = crate::bots::testing::journal(&["Reader"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_dup",
            "dup@example.com",
            "Dup",
            "readonly",
            true,
        );
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE gmail_accounts SET last_history_id = '3000' WHERE id = 'acc_dup'",
                [],
            )
            .unwrap();
        seed_grant(&history, "acc_dup", "Reader", "read");
        let trig_id = seed_webhook_trigger(
            &history,
            "Reader",
            "gmail-dup",
            json!({ "accept_sources": ["gmail"] }),
        );

        let msg_fetches = Arc::new(AtomicUsize::new(0));
        let msg_fetches_ref = msg_fetches.clone();
        let app = Router::new()
            .route(
                "/gmail/v1/users/me/history",
                axum_get(|| async {
                    Json(json!({
                        "history": [
                            {
                                "id": "3001",
                                "messagesAdded": [
                                    { "message": { "id": "m_dup" } },
                                    { "message": { "id": "m_dup" } }
                                ]
                            },
                            {
                                "id": "3002",
                                "messagesAdded": [
                                    { "message": { "id": "m_dup" } }
                                ]
                            }
                        ],
                        "historyId": "3005"
                    }))
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/{id}",
                axum_get(move |Path(id): Path<String>| {
                    let msg_fetches_ref = msg_fetches_ref.clone();
                    async move {
                        msg_fetches_ref.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "id": id,
                            "threadId": "thr_dup",
                            "labelIds": ["INBOX", "UNREAD"],
                            "snippet": "Only once please",
                            "internalDate": "1735689700000",
                            "payload": {
                                "headers": [
                                    { "name": "From", "value": "bob@example.com" },
                                    { "name": "To", "value": "dup@example.com" },
                                    { "name": "Subject", "value": "Dedup check" },
                                    { "name": "Date", "value": "Wed, 1 Jan 2025 00:01:40 +0000" }
                                ]
                            }
                        }))
                    }
                }),
            );
        let (api, server) = spawn_mock_gmail(app).await;

        // First poll: 3 occurrences of m_dup across 2 history records -> fetched once, 1 active event.
        poll_enabled_accounts_once(&history, &vault, &api).await;
        assert_eq!(msg_fetches.load(Ordering::SeqCst), 1);
        let events_after_first = trigger_events_for(&history, trig_id);
        assert_eq!(events_after_first.len(), 1);
        assert_eq!(events_after_first[0].0, "gmail:acc_dup:m_dup");
        assert_ne!(events_after_first[0].1, "suppressed");

        // Second poll returning the same m_dup again (e.g. boundary replay) -> suppressed by dedupe_key.
        poll_enabled_accounts_once(&history, &vault, &api).await;
        let events_after_second = trigger_events_for(&history, trig_id);
        let active_count = events_after_second
            .iter()
            .filter(|(_, state, _, _)| state != "suppressed")
            .count();
        assert_eq!(active_count, 1);
        assert_eq!(events_after_second.len(), 2);
        assert_eq!(events_after_second[1].1, "suppressed");

        server.abort();
    }

    #[tokio::test]
    async fn gmail_trigger_poller_trigger_lookup_db_error_does_not_advance_cursor() {
        let (_scratch, history) = crate::bots::testing::journal(&["Reader"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_dberr",
            "dberr@example.com",
            "DbErr",
            "readonly",
            true,
        );
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE gmail_accounts SET last_history_id = '1000' WHERE id = 'acc_dberr'",
                [],
            )
            .unwrap();
            // Force account_has_eligible_gmail_triggers to fail with a SQLite error.
            db.execute("DROP TABLE triggers", []).unwrap();
        }

        let app = Router::new().route(
            "/gmail/v1/users/me/history",
            axum_get(|| async {
                Json(json!({
                    "history": [{
                        "id": "1010",
                        "messagesAdded": [{ "message": { "id": "m_should_not_lose" } }]
                    }],
                    "historyId": "1020"
                }))
            }),
        );
        let (api, server) = spawn_mock_gmail(app).await;

        poll_enabled_accounts_once(&history, &vault, &api).await;

        let saved: (Option<String>, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT last_history_id, last_error FROM gmail_accounts WHERE id = 'acc_dberr'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved.0.as_deref(), Some("1000"));
        assert!(
            saved
                .1
                .as_deref()
                .is_some_and(|e| e.contains("Failed to check Gmail trigger eligibility")),
            "{:?}",
            saved.1
        );

        server.abort();
    }

    #[tokio::test]
    async fn gmail_trigger_poller_scans_past_empty_filtered_history_pages() {
        let (_scratch, history) = crate::bots::testing::journal(&["Reader"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_empty_pages",
            "empty@example.com",
            "EmptyPages",
            "readonly",
            true,
        );
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE gmail_accounts SET last_history_id = '2000' WHERE id = 'acc_empty_pages'",
                [],
            )
            .unwrap();
        seed_grant(&history, "acc_empty_pages", "Reader", "read");
        let trig_id = seed_webhook_trigger(
            &history,
            "Reader",
            "gmail-empty-pages",
            json!({ "accept_sources": ["gmail"] }),
        );

        let app = Router::new()
            .route(
                "/gmail/v1/users/me/history",
                axum_get(
                    |axum::extract::Query(q): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move {
                        match q.get("pageToken").map(String::as_str) {
                            None => Json(json!({ "history": [], "nextPageToken": "p1", "historyId": "2010" })),
                            Some("p1") => Json(json!({ "history": [], "nextPageToken": "p2", "historyId": "2020" })),
                            Some("p2") => Json(json!({ "history": [], "nextPageToken": "p3", "historyId": "2030" })),
                            Some("p3") => Json(json!({ "history": [], "nextPageToken": "p4", "historyId": "2040" })),
                            Some("p4") => Json(json!({ "history": [], "nextPageToken": "p5", "historyId": "2050" })),
                            Some("p5") => Json(json!({ "history": [], "nextPageToken": "p6", "historyId": "2060" })),
                            Some("p6") => Json(json!({ "history": [], "nextPageToken": "p7", "historyId": "2070" })),
                            Some("p7") => Json(json!({
                                "history": [{
                                    "id": "2075",
                                    "messagesAdded": [{ "message": { "id": "m_after_empty" } }]
                                }],
                                "historyId": "2080"
                            })),
                            other => panic!("unexpected pageToken: {other:?}"),
                        }
                    },
                ),
            )
            .route(
                "/gmail/v1/users/me/messages/{id}",
                axum_get(|Path(id): Path<String>| async move {
                    Json(json!({
                        "id": id,
                        "threadId": "thr_empty",
                        "labelIds": ["INBOX", "UNREAD"],
                        "snippet": "After empty pages",
                        "internalDate": "1735689800000",
                        "payload": {
                            "headers": [
                                { "name": "From", "value": "alice@example.com" },
                                { "name": "To", "value": "empty@example.com" },
                                { "name": "Subject", "value": "Found after empty" },
                                { "name": "Date", "value": "Wed, 1 Jan 2025 00:03:20 +0000" }
                            ]
                        }
                    }))
                }),
            );
        let (api, server) = spawn_mock_gmail(app).await;

        poll_enabled_accounts_once(&history, &vault, &api).await;

        let events = trigger_events_for(&history, trig_id);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "gmail:acc_empty_pages:m_after_empty");

        let saved_cursor: Option<String> = history
            .db()
            .unwrap()
            .query_row(
                "SELECT last_history_id FROM gmail_accounts WHERE id = 'acc_empty_pages'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_cursor.as_deref(), Some("2080"));

        server.abort();
    }

    #[tokio::test]
    async fn gmail_trigger_poller_oversized_single_record_advances_cursor() {
        let (_scratch, history) = crate::bots::testing::journal(&["Reader"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_burst",
            "burst@example.com",
            "Burst",
            "readonly",
            true,
        );
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE gmail_accounts SET last_history_id = '4000' WHERE id = 'acc_burst'",
                [],
            )
            .unwrap();
        seed_grant(&history, "acc_burst", "Reader", "read");
        let trig_id = seed_webhook_trigger(
            &history,
            "Reader",
            "gmail-burst",
            json!({ "accept_sources": ["gmail"] }),
        );

        let total_msgs = GMAIL_MAX_MESSAGES_PER_TICK * 2 + 5;
        let messages_added: Vec<Value> = (0..total_msgs)
            .map(|i| json!({ "message": { "id": format!("m_burst_{i}") } }))
            .collect();

        let app = Router::new()
            .route(
                "/gmail/v1/users/me/history",
                axum_get(move || {
                    let messages_added = messages_added.clone();
                    async move {
                        Json(json!({
                            "history": [{
                                "id": "4001",
                                "messagesAdded": messages_added
                            }],
                            "historyId": "4005"
                        }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/{id}",
                axum_get(|Path(id): Path<String>| async move {
                    Json(json!({
                        "id": id,
                        "threadId": "thr_burst",
                        "labelIds": ["INBOX"],
                        "snippet": "Burst",
                        "internalDate": "1735689900000",
                        "payload": { "headers": [{ "name": "Subject", "value": "Burst" }] }
                    }))
                }),
            );
        let (api, server) = spawn_mock_gmail(app).await;

        poll_enabled_accounts_once(&history, &vault, &api).await;

        let events = trigger_events_for(&history, trig_id);
        assert_eq!(events.len(), GMAIL_MAX_MESSAGES_PER_TICK * 2);

        let saved_cursor: Option<String> = history
            .db()
            .unwrap()
            .query_row(
                "SELECT last_history_id FROM gmail_accounts WHERE id = 'acc_burst'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_cursor.as_deref(), Some("4001"));

        server.abort();
    }

    #[tokio::test]
    async fn gmail_trigger_poller_mid_tick_error_preserves_last_completed_record_id() {
        let (_scratch, history) = crate::bots::testing::journal(&["Reader"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_mid_err",
            "miderr@example.com",
            "MidErr",
            "readonly",
            true,
        );
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE gmail_accounts SET last_history_id = '5000' WHERE id = 'acc_mid_err'",
                [],
            )
            .unwrap();
        seed_grant(&history, "acc_mid_err", "Reader", "read");
        let trig_id = seed_webhook_trigger(
            &history,
            "Reader",
            "gmail-mid-err",
            json!({ "accept_sources": ["gmail"] }),
        );

        let app = Router::new()
            .route(
                "/gmail/v1/users/me/history",
                axum_get(|| async {
                    Json(json!({
                        "history": [
                            {
                                "id": "5001",
                                "messagesAdded": [{ "message": { "id": "m_ok" } }]
                            },
                            {
                                "id": "5002",
                                "messagesAdded": [{ "message": { "id": "m_fail" } }]
                            }
                        ],
                        "historyId": "5010"
                    }))
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/{id}",
                axum_get(|Path(id): Path<String>| async move {
                    if id == "m_fail" {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": { "message": "upstream boom" } })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": id,
                            "threadId": "thr_ok",
                            "labelIds": ["INBOX"],
                            "snippet": "Ok msg",
                            "internalDate": "1735690000000",
                            "payload": { "headers": [{ "name": "Subject", "value": "Ok" }] }
                        })),
                    )
                }),
            );
        let (api, server) = spawn_mock_gmail(app).await;

        poll_enabled_accounts_once(&history, &vault, &api).await;

        let events = trigger_events_for(&history, trig_id);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "gmail:acc_mid_err:m_ok");

        let saved: (Option<String>, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT last_history_id, last_error FROM gmail_accounts WHERE id = 'acc_mid_err'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved.0.as_deref(), Some("5001"));
        assert!(saved.1.is_some());

        server.abort();
    }

    #[tokio::test]
    async fn gmail_trigger_poller_missing_profile_history_id_records_sync_error() {
        let (_scratch, history) = crate::bots::testing::journal(&["Reader"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_no_hid",
            "nohid@example.com",
            "NoHid",
            "readonly",
            true,
        );

        let app = Router::new().route(
            "/gmail/v1/users/me/profile",
            axum_get(|| async {
                Json(json!({
                    "emailAddress": "nohid@example.com"
                }))
            }),
        );
        let (api, server) = spawn_mock_gmail(app).await;

        poll_enabled_accounts_once(&history, &vault, &api).await;

        let saved: (Option<String>, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT last_history_id, last_error FROM gmail_accounts WHERE id = 'acc_no_hid'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved.0, None);
        assert_eq!(
            saved.1.as_deref(),
            Some("Gmail profile response missing historyId")
        );

        server.abort();
    }

    #[test]
    fn bot_may_read_gmail_trigger_canonical_downgrade_blocks_stale_alias() {
        let (_scratch, history) = crate::bots::testing::journal(&["ReaderAlias"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_canon",
            "canon@example.com",
            "Canon",
            "readonly",
            true,
        );
        // Stale alias row has "read", but no canonical bot_id row yet -> allowed.
        seed_grant(&history, "acc_canon", "ReaderAlias", "read");
        assert!(bot_may_read_gmail_trigger(
            &history.db().unwrap(),
            "acc_canon",
            "bot_reader_id",
            "ReaderAlias"
        )
        .unwrap());

        // Canonical bot_id row downgraded to "send_only" -> blocked despite stale alias row.
        seed_grant(&history, "acc_canon", "bot_reader_id", "send_only");
        assert!(!bot_may_read_gmail_trigger(
            &history.db().unwrap(),
            "acc_canon",
            "bot_reader_id",
            "ReaderAlias"
        )
        .unwrap());

        // Canonical bot_id row downgraded to "none" -> also blocked despite stale alias row.
        seed_grant(&history, "acc_canon", "bot_reader_id", "none");
        assert!(!bot_may_read_gmail_trigger(
            &history.db().unwrap(),
            "acc_canon",
            "bot_reader_id",
            "ReaderAlias"
        )
        .unwrap());
    }

    #[test]
    fn list_sendable_accounts_for_draft_prioritizes_explicit_then_send_then_draft_then_other() {
        let (_scratch, history) = crate::bots::testing::journal(&["Studio"]);
        let vault = Vault::fixture();
        seed_account(
            &history,
            &vault,
            "acc_primary",
            "primary@example.com",
            "Primary",
            "read_send",
            true,
        );
        seed_account(
            &history,
            &vault,
            "acc_draft",
            "draft@example.com",
            "Draft",
            "read_send",
            true,
        );
        seed_account(
            &history,
            &vault,
            "acc_studio",
            "studio@example.com",
            "Studio",
            "read_send",
            true,
        );

        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE gmail_accounts SET created_ms = 1000 WHERE id = 'acc_primary'",
                [],
            )
            .unwrap();
            db.execute(
                "UPDATE gmail_accounts SET created_ms = 2000 WHERE id = 'acc_draft'",
                [],
            )
            .unwrap();
            db.execute(
                "UPDATE gmail_accounts SET created_ms = 3000 WHERE id = 'acc_studio'",
                [],
            )
            .unwrap();
        }

        // Studio has read on primary, draft_only on acc_draft, and send_only on acc_studio (created last).
        seed_grant(&history, "acc_primary", "Studio", "read");
        seed_grant(&history, "acc_draft", "Studio", "draft_only");
        seed_grant(&history, "acc_studio", "Studio", "send_only");

        let db = history.db().unwrap();

        let (ordered, preferred) =
            list_sendable_accounts_for_draft(&db, None, Some(("Studio", None)), None).unwrap();
        assert_eq!(
            preferred.as_ref().map(|a| a.email.as_str()),
            Some("studio@example.com")
        );
        let ids: Vec<&str> = ordered.iter().map(|a| a.id.as_str()).collect();
        // send_only > draft_only > other sendable (read grant does not prioritize over send/draft)
        assert_eq!(ids, vec!["acc_studio", "acc_draft", "acc_primary"]);

        // Explicit requested_from overrides bot grant default while preserving all 3 accounts.
        let (ordered_explicit, preferred_explicit) = list_sendable_accounts_for_draft(
            &db,
            Some("draft@example.com"),
            Some(("Studio", None)),
            None,
        )
        .unwrap();
        assert_eq!(
            preferred_explicit.as_ref().map(|a| a.id.as_str()),
            Some("acc_draft")
        );
        let ids_explicit: Vec<&str> = ordered_explicit.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids_explicit, vec!["acc_draft", "acc_studio", "acc_primary"]);
    }

    #[tokio::test]
    async fn native_gmail_draft_new_threaded_scopes_grants_limits_and_header_injection() {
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

        let draft_payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let send_hits = Arc::new(AtomicUsize::new(0));
        let thread_hits = Arc::new(AtomicUsize::new(0));

        let draft_payloads_c = draft_payloads.clone();
        let send_hits_c = send_hits.clone();
        let thread_hits_c = thread_hits.clone();

        let mock_app = Router::new()
            .route(
                "/gmail/v1/users/me/drafts",
                post(move |Json(body): Json<Value>| {
                    let draft_payloads_c = draft_payloads_c.clone();
                    async move {
                        let mut guard = draft_payloads_c.lock().unwrap();
                        let n = guard.len() + 1;
                        let tid = body
                            .get("message")
                            .and_then(|m| m.get("threadId"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("thread-new-{n}"));
                        guard.push(body);
                        Json(json!({
                            "id": format!("r-draft-{n}"),
                            "message": {
                                "id": format!("msg-draft-{n}"),
                                "threadId": tid,
                                "labelIds": ["DRAFT"]
                            }
                        }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/send",
                post(move |Json(_body): Json<Value>| {
                    let send_hits_c = send_hits_c.clone();
                    async move {
                        let n = send_hits_c.fetch_add(1, Ordering::SeqCst) + 1;
                        Json(json!({ "id": format!("sent-{n}"), "threadId": "t-sent" }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/threads/{id}",
                get(move |Path(id): Path<String>| {
                    let thread_hits_c = thread_hits_c.clone();
                    async move {
                        thread_hits_c.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "id": id,
                            "messages": [
                                {
                                    "id": "m-first",
                                    "threadId": id,
                                    "payload": {
                                        "headers": [
                                            { "name": "Message-ID", "value": "<first@mail.example.com>" },
                                            { "name": "Subject", "value": "Quarterly Roadmap" }
                                        ]
                                    }
                                },
                                {
                                    "id": "m-last",
                                    "threadId": id,
                                    "payload": {
                                        "headers": [
                                            { "name": "Message-ID", "value": "<CA+Kx7=aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3_q-Z@mail.example.com>" },
                                            { "name": "Subject", "value": "Re: Quarterly Roadmap" }
                                        ]
                                    }
                                }
                            ]
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server =
            tokio::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });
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

        // Accounts with compose scope, legacy read_send (no compose), and readonly.
        seed_account(
            &history,
            &vault,
            "acc_compose",
            "botbox@example.com",
            "Compose",
            "read_send_compose",
            true,
        );
        seed_account(
            &history,
            &vault,
            "acc_legacy",
            "legacy@example.com",
            "Legacy",
            "read_send",
            true,
        );
        seed_account(
            &history,
            &vault,
            "acc_ro",
            "ro@example.com",
            "RO",
            "readonly",
            true,
        );

        // Grants across all 6 levels on acc_compose.
        seed_grant(&history, "acc_compose", "NoneBot", "none");
        seed_grant(&history, "acc_compose", "ReadBot", "read");
        seed_grant(&history, "acc_compose", "DraftOnlyBot", "draft_only");
        seed_grant(&history, "acc_compose", "SendOnlyBot", "send_only");
        seed_grant(&history, "acc_compose", "ReadDraftBot", "read_draft");
        seed_grant(&history, "acc_compose", "ReadSendBot", "read_send");

        // Grants on legacy & readonly accounts.
        seed_grant(&history, "acc_legacy", "LegacyBot", "read_send");
        seed_grant(&history, "acc_ro", "RoDraftBot", "draft_only");

        // Verify AccountView.can_draft reflects actual granted scopes.
        {
            let db = history.db().unwrap();
            let v_compose = to_account_view(&db, account_by_id(&db, "acc_compose").unwrap().unwrap()).unwrap();
            let v_legacy = to_account_view(&db, account_by_id(&db, "acc_legacy").unwrap().unwrap()).unwrap();
            let v_ro = to_account_view(&db, account_by_id(&db, "acc_ro").unwrap().unwrap()).unwrap();
            assert!(v_compose.can_send && v_compose.can_draft);
            assert!(v_legacy.can_send && !v_legacy.can_draft);
            assert!(!v_ro.can_send && !v_ro.can_draft);
        }

        // 1) New draft succeeds for draft_only, send_only, read_draft, read_send; never sends.
        let secret_body = "Confidential draft body never stored in audit.";
        let created = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "DraftOnlyBot",
            Some("bot-draft-only"),
            Ask::Draft {
                to: "alice@example.com".into(),
                subject: Some("Proposal Notes".into()),
                body: secret_body.into(),
                cc: Some("cc@example.com".into()),
                bcc: Some("bcc@example.com".into()),
                in_reply_to: None,
                thread_id: None,
                account: Some("botbox@example.com".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(created["drafted"], true);
        assert_eq!(created["draft_id"], "r-draft-1");
        assert_eq!(created["message_id"], "msg-draft-1");
        assert_eq!(created["thread_id"], "thread-new-1");
        assert_eq!(send_hits.load(Ordering::SeqCst), 0);

        // Verify raw MIME payload and JSON structure.
        {
            let payloads = draft_payloads.lock().unwrap();
            assert_eq!(payloads.len(), 1);
            assert!(payloads[0]["message"].get("threadId").is_none());
            let raw_b64 = payloads[0]["message"]["raw"].as_str().unwrap();
            let eml = decode_gmail_base64(raw_b64).unwrap();
            assert!(eml.contains("From: botbox@example.com\r\n"));
            assert!(eml.contains("To: alice@example.com\r\n"));
            assert!(eml.contains("Cc: cc@example.com\r\n"));
            assert!(eml.contains("Bcc: bcc@example.com\r\n"));
            assert!(!eml.contains("In-Reply-To:"));
            assert!(!eml.contains("References:"));
        }

        // Verify audit row records metadata without storing body text.
        {
            let db = history.db().unwrap();
            let audit_id = created["audit_id"].as_i64().unwrap();
            let (sender, bot, recipients, subject, draft_id, msg_id, status): (
                String,
                String,
                String,
                String,
                String,
                String,
                String,
            ) = db
                .query_row(
                    "SELECT sender_email, bot_name, recipients, subject, provider_draft_id, provider_message_id, status
                     FROM gmail_draft_audit WHERE id = ?1",
                    [audit_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                )
                .unwrap();
            assert_eq!(sender, "botbox@example.com");
            assert_eq!(bot, "DraftOnlyBot");
            assert_eq!(
                recipients,
                "to: alice@example.com; cc: cc@example.com; bcc: bcc@example.com"
            );
            assert_eq!(subject, "Proposal Notes");
            assert_eq!(draft_id, "r-draft-1");
            assert_eq!(msg_id, "msg-draft-1");
            assert_eq!(status, "created");

            // Confirm table schema has no body column.
            let mut cols_stmt = db.prepare("PRAGMA table_info(gmail_draft_audit)").unwrap();
            let col_names: Vec<String> = cols_stmt
                .query_map([], |r| r.get(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(!col_names.iter().any(|c| c.contains("body")), "{col_names:?}");
        }

        // Verify send_only, read_draft, read_send can all create drafts.
        for bot in ["SendOnlyBot", "ReadDraftBot", "ReadSendBot"] {
            let res = execute_bot_ask(
                &history,
                Some(&vault),
                &api,
                bot,
                None,
                Ask::Draft {
                    to: "partner@example.com".into(),
                    subject: Some(format!("Draft from {bot}")),
                    body: "Hello from draft test.".into(),
                    cc: None,
                    bcc: None,
                    in_reply_to: None,
                    thread_id: None,
                    account: Some("botbox@example.com".into()),
                },
            )
            .await
            .unwrap();
            assert_eq!(res["drafted"], true, "expected draft allowed for {bot}");
        }

        // 2) Refused for `none`, `read`, and ungranted bots.
        for bot in ["NoneBot", "ReadBot", "StrangerBot"] {
            let err = execute_bot_ask(
                &history,
                Some(&vault),
                &api,
                bot,
                None,
                Ask::Draft {
                    to: "partner@example.com".into(),
                    subject: Some("Blocked".into()),
                    body: "Should fail.".into(),
                    cc: None,
                    bcc: None,
                    in_reply_to: None,
                    thread_id: None,
                    account: Some("botbox@example.com".into()),
                },
            )
            .await
            .unwrap_err();
            assert!(err.contains("denied"), "expected denial for {bot}, got: {err}");
        }

        // 3) Draft-only and read_draft bots MUST STILL be unable to send even with gmail.compose!
        for bot in ["DraftOnlyBot", "ReadDraftBot"] {
            let err = execute_bot_ask(
                &history,
                Some(&vault),
                &api,
                bot,
                None,
                Ask::Send {
                    to: "partner@example.com".into(),
                    subject: "Must not send".into(),
                    body: "Blocked.".into(),
                    cc: None,
                    bcc: None,
                    in_reply_to: None,
                    thread_id: None,
                    account: Some("botbox@example.com".into()),
                    idempotency_key: Some(format!("send-blocked-{bot}")),
                },
            )
            .await
            .unwrap_err();
            assert!(err.contains("denied"), "expected send denied for {bot}, got: {err}");
        }
        assert_eq!(send_hits.load(Ordering::SeqCst), 0);

        // 4) Threaded draft:
        // (a) Readable bot (read_draft) passes ONLY thread_id (and a different subject):
        //     fetches thread, takes last message's Message-ID, sets In-Reply-To & References, keeps thread subject!
        let before_threads = thread_hits.load(Ordering::SeqCst);
        let threaded = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "ReadDraftBot",
            None,
            Ask::Draft {
                to: "alice@example.com".into(),
                subject: Some("Unrelated Subject".into()),
                body: "Replying in thread.".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: Some("thr_9001".into()),
                account: Some("botbox@example.com".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(thread_hits.load(Ordering::SeqCst), before_threads + 1);
        assert_eq!(threaded["thread_id"], "thr_9001");
        assert_eq!(threaded["subject"], "Re: Quarterly Roadmap");
        {
            let payloads = draft_payloads.lock().unwrap();
            let last = payloads.last().unwrap();
            assert_eq!(last["message"]["threadId"], "thr_9001");
            let eml = decode_gmail_base64(last["message"]["raw"].as_str().unwrap()).unwrap();
            assert!(eml.contains("In-Reply-To: <CA+Kx7=aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3_q-Z@mail.example.com>\r\n"), "{eml}");
            assert!(eml.contains("References: <CA+Kx7=aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3aB3_q-Z@mail.example.com>\r\n"), "{eml}");
        }

        // (b) Non-readable bot (draft_only) passing ONLY thread_id MUST fail with clear message & ZERO read calls.
        let before_threads = thread_hits.load(Ordering::SeqCst);
        let need_reply_err = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "DraftOnlyBot",
            None,
            Ask::Draft {
                to: "alice@example.com".into(),
                subject: Some("Re: Quarterly Roadmap".into()),
                body: "No read access.".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: Some("thr_9001".into()),
                account: Some("botbox@example.com".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(need_reply_err.contains("in_reply_to"), "{need_reply_err}");
        assert_eq!(thread_hits.load(Ordering::SeqCst), before_threads);

        // (c) Non-readable bot (draft_only) passing BOTH thread_id + in_reply_to succeeds with ZERO read calls.
        let manual_reply = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "DraftOnlyBot",
            None,
            Ask::Draft {
                to: "alice@example.com".into(),
                subject: Some("Re: Quarterly Roadmap".into()),
                body: "Manual reply header.".into(),
                cc: None,
                bcc: None,
                in_reply_to: Some("<manual-1@mail.example.com>".into()),
                thread_id: Some("thr_9001".into()),
                account: Some("botbox@example.com".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(manual_reply["thread_id"], "thr_9001");
        assert_eq!(thread_hits.load(Ordering::SeqCst), before_threads);
        {
            let payloads = draft_payloads.lock().unwrap();
            let last = payloads.last().unwrap();
            assert_eq!(last["message"]["threadId"], "thr_9001");
            let eml = decode_gmail_base64(last["message"]["raw"].as_str().unwrap()).unwrap();
            assert!(eml.contains("In-Reply-To: <manual-1@mail.example.com>\r\n"), "{eml}");
            assert!(eml.contains("References: <manual-1@mail.example.com>\r\n"), "{eml}");
        }

        // 5) Missing compose scope -> exact plain reconnect message; legacy account still sends!
        for (bot, acc) in [("LegacyBot", "legacy@example.com"), ("RoDraftBot", "ro@example.com")] {
            let err = execute_bot_ask(
                &history,
                Some(&vault),
                &api,
                bot,
                None,
                Ask::Draft {
                    to: "partner@example.com".into(),
                    subject: Some("Need compose".into()),
                    body: "Should prompt reconnect.".into(),
                    cc: None,
                    bcc: None,
                    in_reply_to: None,
                    thread_id: None,
                    account: Some(acc.into()),
                },
            )
            .await
            .unwrap_err();
            assert_eq!(err, "Reconnect Gmail in Integrations to allow drafts.");
        }
        // Legacy read_send account STILL works for direct send without compose scope.
        let legacy_send = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "LegacyBot",
            None,
            Ask::Send {
                to: "partner@example.com".into(),
                subject: "Legacy send works".into(),
                body: "Old token still sends.".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("legacy@example.com".into()),
                idempotency_key: Some("legacy-send-1".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(legacy_send["sent"], true);
        assert_eq!(send_hits.load(Ordering::SeqCst), 1);

        // 6) Header injection in to, subject, cc, bcc, and in_reply_to MUST be rejected before any API call.
        let count_before_inj = draft_payloads.lock().unwrap().len();
        for bad in [
            Ask::Draft {
                to: "alice@example.com\r\nBcc: evil@example.com".into(),
                subject: Some("Hi".into()),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("botbox@example.com".into()),
            },
            Ask::Draft {
                to: "alice@example.com".into(),
                subject: Some("Hi\r\nBcc: evil@example.com".into()),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("botbox@example.com".into()),
            },
            Ask::Draft {
                to: "alice@example.com".into(),
                subject: Some("Hi\nInjected: yes".into()),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("botbox@example.com".into()),
            },
            Ask::Draft {
                to: "alice@example.com".into(),
                subject: Some("Hi".into()),
                body: "Body".into(),
                cc: Some("cc@example.com\r\nX-Evil: 1".into()),
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("botbox@example.com".into()),
            },
            Ask::Draft {
                to: "alice@example.com".into(),
                subject: Some("Hi".into()),
                body: "Body".into(),
                cc: None,
                bcc: None,
                in_reply_to: Some("<ok@example.com>\r\nBcc: evil@example.com".into()),
                thread_id: None,
                account: Some("botbox@example.com".into()),
            },
        ] {
            assert!(
                execute_bot_ask(&history, Some(&vault), &api, "DraftOnlyBot", None, bad)
                    .await
                    .is_err()
            );
        }
        assert_eq!(draft_payloads.lock().unwrap().len(), count_before_inj);

        // 7) Drafts do not consume send limits, and drafts enforce their own daily per-bot limit.
        {
            let db = history.db().unwrap();
            let send_audit_count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM gmail_direct_sends WHERE account_id = 'acc_compose'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(send_audit_count, 0);

            // Seed MAX_DRAFTS_PER_DAY - 1 prior drafts for SendOnlyBot (which already made 1 above).
            let ts = now();
            for i in 1..MAX_DRAFTS_PER_DAY {
                db.execute(
                    "INSERT INTO gmail_draft_audit
                     (account_id, sender_email, bot_name, bot_id, recipients, subject, status, created_ms, updated_ms)
                     VALUES ('acc_compose', 'botbox@example.com', 'SendOnlyBot', '', 'to: a@example.com', ?1, 'created', ?2, ?2)",
                    params![format!("Seed {i}"), ts],
                )
                .unwrap();
            }
        }
        let daily_err = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "SendOnlyBot",
            None,
            Ask::Draft {
                to: "partner@example.com".into(),
                subject: Some("Over limit".into()),
                body: "Should be rate-limited.".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("botbox@example.com".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(daily_err.contains("daily limit"), "{daily_err}");

        // SendOnlyBot can STILL send directly because draft limit is separate from send limit!
        let still_sends = execute_bot_ask(
            &history,
            Some(&vault),
            &api,
            "SendOnlyBot",
            None,
            Ask::Send {
                to: "partner@example.com".into(),
                subject: "Send unaffected by draft cap".into(),
                body: "Direct send still works.".into(),
                cc: None,
                bcc: None,
                in_reply_to: None,
                thread_id: None,
                account: Some("botbox@example.com".into()),
                idempotency_key: Some("send-after-draft-cap".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(still_sends["sent"], true);
        assert_eq!(send_hits.load(Ordering::SeqCst), 2);

        // 8) HTTP /api/integrations/gmail/draft returns 403 for read/none and missing compose scope.
        let mut w = crate::steer_turn_tests::test_workspace(_dir.path().join("core.sock"), history);
        w.vault = Some(vault);
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        w.port = ws_listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{}", w.port);
        let token = w.token.clone();
        let app = crate::workspace_router(w);
        let ws_server = tokio::spawn(async move { axum::serve(ws_listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        for (bot, acc) in [
            ("NoneBot", "botbox@example.com"),
            ("ReadBot", "botbox@example.com"),
            ("LegacyBot", "legacy@example.com"),
        ] {
            let resp = http
                .post(format!("{base}/api/integrations/gmail/draft"))
                .bearer_auth(&token)
                .header("Origin", &base)
                .header("Content-Type", "application/json")
                .body(
                    json!({
                        "bot_name": bot,
                        "to": "partner@example.com",
                        "subject": "Blocked",
                        "body": "Must 403",
                        "account": acc
                    })
                    .to_string(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "expected 403 for {bot}");
        }

        // 9) MCP & CLI parsers support gmail_draft and `gmail draft`.
        assert!(matches!(
            parse_mcp_call(
                "gmail_draft",
                &json!({
                    "to": "a@example.com",
                    "subject": "Hi",
                    "body": "Hello",
                    "cc": "c@example.com",
                    "bcc": "b@example.com",
                    "thread_id": "t1",
                    "in_reply_to": "<m1@example.com>",
                    "account": "botbox@example.com"
                })
            )
            .unwrap(),
            Some(Ask::Draft { .. })
        ));
        let cli_args: Vec<String> = [
            "draft",
            "--account",
            "botbox@example.com",
            "--to",
            "a@example.com",
            "--subject",
            "Hi",
            "--body",
            "Hello",
            "--cc",
            "c@example.com",
            "--bcc",
            "b@example.com",
            "--thread-id",
            "t1",
            "--in-reply-to",
            "<m1@example.com>",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert!(matches!(parse_cli_args(&cli_args).unwrap(), Some(Ask::Draft { .. })));

        ws_server.abort();
        mock_server.abort();
    }
}
