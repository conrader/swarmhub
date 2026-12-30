use crate::{
    ApiError, Workspace, agent, bots,
    core::Failure,
    file_download_response,
    gmail_integration::{self, GmailApi, PersonAction, SendableAccount},
    history::{self, StoreError, now},
    outbound::{self, Email, Payload, Version},
    parks,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

const BODY_LIMIT: usize = 24 * 1024;
const REQUEST_LIMIT: usize = 160 * 1024;
const PENDING_LIMIT: usize = 50;
pub(crate) const DEFAULT_PENDING_MAX_AGE_HOURS: u64 = 48;
pub(crate) const MIN_PENDING_MAX_AGE_HOURS: u64 = 1;
pub(crate) const MAX_PENDING_MAX_AGE_HOURS: u64 = 720;
const HOUR_MS: i64 = 3_600_000;
const PREVIEW_CHARS: usize = 200;
const FILENAME: &str = "swarmhub-email-draft.eml";
const CHANGED: ApiError = ApiError::Conflict(
    "This email draft changed. Close and reopen it to review the latest version.",
);
const SENDING_CONFLICT: &str = "This email draft is already being sent.";
const SAVING_CONFLICT: &str = "This email draft is already being saved in Gmail.";
const SAVED_CONFLICT: &str = "This email draft was already saved in Gmail. Open Gmail Drafts to change or send it.";
/// A save cut off by a restart must not hold the card for good. Gmail requests give up well before this.
const SAVE_STALE_MS: i64 = 5 * 60_000;
const UNCERTAIN_CONFLICT: &str =
    "Delivery could not be confirmed; check Gmail Sent before resending.";

#[derive(Deserialize)]
struct Location {
    core: String,
    id: String,
    created: u64,
    message: i64,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Draft {
    pub(crate) to: String,
    pub(crate) subject: String,
    pub(crate) body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) from: Option<String>,
    // The bot sets these. The person sees them on the card, and both Gmail actions keep them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bcc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) thread_id: Option<String>,
}

/// What a bot proposes, from `propose-email` (as JSON) or from the `gmail_draft` tool.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProposeDraft {
    pub(crate) to: String,
    pub(crate) subject: String,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) from: Option<String>,
    #[serde(default)]
    pub(crate) account: Option<String>,
    #[serde(default)]
    pub(crate) cc: Option<String>,
    #[serde(default)]
    pub(crate) bcc: Option<String>,
    #[serde(default)]
    pub(crate) in_reply_to: Option<String>,
    #[serde(default)]
    pub(crate) thread_id: Option<String>,
}

pub(crate) struct Proposed {
    /// False when the same email already had a card.
    pub(crate) created: bool,
    pub(crate) message: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    revision: i64,
    draft: Draft,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dismiss {
    revision: i64,
}

/// Body of `/send` and `/save-draft`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendDraft {
    revision: i64,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    to: Option<Vec<String>>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    body: Option<String>,
    // The Cc and Bcc the app showed. An app from before them leaves both out.
    #[serde(default)]
    cc: Option<Vec<String>>,
    #[serde(default)]
    bcc: Option<Vec<String>>,
}

impl SendDraft {
    fn into_edits(self) -> (i64, CardEdits) {
        let copies = match (self.cc, self.bcc) {
            (None, None) => Copies::NotShown,
            (cc, bcc) => Copies::Shown(cc.unwrap_or_default(), bcc.unwrap_or_default()),
        };
        let edits = CardEdits {
            account_id: self.account_id,
            to: self.to,
            subject: self.subject,
            body: self.body,
            copies,
        };
        (self.revision, edits)
    }
}

/// Whether the one who decides has seen the Cc and Bcc.
enum Copies {
    NotShown,
    Shown(Vec<String>, Vec<String>),
    /// The main bot read them in `inbox_list`.
    Listed,
}

struct CardEdits {
    account_id: Option<String>,
    to: Option<Vec<String>>,
    subject: Option<String>,
    body: Option<String>,
    copies: Copies,
}

#[derive(Deserialize)]
struct PendingQuery {
    #[serde(default)]
    bot: Option<String>,
    #[serde(default)]
    max_age_hours: Option<u64>,
}

#[derive(Serialize)]
struct PendingResponse {
    drafts: Vec<PendingEmailDraft>,
}

#[derive(Serialize)]
pub(crate) struct DraftSession {
    pub(crate) core: String,
    pub(crate) address: String,
    pub(crate) created_ms: u64,
}

#[derive(Serialize)]
pub(crate) struct PendingEmailDraft {
    pub(crate) message: i64,
    pub(crate) bot_id: String,
    pub(crate) bot_name: String,
    pub(crate) session: DraftSession,
    pub(crate) state: String,
    pub(crate) revision: i64,
    pub(crate) created_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) preferred_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) preferred_account_id: Option<String>,
    pub(crate) to: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) cc: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) bcc: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) in_reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thread_id: Option<String>,
    pub(crate) subject: String,
    pub(crate) body_preview: String,
    pub(crate) body: String,
    pub(crate) gmail_accounts: Vec<SendableAccount>,
}

#[derive(Serialize)]
pub(crate) struct Suggestion {
    pub(crate) state: String,
    pub(crate) revision: i64,
    pub(crate) draft: Option<Draft>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) can_stage: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) staged: Option<Version>,
    pub(crate) comms: bool,
    pub(crate) verified_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) preferred_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) preferred_account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sent_account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sent_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sent_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) saved_account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) saved_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gmail_draft_id: Option<String>,
    pub(crate) gmail_accounts: Vec<SendableAccount>,
}

pub fn routes() -> Router<Workspace> {
    routes_with_gmail_api(GmailApi::default())
}

pub(crate) fn routes_with_gmail_api(api: GmailApi) -> Router<Workspace> {
    let send_api = Arc::new(api);
    let save_api = send_api.clone();
    Router::new()
        .route(
            "/email-drafts.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/email-drafts.js"),
                )
            }),
        )
        .route("/api/email-drafts/pending", get(pending))
        .route(
            "/api/history/{core}/{id}/{created}/email-drafts/{message}",
            get(read),
        )
        .route(
            "/api/history/{core}/{id}/{created}/email-drafts/{message}/download",
            post(download).layer(DefaultBodyLimit::max(REQUEST_LIMIT)),
        )
        .route(
            "/api/history/{core}/{id}/{created}/email-drafts/{message}/stage",
            post(stage).layer(DefaultBodyLimit::max(REQUEST_LIMIT)),
        )
        .route(
            "/api/history/{core}/{id}/{created}/email-drafts/{message}/staged-download",
            post(staged_download),
        )
        .route(
            "/api/history/{core}/{id}/{created}/email-drafts/{message}/send",
            post(move |state, path, body| {
                let api = send_api.clone();
                async move { send_with_api(state, path, body, api).await }
            })
            .layer(DefaultBodyLimit::max(REQUEST_LIMIT)),
        )
        .route(
            "/api/history/{core}/{id}/{created}/email-drafts/{message}/save-draft",
            post(move |state, path, body| {
                let api = save_api.clone();
                async move { save_draft_with_api(state, path, body, api).await }
            })
            .layer(DefaultBodyLimit::max(REQUEST_LIMIT)),
        )
        .route(
            "/api/history/{core}/{id}/{created}/email-drafts/{message}/dismiss",
            post(dismiss),
        )
}

fn suggestion(db: &Connection, at: &Location) -> Result<Suggestion, ApiError> {
    db.query_row(
        "SELECT d.state,d.revision,d.recipients,d.subject,d.body,d.sent_account,d.sent_at_ms,d.sent_message_id,d.requested_from,
                d.cc,d.bcc,d.in_reply_to,d.thread_id,d.saved_account,d.saved_at_ms,d.gmail_draft_id
         FROM email_drafts d
         JOIN journal j ON j.id=d.message
         WHERE j.id=?1 AND j.core_id=?2 AND j.address=?3 AND j.created_ms=?4",
        params![at.message, at.core, at.id, at.created],
        |row| {
            let draft = if let Some(to) = row.get::<_, Option<String>>(2)? {
                Some(Draft {
                    to,
                    subject: row.get(3)?,
                    body: row.get(4)?,
                    from: row.get(8)?,
                    cc: row.get(9)?,
                    bcc: row.get(10)?,
                    in_reply_to: row.get(11)?,
                    thread_id: row.get(12)?,
                })
            } else {
                None
            };
            Ok(Suggestion {
                state: row.get(0)?,
                revision: row.get(1)?,
                draft,
                can_stage: false,
                staged: None,
                comms: false,
                verified_from: None,
                preferred_from: None,
                preferred_account_id: None,
                sent_account: row.get(5)?,
                sent_at_ms: row.get(6)?,
                sent_message_id: row.get(7)?,
                saved_account: row.get(13)?,
                saved_at_ms: row.get(14)?,
                gmail_draft_id: row.get(15)?,
                gmail_accounts: Vec::new(),
            })
        },
    )
    .optional()
    .map_err(StoreError::from)?
    .ok_or(ApiError::NotFound)
}

/// Gives a card back when its save never finished (the server stopped in between). The worst case is a second draft
/// in Gmail, never a second email.
fn release_stale_saves(db: &Connection, now_ms: i64) -> Result<(), StoreError> {
    db.execute(
        "UPDATE email_drafts SET state='suggested',revision=revision+1,saving_since_ms=NULL
         WHERE state='saving' AND coalesce(saving_since_ms,0)<=?1",
        [now_ms - SAVE_STALE_MS],
    )?;
    Ok(())
}

fn draft_bot_for_message(
    db: &Connection,
    message: i64,
) -> Result<Option<(String, Option<String>)>, StoreError> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT d.launch, l.agent
             FROM email_drafts d
             JOIN journal l ON l.launch_key = d.launch
             WHERE d.message = ?1",
            [message],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((launch, agent)) = row else {
        return Ok(None);
    };
    if let bots::Who::Bot(bot) = bots::of_launch(db, &launch)? {
        return Ok(Some((bot.name, Some(bot.id))));
    }
    let active_bots = bots::all(db)?;
    if let Some(bot) = resolve_bot_for_agent(&active_bots, &agent) {
        return Ok(Some((bot.name.clone(), Some(bot.id.clone()))));
    }
    Ok(None)
}

fn populate_suggestion_context(
    w: &Workspace,
    db: &Connection,
    message: i64,
    result: &mut Suggestion,
) -> Result<(), StoreError> {
    result.can_stage = w.fleet_authority().configured().is_ok();
    result.staged = outbound::latest_legacy(db, message).map_err(|_| StoreError)?;
    if let Some(executor) = w.parks.outbound_executor().filter(|executor| executor.is_comms()) {
        result.comms = true;
        result.verified_from = match &result.staged {
            Some(version) => executor.comms_from(version),
            None => executor.resolve_sender(None),
        };
    }
    let bot = draft_bot_for_message(db, message)?;
    let bot_ref = bot
        .as_ref()
        .map(|(name, id)| (name.as_str(), id.as_deref()));
    let requested_from = result.draft.as_ref().and_then(|d| d.from.as_deref());
    let (accounts, preferred) = gmail_integration::list_sendable_accounts_for_draft(
        db,
        requested_from,
        bot_ref,
        result.verified_from.as_deref(),
    )?;
    result.preferred_account_id = preferred.as_ref().map(|acc| acc.id.clone());
    result.preferred_from = preferred
        .map(|acc| acc.email)
        .or_else(|| requested_from.map(str::to_owned))
        .or_else(|| result.verified_from.clone());
    result.gmail_accounts = accounts;
    Ok(())
}

async fn read(
    State(w): State<Workspace>,
    Path(at): Path<Location>,
) -> Result<Json<Suggestion>, parks::Error> {
    let mut db = w.history.db()?;
    release_stale_saves(&db, now())?;
    let tx = db.transaction()?;
    let mut result = suggestion(&tx, &at).map_err(park_error)?;
    populate_suggestion_context(&w, &tx, at.message, &mut result)?;
    Ok(Json(result))
}

fn park_error(error: ApiError) -> parks::Error {
    match error {
        ApiError::NotFound => parks::Error::Missing,
        _ => parks::Error::Store(StoreError),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    revision: i64,
    version: i64,
    email: Email,
}

async fn stage(
    State(w): State<Workspace>, Path(at): Path<Location>, Json(input): Json<Stage>,
) -> Result<Json<Version>, parks::Error> {
    w.fleet_authority().configured()?;
    let mut db = w.history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = suggestion(&tx, &at).map_err(park_error)?;
    if !matches!(current.state.as_str(), "suggested" | "reviewed")
        || current.revision != input.revision
    {
        return Err(parks::Error::Conflict);
    }
    if let Some(executor) = w.parks.outbound_executor() {
        executor.validate_stage(&input.email)?;
    }
    let (launch, owner_entry): (String, i64) = tx.query_row(
        "SELECT d.launch,j.id FROM email_drafts d JOIN journal j ON j.launch_key=d.launch
         WHERE d.message=?1",
        [at.message], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let owner = match bots::of_launch(&tx, &launch)? {
        bots::Who::Bot(bot) if bot.noted_launch.as_deref() == Some(&launch) => bot.id,
        _ => format!("session:{owner_entry}"),
    };
    let staged = outbound::stage_legacy(&tx, at.message, &owner, input.version, Payload::Email(input.email))?;
    tx.commit()?;
    Ok(Json(staged))
}


pub(crate) fn control(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

pub(crate) fn mailbox(address: &str) -> bool {
    let Some((local, domain)) = address.split_once('@') else {
        return false;
    };
    let atom = |b: u8| b.is_ascii_alphanumeric() || b"_+-".contains(&b);
    address.len() <= 254
        && !local.is_empty()
        && local.len() <= 64
        && local
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(atom))
        && domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn address_list(raw: &str) -> Result<String, Failure> {
    if raw.len() > 1024 || raw.chars().any(control) {
        return Err(Failure::Input(
            "Enter up to ten email addresses separated by commas.",
        ));
    }
    let raw = raw.trim();
    let addresses: Vec<_> = if raw.is_empty() {
        Vec::new()
    } else {
        raw.split(',').map(str::trim).collect()
    };
    if addresses.len() > 10 || !addresses.iter().all(|address| mailbox(address)) {
        return Err(Failure::Input(
            "Use simple email addresses separated by commas, without names or brackets.",
        ));
    }
    Ok(addresses.join(", "))
}

fn copy_list(raw: Option<String>) -> Result<Option<String>, Failure> {
    let list = address_list(raw.as_deref().unwrap_or(""))?;
    Ok(Some(list).filter(|list| !list.is_empty()))
}

/// A reply header the bot gave: trimmed, `None` when blank, refused when it is not valid.
fn reply_id(raw: Option<String>, valid: fn(&str) -> bool) -> Result<Option<String>, Failure> {
    match raw.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) if valid(value) => Ok(Some(value.to_owned())),
        Some(_) => Err(Failure::Input("Use a valid Message-ID and Gmail thread ID for a reply.")),
    }
}

impl Draft {
    fn normalize(self) -> Result<Self, Failure> {
        let to = address_list(&self.to)?;
        if self.subject.len() > 240 || self.subject.chars().any(control) {
            return Err(Failure::Input(
                "Use one line of plain text up to 240 bytes for the subject.",
            ));
        }
        let body = self.body.replace("\r\n", "\n");
        if body.trim().is_empty()
            || body.len() > BODY_LIMIT
            || body
                .chars()
                .any(|c| control(c) && !matches!(c, '\n' | '\t'))
        {
            return Err(Failure::Input(
                "Enter a plain-text email body up to 24 KiB.",
            ));
        }
        let from = match self.from {
            Some(raw) => {
                if raw.len() > 254 || raw.chars().any(control) {
                    return Err(Failure::Input(
                        "Use a plain-text sender address up to 254 bytes.",
                    ));
                }
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => None,
        };
        Ok(Self {
            to,
            subject: self.subject.trim().to_owned(),
            body,
            from,
            cc: copy_list(self.cc)?,
            bcc: copy_list(self.bcc)?,
            in_reply_to: reply_id(self.in_reply_to, outbound::message_id)?,
            thread_id: reply_id(self.thread_id, gmail_integration::valid_gmail_id)?,
        })
    }
}

pub(crate) fn address_header(message: &mut String, label: &str, addresses: &str) {
    if !addresses.is_empty() {
        message.push_str(label);
        message.push_str(": ");
        message.push_str(&addresses.replace(", ", ",\r\n "));
        message.push_str("\r\n");
    }
}

fn eml(draft: &Draft) -> Vec<u8> {
    let mut headers = String::from("X-Unsent: 1\r\n");
    if let Some(from) = draft.from.as_deref().filter(|s| mailbox(s)) {
        address_header(&mut headers, "From", from);
    }
    address_header(&mut headers, "To", &draft.to);
    address_header(&mut headers, "Cc", draft.cc.as_deref().unwrap_or(""));
    address_header(&mut headers, "Bcc", draft.bcc.as_deref().unwrap_or(""));
    if let Some(reply) = draft.in_reply_to.as_deref() {
        address_header(&mut headers, "In-Reply-To", reply);
        address_header(&mut headers, "References", reply);
    }
    plain_eml(headers, &draft.subject, &draft.body)
}

fn staged_eml(email: &Email) -> Vec<u8> {
    let mut headers = String::from("X-Unsent: 1\r\n");
    address_header(&mut headers, "From", &email.sender);
    address_header(&mut headers, "To", &email.to.join(", "));
    address_header(&mut headers, "Cc", &email.cc.join(", "));
    address_header(&mut headers, "Bcc", &email.bcc.join(", "));
    if let Some(reply) = &email.in_reply_to {
        address_header(&mut headers, "In-Reply-To", reply);
    }
    plain_eml(headers, &email.subject, &email.body)
}

pub(crate) fn plain_eml(mut message: String, subject: &str, body: &str) -> Vec<u8> {
    message.push_str("Subject:");
    let mut remaining = subject;
    let mut first = true;
    while !remaining.is_empty() {
        let mut end = remaining.len().min(42);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        if !first {
            message.push_str("\r\n");
        }
        first = false;
        message.push_str(" =?UTF-8?B?");
        message.push_str(&STANDARD.encode(&remaining.as_bytes()[..end]));
        message.push_str("?=");
        remaining = &remaining[end..];
    }
    message.push_str("\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n");
    let body = STANDARD.encode(body.replace('\n', "\r\n"));
    for line in body.as_bytes().chunks(76) {
        message.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        message.push_str("\r\n");
    }
    message.into_bytes()
}

async fn download(
    State(w): State<Workspace>,
    Path(at): Path<Location>,
    Json(review): Json<Review>,
) -> Result<Response, ApiError> {
    let mut draft = review.draft.normalize()?;
    let revision = {
        let mut db = w.history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        release_stale_saves(&tx, now())?;
        let current = suggestion(&tx, &at)?;
        match current.state.as_str() {
            "dismissed" => return Err(ApiError::Conflict("This email draft was dismissed.")),
            "sent" => return Err(ApiError::Conflict("This email draft was already sent.")),
            "sending" => return Err(ApiError::Conflict(SENDING_CONFLICT)),
            "uncertain" => return Err(ApiError::Conflict(UNCERTAIN_CONFLICT)),
            "saving" => return Err(ApiError::Conflict(SAVING_CONFLICT)),
            "saved_draft" => return Err(ApiError::Conflict(SAVED_CONFLICT)),
            "suggested" | "reviewed" => {}
            _ => return Err(CHANGED),
        }
        if let Some(saved) = &current.draft {
            // The review form edits only To, Subject and the message.
            draft.cc = saved.cc.clone();
            draft.bcc = saved.bcc.clone();
            draft.in_reply_to = saved.in_reply_to.clone();
            draft.thread_id = saved.thread_id.clone();
        }
        if outbound::latest_legacy(&tx, at.message).map_err(|_| StoreError)?.is_some() {
            return Err(ApiError::Conflict("Open the staged draft to download its saved revision."));
        }
        // A retry of the exact accepted contents always produces the same
        // file without changing the saved record, even with an older revision.
        let same_content = current.draft.as_ref().is_some_and(|saved| {
            saved.to == draft.to && saved.subject == draft.subject && saved.body == draft.body
        });
        if current.state == "reviewed" && same_content {
            current.revision
        } else {
            if current.revision != review.revision {
                return Err(CHANGED);
            }
            let revision: i64 = tx.query_row(
                "UPDATE email_drafts SET recipients=?2,subject=?3,body=?4,state='reviewed',revision=revision+1
                 WHERE message=?1 RETURNING revision",
                params![at.message, draft.to, draft.subject, draft.body],
                |row| row.get(0),
            ).map_err(StoreError::from)?;
            tx.commit().map_err(StoreError::from)?;
            revision
        }
    };
    let mut response = eml_download(eml(&draft));
    response.headers_mut().insert("x-swarmhub-email-revision", revision.into());
    Ok(response)
}

fn eml_download(bytes: Vec<u8>) -> Response {
    let mut response = file_download_response(FILENAME, bytes);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("message/rfc822"),
    );
    response
}

async fn staged_download(
    State(w): State<Workspace>, Path(at): Path<Location>, Json(input): Json<Dismiss>,
) -> Result<Response, parks::Error> {
    let mut db = w.history.db()?;
    let tx = db.transaction()?;
    suggestion(&tx, &at).map_err(park_error)?;
    let version = outbound::latest_legacy(&tx, at.message)?.ok_or(parks::Error::Missing)?;
    if input.revision != version.version {
        return Err(parks::Error::Conflict);
    }
    let Payload::Email(email) = version.payload else { return Err(parks::Error::Conflict) };
    Ok(eml_download(staged_eml(&email)))
}

fn dismiss_loaded_in_tx(
    tx: &Connection,
    message: i64,
    current: &Suggestion,
    expected_revision: Option<i64>,
) -> Result<(bool, i64), ApiError> {
    if outbound::latest_legacy(tx, message)
        .map_err(|_| StoreError)?
        .is_some()
    {
        return Err(ApiError::Conflict("Manage the staged draft from Approvals."));
    }
    match current.state.as_str() {
        "sent" => Err(ApiError::Conflict("This email draft was already sent.")),
        "sending" => Err(ApiError::Conflict(SENDING_CONFLICT)),
        "uncertain" => Err(ApiError::Conflict(UNCERTAIN_CONFLICT)),
        "saving" => Err(ApiError::Conflict(SAVING_CONFLICT)),
        "saved_draft" => Err(ApiError::Conflict(SAVED_CONFLICT)),
        "dismissed" => Ok((true, current.revision)),
        "suggested" | "reviewed" => {
            if let Some(rev) = expected_revision
                && current.revision != rev
            {
                return Err(CHANGED);
            }
            let updated: Option<i64> = tx
                .query_row(
                    "UPDATE email_drafts SET recipients=NULL,subject=NULL,body=NULL,requested_from=NULL,cc=NULL,bcc=NULL,in_reply_to=NULL,thread_id=NULL,state='dismissed',revision=revision+1
                     WHERE message=?1 AND revision=?2 AND state IN ('suggested','reviewed')
                     RETURNING revision",
                    params![message, current.revision],
                    |row| row.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let next_rev = updated.ok_or(CHANGED)?;
            Ok((false, next_rev))
        }
        _ => Err(CHANGED),
    }
}

fn location_for_message(db: &Connection, message: i64) -> Result<Location, ApiError> {
    db.query_row(
        "SELECT j.core_id, j.address, j.created_ms
         FROM email_drafts d
         JOIN journal j ON j.id = d.message
         WHERE d.message = ?1",
        [message],
        |row| {
            Ok(Location {
                core: row.get(0)?,
                id: row.get(1)?,
                created: row.get(2)?,
                message,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)?
    .ok_or(ApiError::NotFound)
}

/// Dismisses an email draft inside a caller-managed `BEGIN IMMEDIATE` transaction so callers
/// (such as main-bot inbox dismissal) can record audit entries atomically with the state change.
pub(crate) fn dismiss_by_message_on(
    tx: &Connection,
    message: i64,
    expected_revision: Option<i64>,
) -> Result<Value, ApiError> {
    let at = location_for_message(tx, message)?;
    let current = suggestion(tx, &at)?;
    let (already_dismissed, revision) =
        dismiss_loaded_in_tx(tx, message, &current, expected_revision)?;
    Ok(json!({
        "dismissed": true,
        "already_dismissed": already_dismissed,
        "message": message,
        "revision": revision,
    }))
}

async fn dismiss(
    State(w): State<Workspace>,
    Path(at): Path<Location>,
    Json(review): Json<Dismiss>,
) -> Result<Json<Value>, ApiError> {
    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    release_stale_saves(&tx, now())?;
    let current = suggestion(&tx, &at)?;
    let (already_dismissed, _) =
        dismiss_loaded_in_tx(&tx, at.message, &current, Some(review.revision))?;
    if !already_dismissed {
        tx.commit().map_err(StoreError::from)?;
    }
    Ok(Json(json!({"dismissed":true})))
}

fn publish_error(error: rusqlite::Error) -> &'static str {
    let _ = StoreError::from(error);
    "Could not keep the email draft."
}

pub(crate) fn publish_for_launch(
    db: &mut Connection,
    launch: &str,
    input: &str,
) -> Result<bool, String> {
    let raw: ProposeDraft = serde_json::from_str(input).map_err(|_| {
        "Use JSON with to, subject, and body (optional from/account, cc, bcc, in_reply_to, thread_id).".to_owned()
    })?;
    propose_for_launch(db, launch, raw).map(|proposed| proposed.created)
}

/// Puts an email from a bot on a card in its chat and in the Inbox. `propose-email` and `gmail_draft` both end here.
/// Nothing is sent or written to Gmail.
pub(crate) fn propose_for_launch(
    db: &mut Connection,
    launch: &str,
    raw: ProposeDraft,
) -> Result<Proposed, String> {
    let mut draft = Draft {
        to: raw.to,
        subject: raw.subject,
        body: raw.body,
        from: None,
        cc: raw.cc,
        bcc: raw.bcc,
        in_reply_to: raw.in_reply_to,
        thread_id: raw.thread_id,
    }
    .normalize()
    .map_err(|_| "Check the draft addresses, subject, plain-text body, and reply IDs.".to_owned())?;
    if draft.thread_id.is_some() && draft.in_reply_to.is_none() {
        return Err(
            "A reply with `thread_id` also needs `in_reply_to` (<id@domain>) here. `gmail_draft` fills it in from the thread."
                .to_owned(),
        );
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| publish_error(e).to_owned())?;
    let resolved_from = match bots::of_launch(&tx, launch).map_err(|e| publish_error(e).to_owned())? {
        bots::Who::Bot(bot) => crate::gmail_integration::resolve_propose_email_sender(
            &tx,
            Some((&bot.name, Some(&bot.id))),
            raw.from.as_deref(),
            raw.account.as_deref(),
        )?,
        bots::Who::Helper => {
            if crate::gmail_integration::has_enabled_gmail_accounts(&tx)
                .map_err(|e| publish_error(e).to_owned())?
            {
                return Err(
                    "Gmail draft permission is strictly scoped per registered bot and is not granted to helper sessions."
                        .to_owned(),
                );
            }
            crate::gmail_integration::resolve_propose_email_sender(
                &tx,
                None,
                raw.from.as_deref(),
                raw.account.as_deref(),
            )?
        }
        bots::Who::Nobody => crate::gmail_integration::resolve_propose_email_sender(
            &tx,
            None,
            raw.from.as_deref(),
            raw.account.as_deref(),
        )?,
    };
    draft.from = resolved_from;
    if draft.thread_id.is_some() && draft.from.is_none() {
        return Err("A reply with `thread_id` needs the Gmail `account` that holds the thread.".to_owned());
    }
    let encoded =
        serde_json::to_vec(&draft).map_err(|_| "Could not encode email draft.".to_owned())?;
    let fingerprint = digest(&SHA256, &encoded);
    let existing: Option<i64> = tx
        .query_row(
            "SELECT message FROM email_drafts WHERE launch=?1 AND fingerprint=?2",
            params![launch, fingerprint.as_ref()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| publish_error(e).to_owned())?;
    if let Some(message) = existing {
        return Ok(Proposed { created: false, message });
    }
    if tx
        .query_row(
            "SELECT count(*) FROM email_drafts WHERE launch=?1 AND state='suggested'",
            [launch],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| publish_error(e).to_owned())?
        >= 12
    {
        return Err("Review an existing email draft before adding more.".to_owned());
    }
    let message: i64 = tx
        .query_row(
            "INSERT INTO journal (reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
             SELECT launch_key,core_id,address,created_ms,agent,'reply','received','An email draft was suggested.','Email draft',?2
               FROM journal WHERE launch_key=?1 RETURNING id",
            params![launch, now()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| publish_error(e).to_owned())?
        .ok_or_else(|| "The receiving agent session is unavailable.".to_owned())?;
    tx.execute(
        "INSERT INTO email_drafts(message,launch,recipients,subject,body,requested_from,fingerprint,cc,bcc,in_reply_to,thread_id)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            message, launch, draft.to, draft.subject, draft.body, draft.from, fingerprint.as_ref(),
            draft.cc, draft.bcc, draft.in_reply_to, draft.thread_id
        ],
    )
    .map_err(|e| publish_error(e).to_owned())?;
    tx.commit().map_err(|e| publish_error(e).to_owned())?;
    Ok(Proposed { created: true, message })
}

pub fn publish() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os().nth(2).is_some() {
        return Err("Usage: swarmhub-herdr propose-email < draft.json".into());
    }
    let (path, launch) = agent::session()?;
    let input = agent::read_input(REQUEST_LIMIT)?;
    let mut db = history::connection(&path).map_err(publish_error)?;
    match publish_for_launch(&mut db, &launch, &input) {
        Ok(true) => {
            println!("Email card added to the conversation and the Inbox, with Save as draft in Gmail and Send. Nothing was saved in Gmail or sent.");
            Ok(())
        }
        Ok(false) => {
            println!("This email draft is already in the conversation.");
            Ok(())
        }
        Err(msg) => Err(msg.into()),
    }
}

fn parse_recipients_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|addr| !addr.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Debug)]
pub(crate) enum SendError {
    BadRequest(&'static str),
    Api(ApiError),
    /// Gmail refused or did not answer.
    Upstream(String),
}

pub(crate) fn api_error_message(err: &ApiError) -> String {
    match err {
        ApiError::Recorded(inner, _) => api_error_message(inner),
        ApiError::Core(Failure::Input(msg)) => (*msg).to_owned(),
        ApiError::Core(Failure::Rejected(_, msg)) => msg.clone(),
        ApiError::Core(Failure::Missing) => "Requested item was not found.".to_owned(),
        ApiError::Core(Failure::Unreachable) => "Workspace core is unreachable.".to_owned(),
        ApiError::Core(Failure::Protocol) => "Unexpected workspace protocol error.".to_owned(),
        ApiError::Core(Failure::Uncertain) => "Action outcome could not be confirmed.".to_owned(),
        ApiError::Storage(_) => "The workspace could not use its saved history.".to_owned(),
        ApiError::Journal(_) => "The workspace journal could not be accessed.".to_owned(),
        ApiError::NotFound => "The requested item was not found.".to_owned(),
        ApiError::Conflict(msg)
        | ApiError::PayloadTooLarge(msg)
        | ApiError::ConnectedFiles(msg)
        | ApiError::TooMany(msg) => (*msg).to_owned(),
    }
}

impl SendError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::BadRequest(msg) => (*msg).to_owned(),
            Self::Api(err) => api_error_message(err),
            Self::Upstream(msg) => msg.clone(),
        }
    }
}

impl From<ApiError> for SendError {
    fn from(value: ApiError) -> Self {
        Self::Api(value)
    }
}

impl From<StoreError> for SendError {
    fn from(value: StoreError) -> Self {
        Self::Api(ApiError::Storage(value))
    }
}

impl From<gmail_integration::PersonSendAccountError> for SendError {
    fn from(value: gmail_integration::PersonSendAccountError) -> Self {
        match value {
            gmail_integration::PersonSendAccountError::BadRequest(msg) => Self::BadRequest(msg),
            gmail_integration::PersonSendAccountError::Conflict(msg) => {
                Self::Api(ApiError::Conflict(msg))
            }
            gmail_integration::PersonSendAccountError::Store(err) => {
                Self::Api(ApiError::Storage(err))
            }
        }
    }
}

impl IntoResponse for SendError {
    fn into_response(self) -> Response {
        match self {
            Self::BadRequest(error) => {
                (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
            }
            Self::Api(err) => err.into_response(),
            Self::Upstream(error) => {
                (StatusCode::BAD_GATEWAY, Json(json!({ "error": error }))).into_response()
            }
        }
    }
}

fn normalize_send_recipients_list(list: &[String]) -> Result<Vec<String>, SendError> {
    if list.is_empty() {
        return Err(SendError::BadRequest(
            "Enter at least one recipient email address before sending.",
        ));
    }
    if list.len() > 10 {
        return Err(SendError::BadRequest(
            "Enter up to ten recipient email addresses.",
        ));
    }
    let mut out = Vec::with_capacity(list.len());
    for raw in list {
        if raw.chars().any(control) {
            return Err(SendError::BadRequest(
                "Recipient addresses must not contain line breaks or control characters.",
            ));
        }
        let trimmed = raw.trim();
        if !mailbox(trimmed) {
            return Err(SendError::BadRequest(
                "Use simple email addresses without names or brackets.",
            ));
        }
        out.push(trimmed.to_owned());
    }
    if out.join(", ").len() > 1024 {
        return Err(SendError::BadRequest("Recipient list exceeds 1024 bytes."));
    }
    Ok(out)
}

fn normalize_send_recipients_csv(raw: &str) -> Result<Vec<String>, SendError> {
    if raw.len() > 1024 || raw.chars().any(control) {
        return Err(SendError::BadRequest(
            "Recipient addresses must not contain line breaks or control characters.",
        ));
    }
    let parts = parse_recipients_csv(raw);
    normalize_send_recipients_list(&parts)
}

fn normalize_send_subject(raw: &str) -> Result<String, SendError> {
    if raw.len() > 240 || raw.chars().any(control) {
        return Err(SendError::BadRequest(
            "Use one line of plain text up to 240 bytes for the subject.",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SendError::BadRequest("Enter a subject before sending."));
    }
    Ok(trimmed.to_owned())
}

fn normalize_send_body(raw: &str) -> Result<String, SendError> {
    let body = raw.replace("\r\n", "\n");
    if body.trim().is_empty()
        || body.len() > BODY_LIMIT
        || body
            .chars()
            .any(|c| control(c) && !matches!(c, '\n' | '\t'))
    {
        return Err(SendError::BadRequest(
            "Enter a plain-text email body up to 24 KiB.",
        ));
    }
    Ok(body)
}

fn body_preview(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

async fn send_with_api(
    State(w): State<Workspace>,
    Path(at): Path<Location>,
    Json(input): Json<SendDraft>,
    api: Arc<GmailApi>,
) -> Result<Json<Suggestion>, SendError> {
    let (revision, edits) = input.into_edits();
    Ok(Json(send_location_with_api(w, at, Some(revision), edits, api).await?))
}

async fn save_draft_with_api(
    State(w): State<Workspace>,
    Path(at): Path<Location>,
    Json(input): Json<SendDraft>,
    api: Arc<GmailApi>,
) -> Result<Json<Suggestion>, SendError> {
    let (revision, edits) = input.into_edits();
    Ok(Json(save_location_with_api(w, at, Some(revision), edits, api).await?))
}

pub(crate) async fn send_by_message_with_api(
    w: Workspace,
    message: i64,
    expected_revision: Option<i64>,
    account_id: Option<String>,
    api: Arc<GmailApi>,
) -> Result<Suggestion, SendError> {
    let at = {
        let db = w.history.db()?;
        location_for_message(&db, message)?
    };
    let edits = CardEdits { account_id, to: None, subject: None, body: None, copies: Copies::Listed };
    send_location_with_api(w, at, expected_revision, edits, api).await
}

fn stored_copies(raw: Option<&str>) -> Vec<String> {
    raw.map(parse_recipients_csv).unwrap_or_default()
}

/// A Gmail draft may still lack its recipients. A sent email may not.
fn card_recipients(action: PersonAction, list: &[String]) -> Result<Vec<String>, SendError> {
    if action == PersonAction::SaveDraft && list.is_empty() {
        return Ok(Vec::new());
    }
    normalize_send_recipients_list(list)
}

fn card_subject(action: PersonAction, raw: &str) -> Result<String, SendError> {
    if action == PersonAction::SaveDraft && raw.trim().is_empty() {
        return Ok(String::new());
    }
    normalize_send_subject(raw)
}

/// A card held for one Gmail request, with the exact email to send or save.
struct Claimed {
    email: Email,
    account: gmail_integration::ResolvedSendAccount,
    previous_state: String,
    source_revision: i64,
    claimed_revision: i64,
}

/// Applies the person's edits and holds the card, so that no second press can send or save the same email.
fn claim_card(
    w: &Workspace,
    at: &Location,
    expected_revision: Option<i64>,
    edits: CardEdits,
    action: PersonAction,
) -> Result<Claimed, SendError> {
    if let Some(ref account_id) = edits.account_id
        && (account_id.len() > 254 || account_id.chars().any(control))
    {
        return Err(SendError::BadRequest("Invalid Gmail account identifier."));
    }
    let override_to = match edits.to.as_deref() {
        Some(list) => Some(card_recipients(action, list)?),
        None => None,
    };
    let override_subject = match edits.subject.as_deref() {
        Some(subject) => Some(card_subject(action, subject)?),
        None => None,
    };
    let override_body = match edits.body.as_deref() {
        Some(body) => Some(normalize_send_body(body)?),
        None => None,
    };

    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    release_stale_saves(&tx, now())?;
    let current = suggestion(&tx, at)?;
    if outbound::latest_legacy(&tx, at.message)
        .map_err(|_| StoreError)?
        .is_some()
    {
        return Err(ApiError::Conflict("Manage the staged draft from Approvals.").into());
    }
    match current.state.as_str() {
        "sent" => return Err(ApiError::Conflict("This email draft was already sent.").into()),
        "sending" => return Err(ApiError::Conflict(SENDING_CONFLICT).into()),
        "uncertain" => return Err(ApiError::Conflict(UNCERTAIN_CONFLICT).into()),
        "saving" => return Err(ApiError::Conflict(SAVING_CONFLICT).into()),
        "saved_draft" => return Err(ApiError::Conflict(SAVED_CONFLICT).into()),
        "dismissed" => return Err(ApiError::Conflict("This email draft was dismissed.").into()),
        "suggested" | "reviewed" => {}
        _ => return Err(CHANGED.into()),
    }
    let source_revision = match expected_revision {
        Some(rev) => {
            if current.revision != rev {
                return Err(CHANGED.into());
            }
            rev
        }
        None => current.revision,
    };
    let stored = current
        .draft
        .ok_or(ApiError::Conflict("This email draft has no content."))?;
    let cc = stored_copies(stored.cc.as_deref());
    let bcc = stored_copies(stored.bcc.as_deref());
    match edits.copies {
        // Saving is safe without them: the person sees them in Gmail before anything goes out.
        Copies::NotShown
            if action == PersonAction::Send && !(cc.is_empty() && bcc.is_empty()) =>
        {
            return Err(ApiError::Conflict(
                "This email has Cc or Bcc recipients that this app does not show. Update SwarmHub to send it, or save it as a draft in Gmail.",
            )
            .into());
        }
        Copies::Shown(shown_cc, shown_bcc) if shown_cc != cc || shown_bcc != bcc => {
            return Err(CHANGED.into());
        }
        _ => {}
    }

    let recipients = match override_to {
        Some(list) => list,
        None if action == PersonAction::SaveDraft && stored.to.trim().is_empty() => Vec::new(),
        None => normalize_send_recipients_csv(&stored.to)?,
    };
    let subject = match override_subject {
        Some(value) => value,
        None => card_subject(action, &stored.subject)?,
    };
    let body = match override_body {
        Some(value) => value,
        None => normalize_send_body(&stored.body)?,
    };

    let preferred_from = w
        .parks
        .outbound_executor()
        .filter(|executor| executor.is_comms())
        .and_then(|executor| executor.resolve_sender(None));
    let bot = draft_bot_for_message(&tx, at.message)?;
    let bot_ref = bot
        .as_ref()
        .map(|(name, id)| (name.as_str(), id.as_deref()));
    let account = gmail_integration::resolve_person_account(
        &tx,
        action,
        edits.account_id.as_deref(),
        stored.from.as_deref(),
        bot_ref,
        preferred_from.as_deref(),
    )?;
    // The thread is only in the mailbox the bot named. From another account the reply headers still link the email.
    let thread_id = stored.thread_id.filter(|_| {
        stored
            .from
            .as_deref()
            .is_some_and(|from| from.eq_ignore_ascii_case(&account.email))
    });

    let (held, since) = match action {
        PersonAction::Send => ("sending", None),
        PersonAction::SaveDraft => ("saving", Some(now())),
    };
    let claimed_revision: i64 = tx
        .query_row(
            "UPDATE email_drafts
             SET recipients=?2,
                 subject=?3,
                 body=?4,
                 state=?6,
                 saving_since_ms=?7,
                 revision=revision+1
             WHERE message=?1 AND revision=?5 AND state IN ('suggested','reviewed')
             RETURNING revision",
            params![at.message, recipients.join(", "), subject, body, source_revision, held, since],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::from)?
        .ok_or(CHANGED)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(Claimed {
        email: Email {
            sender: account.email.clone(),
            to: recipients,
            cc,
            bcc,
            subject,
            in_reply_to: stored.in_reply_to,
            thread_id,
            body,
        },
        account,
        previous_state: current.state,
        source_revision,
        claimed_revision,
    })
}

/// Ends the hold on a card whose email neither went out nor was saved, or whose delivery is unknown.
fn release_card(
    w: &Workspace,
    message: i64,
    claimed_revision: i64,
    state: &str,
) -> Result<(), SendError> {
    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    tx.execute(
        "UPDATE email_drafts
         SET state=?2,
             saving_since_ms=NULL,
             revision=revision+1
         WHERE message=?1 AND revision=?3 AND state IN ('sending','saving')",
        params![message, state, claimed_revision],
    )
    .map_err(StoreError::from)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(())
}

async fn send_location_with_api(
    w: Workspace,
    at: Location,
    expected_revision: Option<i64>,
    edits: CardEdits,
    api: Arc<GmailApi>,
) -> Result<Suggestion, SendError> {
    let vault = w
        .vault
        .as_ref()
        .ok_or(ApiError::Conflict(
            "SwarmHub Vault must be configured to send Gmail messages.",
        ))?
        .clone();
    let claimed = claim_card(&w, &at, expected_revision, edits, PersonAction::Send)?;
    let send_ts = now();
    let rfc_message_id = format!(
        "<draft-{}-r{}-{}@outbound.swarmhub.invalid>",
        at.message, claimed.source_revision, send_ts
    );

    // Run the Gmail HTTP POST and post-send SQLite state transition in a detached task
    // so client disconnect mid-request never loses durable 'sent'/'uncertain'/rollback state.
    let handle: tokio::task::JoinHandle<Result<Suggestion, SendError>> = tokio::spawn(async move {
        let outcome = gmail_integration::send_person_email_with_api(
            &w.history,
            &vault,
            &api,
            &claimed.account,
            &claimed.email,
            &rfc_message_id,
            send_ts,
        )
        .await;

        match outcome {
            gmail_integration::PersonSendOutcome::Sent(provider_id) => {
                let sent_message_id = provider_id
                    .filter(|id| !id.is_empty())
                    .unwrap_or(rfc_message_id);
                let mut db = w.history.db()?;
                let tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(StoreError::from)?;
                let updated = tx
                    .execute(
                        "UPDATE email_drafts
                         SET state='sent',
                             revision=revision+1,
                             sent_account=?2,
                             sent_at_ms=?3,
                             sent_message_id=?4
                         WHERE message=?1 AND revision=?5 AND state='sending'",
                        params![
                            at.message,
                            claimed.account.email,
                            now(),
                            sent_message_id,
                            claimed.claimed_revision
                        ],
                    )
                    .map_err(StoreError::from)?;
                if updated != 1 {
                    return Err(CHANGED.into());
                }
                let mut result = suggestion(&tx, &at)?;
                populate_suggestion_context(&w, &tx, at.message, &mut result)?;
                tx.commit().map_err(StoreError::from)?;
                Ok(result)
            }
            gmail_integration::PersonSendOutcome::DefiniteFailure(err_msg) => {
                release_card(&w, at.message, claimed.claimed_revision, &claimed.previous_state)?;
                Err(ApiError::ConnectedFiles(err_msg).into())
            }
            gmail_integration::PersonSendOutcome::Uncertain(err_msg) => {
                release_card(&w, at.message, claimed.claimed_revision, "uncertain")?;
                Err(ApiError::ConnectedFiles(err_msg).into())
            }
        }
    });

    match handle.await {
        Ok(result) => result,
        Err(_) => Err(ApiError::ConnectedFiles(UNCERTAIN_CONFLICT).into()),
    }
}

/// Save as draft in Gmail: writes the card, with the person's edits, to the Drafts folder of the chosen account and
/// settles it as `saved_draft`. After an error the card is open again: a second try can at worst add a second draft.
async fn save_location_with_api(
    w: Workspace,
    at: Location,
    expected_revision: Option<i64>,
    edits: CardEdits,
    api: Arc<GmailApi>,
) -> Result<Suggestion, SendError> {
    let vault = w
        .vault
        .as_ref()
        .ok_or(ApiError::Conflict(
            "SwarmHub Vault must be configured to save Gmail drafts.",
        ))?
        .clone();
    let claimed = claim_card(&w, &at, expected_revision, edits, PersonAction::SaveDraft)?;
    let saved_ts = now();
    let rfc_message_id = format!(
        "<draft-{}-r{}-{}@outbound.swarmhub.invalid>",
        at.message, claimed.source_revision, saved_ts
    );

    // Detached like a send: when the app goes away in between, the card still settles.
    let handle: tokio::task::JoinHandle<Result<Suggestion, SendError>> = tokio::spawn(async move {
        let created = match gmail_integration::save_person_draft_with_api(
            &w.history,
            &vault,
            &api,
            &claimed.account,
            &claimed.email,
            &rfc_message_id,
            saved_ts,
        )
        .await
        {
            Ok(created) => created,
            Err(message) => {
                release_card(&w, at.message, claimed.claimed_revision, &claimed.previous_state)?;
                return Err(SendError::Upstream(message));
            }
        };
        let mut db = w.history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let updated = tx
            .execute(
                "UPDATE email_drafts
                 SET state='saved_draft',
                     revision=revision+1,
                     saving_since_ms=NULL,
                     saved_account=?2,
                     saved_at_ms=?3,
                     gmail_draft_id=?4
                 WHERE message=?1 AND revision=?5 AND state='saving'",
                params![
                    at.message,
                    claimed.account.email,
                    now(),
                    created.draft_id,
                    claimed.claimed_revision
                ],
            )
            .map_err(StoreError::from)?;
        if updated != 1 {
            return Err(CHANGED.into());
        }
        let mut result = suggestion(&tx, &at)?;
        populate_suggestion_context(&w, &tx, at.message, &mut result)?;
        tx.commit().map_err(StoreError::from)?;
        Ok(result)
    });

    match handle.await {
        Ok(result) => result,
        Err(_) => Err(SendError::Upstream(
            "Could not confirm the Gmail draft. Check Gmail Drafts before saving again.".to_owned(),
        )),
    }
}

pub(crate) fn resolve_bot_for_agent<'a>(
    active_bots: &'a [bots::Bot],
    agent: &str,
) -> Option<&'a bots::Bot> {
    active_bots
        .iter()
        .find(|bot| bot.agent_name == agent)
        .or_else(|| {
            active_bots
                .iter()
                .find(|bot| agent.contains('-') && bots::suffix(&bot.agent_name) == bots::suffix(agent))
        })
}

pub(crate) fn effective_pending_max_age_hours(max_age_hours: Option<u64>) -> u64 {
    match max_age_hours {
        None => DEFAULT_PENDING_MAX_AGE_HOURS,
        Some(0) => 0,
        Some(hours) => hours.clamp(MIN_PENDING_MAX_AGE_HOURS, MAX_PENDING_MAX_AGE_HOURS),
    }
}

pub(crate) fn pending_cutoff_ms(max_age_hours: Option<u64>, now_ms: i64) -> Option<i64> {
    let hours = effective_pending_max_age_hours(max_age_hours);
    if hours == 0 {
        None
    } else {
        Some(now_ms.saturating_sub((hours as i64).saturating_mul(HOUR_MS)))
    }
}

pub(crate) fn list_pending_drafts(
    db: &Connection,
    bot_filter: Option<&str>,
    max_age_hours: Option<u64>,
    now_ms: i64,
) -> Result<Vec<PendingEmailDraft>, StoreError> {
    let active_bots = bots::all(db).map_err(StoreError::from)?;
    if active_bots.is_empty()
        || bot_filter.is_some_and(|filter| !active_bots.iter().any(|bot| bot.id == filter))
    {
        return Ok(Vec::new());
    }
    release_stale_saves(db, now_ms)?;
    let cutoff_ms = pending_cutoff_ms(max_age_hours, now_ms);
    let mut stmt = db
        .prepare(
            "SELECT d.message, l.agent, j.core_id, j.address, j.created_ms,
                    d.state, d.revision, j.at_ms, d.recipients, d.subject, d.body, d.requested_from,
                    d.cc, d.bcc, d.in_reply_to, d.thread_id
             FROM email_drafts d
             JOIN journal j ON j.id = d.message
             JOIN journal l ON l.launch_key = d.launch
             WHERE d.state = 'suggested'
               AND (?1 IS NULL OR j.at_ms >= ?1)
               AND NOT EXISTS (SELECT 1 FROM outbound_drafts o WHERE o.legacy_message = d.message)
               AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = l.id)
             ORDER BY d.message DESC",
        )
        .map_err(StoreError::from)?;
    let mut rows = stmt.query([cutoff_ms]).map_err(StoreError::from)?;

    let mut drafts = Vec::new();
    while let Some(row) = rows.next().map_err(StoreError::from)? {
        let agent: String = row.get(1).map_err(StoreError::from)?;
        let Some(bot) = resolve_bot_for_agent(&active_bots, &agent) else {
            continue;
        };
        if let Some(filter) = bot_filter
            && bot.id != filter
        {
            continue;
        }
        let message: i64 = row.get(0).map_err(StoreError::from)?;
        let core: String = row.get(2).map_err(StoreError::from)?;
        let address: String = row.get(3).map_err(StoreError::from)?;
        let session_created_ms: u64 = row.get(4).map_err(StoreError::from)?;
        let state: String = row.get(5).map_err(StoreError::from)?;
        let revision: i64 = row.get(6).map_err(StoreError::from)?;
        let created_ms: i64 = row.get(7).map_err(StoreError::from)?;
        let recipients: Option<String> = row.get(8).map_err(StoreError::from)?;
        let subject: Option<String> = row.get(9).map_err(StoreError::from)?;
        let body: Option<String> = row.get(10).map_err(StoreError::from)?;
        let requested_from: Option<String> = row.get(11).map_err(StoreError::from)?;
        let cc: Option<String> = row.get(12).map_err(StoreError::from)?;
        let bcc: Option<String> = row.get(13).map_err(StoreError::from)?;
        let in_reply_to: Option<String> = row.get(14).map_err(StoreError::from)?;
        let thread_id: Option<String> = row.get(15).map_err(StoreError::from)?;

        let (gmail_accounts, preferred) = gmail_integration::list_sendable_accounts_for_draft(
            db,
            requested_from.as_deref(),
            Some((&bot.name, Some(&bot.id))),
            None,
        )?;
        let preferred_account_id = preferred.as_ref().map(|acc| acc.id.clone());
        let preferred_from = preferred
            .map(|acc| acc.email)
            .or_else(|| requested_from.clone());

        let to = recipients
            .as_deref()
            .map(parse_recipients_csv)
            .unwrap_or_default();
        let subject = subject.unwrap_or_default();
        let body = body.unwrap_or_default();
        drafts.push(PendingEmailDraft {
            message,
            bot_id: bot.id.clone(),
            bot_name: bot.name.clone(),
            session: DraftSession {
                core,
                address,
                created_ms: session_created_ms,
            },
            state,
            revision,
            created_ms,
            from: requested_from,
            preferred_from,
            preferred_account_id,
            to,
            cc: stored_copies(cc.as_deref()),
            bcc: stored_copies(bcc.as_deref()),
            in_reply_to,
            thread_id,
            subject,
            body_preview: body_preview(&body),
            body,
            gmail_accounts,
        });
        if drafts.len() >= PENDING_LIMIT {
            break;
        }
    }

    Ok(drafts)
}

async fn pending(
    State(w): State<Workspace>,
    Query(query): Query<PendingQuery>,
) -> Result<Json<PendingResponse>, ApiError> {
    let bot_filter = query
        .bot
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let db = w.history.db()?;
    release_stale_saves(&db, now())?;
    let drafts = list_pending_drafts(&db, bot_filter, query.max_age_hours, now())?;
    Ok(Json(PendingResponse { drafts }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::Core,
        gmail_oauth::{self, OAuthEndpoints, TokenBundle},
        history::History,
        vault::Vault,
    };
    use axum::{http::StatusCode, middleware, routing::post as axum_post};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use std::sync::Mutex as StdMutex;
    use tokio::task::JoinHandle;

    const TEST_TOKEN: &str = "email-drafts-test-token";

    struct TestServer {
        origin: String,
        client: reqwest::Client,
        task: JoinHandle<()>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl TestServer {
        async fn get_auth(&self, path: &str) -> (StatusCode, Value) {
            let res = self
                .client
                .get(format!("{}{path}", self.origin))
                .bearer_auth(TEST_TOKEN)
                .send()
                .await
                .unwrap();
            let status = res.status();
            let text = res.text().await.unwrap();
            let json = serde_json::from_str(&text).unwrap_or(Value::String(text));
            (status, json)
        }

        async fn post_json(
            &self,
            path: &str,
            origin: &str,
            token: Option<&str>,
            body: &Value,
        ) -> (StatusCode, Value) {
            let mut req = self
                .client
                .post(format!("{}{path}", self.origin))
                .header("Origin", origin)
                .header("Content-Type", "application/json")
                .body(body.to_string());
            if let Some(tok) = token {
                req = req.bearer_auth(tok);
            }
            let res = req.send().await.unwrap();
            let status = res.status();
            let text = res.text().await.unwrap();
            let json = serde_json::from_str(&text).unwrap_or(Value::String(text));
            (status, json)
        }
    }

    fn test_workspace(
        root: &std::path::Path,
        history: History,
        vault: Option<Vault>,
        fleet_policy: Option<crate::fleet_policy::Authority>,
        port: u16,
    ) -> Workspace {
        Workspace {
            core: Core(root.join("core.sock")),
            history,
            worker_core: None,
            fleet_policy: Ok(fleet_policy),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault,
            slack: None,
            browser_boxes: Default::default(),
            port,
            token: TEST_TOKEN.to_owned(),
        }
    }

    async fn start_workspace_server_with_policy(
        root: &std::path::Path,
        history: History,
        vault: Option<Vault>,
        api: GmailApi,
        fleet_policy: Option<crate::fleet_policy::Authority>,
    ) -> TestServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let workspace = test_workspace(root, history, vault, fleet_policy, port);
        let app = routes_with_gmail_api(api)
            .layer(middleware::from_fn_with_state(
                workspace.clone(),
                crate::local_browser,
            ))
            .with_state(workspace);
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        TestServer {
            origin: format!("http://127.0.0.1:{port}"),
            client: reqwest::Client::new(),
            task,
        }
    }

    async fn start_workspace_server(
        root: &std::path::Path,
        history: History,
        vault: Option<Vault>,
        api: GmailApi,
    ) -> TestServer {
        start_workspace_server_with_policy(root, history, vault, api, None).await
    }

    async fn start_mock_gmail() -> (GmailApi, Arc<StdMutex<Vec<Value>>>, JoinHandle<()>) {
        let sent: Arc<StdMutex<Vec<Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let capture = sent.clone();
        let app = Router::new().route(
            "/gmail/v1/users/me/messages/send",
            axum_post(move |Json(body): Json<Value>| {
                let capture = capture.clone();
                async move {
                    let mut list = capture.lock().unwrap();
                    let idx = list.len() + 1;
                    list.push(body);
                    Json(json!({ "id": format!("gmail-msg-{idx}"), "threadId": "t-1" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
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
        (api, sent, task)
    }

    fn seed_bot_launch(
        db: &Connection,
        bot_id: &str,
        bot_name: &str,
        agent_name: &str,
        launch_key: &str,
        address: &str,
        created_ms: u64,
        removed_ms: Option<i64>,
    ) {
        let ts = now();
        db.execute(
            "INSERT INTO bots (id, name, agent_name, noted_launch, created_ms, updated_ms, removed_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![bot_id, bot_name, agent_name, launch_key, ts, removed_ms],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key)
             VALUES ('local', ?1, ?2, ?3, 'task', 'sent', 'start', ?4, ?5)",
            params![address, created_ms, agent_name, ts, launch_key],
        )
        .unwrap();
    }

    fn seed_draft(
        db: &Connection,
        launch_key: &str,
        address: &str,
        created_ms: u64,
        agent_name: &str,
        to: &str,
        subject: &str,
        body: &str,
        state: &str,
        fp: u8,
    ) -> i64 {
        let ts = now();
        let message: i64 = db
            .query_row(
                "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                 VALUES (?1, 'local', ?2, ?3, ?4, 'reply', 'received', 'An email draft was suggested.', 'Email draft', ?5)
                 RETURNING id",
                params![launch_key, address, created_ms, agent_name, ts],
                |row| row.get(0),
            )
            .unwrap();
        if state == "dismissed" {
            db.execute(
                "INSERT INTO email_drafts (message, launch, recipients, subject, body, fingerprint, state)
                 VALUES (?1, ?2, NULL, NULL, NULL, ?3, 'dismissed')",
                params![message, launch_key, [fp]],
            )
            .unwrap();
        } else {
            db.execute(
                "INSERT INTO email_drafts (message, launch, recipients, subject, body, fingerprint, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![message, launch_key, to, subject, body, [fp], state],
            )
            .unwrap();
        }
        message
    }

    fn seed_gmail_account(
        history: &History,
        vault: &Vault,
        id: &str,
        email: &str,
        label: &str,
        send: bool,
        enabled: bool,
    ) {
        let token_key = format!("gmail token {id}");
        let ts = now();
        let scopes = gmail_oauth::scope_string(send);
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
    }

    #[tokio::test]
    async fn pending_lists_only_suggested_drafts_for_active_bots_and_filters_by_bot() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);
        seed_gmail_account(&history, &vault, "acc_ro", "ro@example.com", "RO", false, true);
        seed_gmail_account(&history, &vault, "acc_off", "off@example.com", "Off", true, false);

        let (m1, m2) = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-1111", "launch-a", "t1", 101, None);
            seed_bot_launch(&db, "bot-beta", "Beta", "beta-2222", "launch-b", "t2", 202, None);
            seed_bot_launch(
                &db,
                "bot-retired",
                "Retired",
                "retired-3333",
                "launch-r",
                "t3",
                303,
                Some(999),
            );

            let m1 = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-1111",
                "alice@example.com, bob@example.com",
                "Alpha draft",
                "Line 1\n\nLine 2 for Alpha.",
                "suggested",
                1,
            );
            let _dismissed = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-1111",
                "",
                "",
                "",
                "dismissed",
                2,
            );
            let _sent = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-1111",
                "done@example.com",
                "Already sent",
                "Sent body",
                "sent",
                3,
            );
            let _reviewed = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-1111",
                "rev@example.com",
                "Reviewed",
                "Reviewed body",
                "reviewed",
                4,
            );
            let _retired = seed_draft(
                &db,
                "launch-r",
                "t3",
                303,
                "retired-3333",
                "old@example.com",
                "Retired bot draft",
                "Should not appear",
                "suggested",
                5,
            );
            let m2 = seed_draft(
                &db,
                "launch-b",
                "t2",
                202,
                "beta-2222",
                "carol@example.com",
                "Beta draft",
                "Body for Beta",
                "suggested",
                6,
            );
            (m1, m2)
        };

        let server =
            start_workspace_server(temp.path(), history, Some(vault), GmailApi::default()).await;

        let (status, body) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(status, StatusCode::OK);
        let drafts = body["drafts"].as_array().unwrap();
        assert_eq!(drafts.len(), 2);
        // Newest first (m2 before m1)
        assert_eq!(drafts[0]["message"], m2);
        assert_eq!(drafts[0]["bot_id"], "bot-beta");
        assert_eq!(drafts[0]["bot_name"], "Beta");
        assert_eq!(drafts[0]["session"], json!({"core": "local", "address": "t2", "created_ms": 202}));
        assert_eq!(drafts[0]["state"], "suggested");
        assert_eq!(drafts[0]["revision"], 1);
        assert_eq!(drafts[0]["to"], json!(["carol@example.com"]));
        assert_eq!(drafts[0]["subject"], "Beta draft");
        assert_eq!(drafts[0]["body_preview"], "Body for Beta");
        assert_eq!(drafts[0]["body"], "Body for Beta");
        assert_eq!(
            drafts[0]["gmail_accounts"],
            json!([{"id": "acc_send", "email": "ops@example.com", "label": "Ops", "can_send": true, "can_draft": true}])
        );

        assert_eq!(drafts[1]["message"], m1);
        assert_eq!(drafts[1]["to"], json!(["alice@example.com", "bob@example.com"]));
        assert_eq!(drafts[1]["body_preview"], "Line 1 Line 2 for Alpha.");

        // Filter by ?bot=bot-alpha
        let (f_status, filtered_body) = server
            .get_auth("/api/email-drafts/pending?bot=bot-alpha")
            .await;
        assert_eq!(f_status, StatusCode::OK);
        let filtered_drafts = filtered_body["drafts"].as_array().unwrap();
        assert_eq!(filtered_drafts.len(), 1);
        assert_eq!(filtered_drafts[0]["message"], m1);
        assert_eq!(filtered_drafts[0]["bot_id"], "bot-alpha");
    }

    #[tokio::test]
    async fn send_updates_draft_via_mock_gmail_and_prevents_double_send() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);

        let message_id = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "orig@example.com",
                "Original subject",
                "Original body",
                "suggested",
                1,
            )
        };

        let (mock_api, sent_payloads, mock_task) = start_mock_gmail().await;
        let server =
            start_workspace_server(temp.path(), history.clone(), Some(vault), mock_api).await;

        let path = format!("/api/history/local/t1/101/email-drafts/{message_id}");

        // Send with edited to/subject/body and matching revision
        let (status, suggestion) = server
            .post_json(
                &format!("{path}/send"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({
                    "revision": 1,
                    "to": ["edited@example.com", "second@example.com"],
                    "subject": "Edited subject",
                    "body": "Edited body line 1\nEdited body line 2"
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body: {suggestion}");
        assert_eq!(suggestion["state"], "sent");
        assert_eq!(suggestion["revision"], 3);
        assert_eq!(suggestion["sent_account"], "ops@example.com");
        assert_eq!(suggestion["sent_message_id"], "gmail-msg-1");
        assert!(suggestion["sent_at_ms"].as_i64().unwrap() > 0);
        assert_eq!(
            suggestion["draft"],
            json!({
                "to": "edited@example.com, second@example.com",
                "subject": "Edited subject",
                "body": "Edited body line 1\nEdited body line 2"
            })
        );
        assert_eq!(
            suggestion["gmail_accounts"],
            json!([{"id": "acc_send", "email": "ops@example.com", "label": "Ops", "can_send": true, "can_draft": true}])
        );

        // Verify mock Gmail transport received exactly 1 message with edited contents
        {
            let captured = sent_payloads.lock().unwrap();
            assert_eq!(captured.len(), 1);
            let raw_b64 = captured[0]["raw"].as_str().unwrap();
            let raw_bytes = URL_SAFE_NO_PAD.decode(raw_b64).unwrap();
            let raw_text = String::from_utf8(raw_bytes).unwrap();
            assert!(raw_text.contains("From: ops@example.com\r\n"));
            assert!(raw_text.contains("To: edited@example.com,\r\n second@example.com\r\n"));
        }

        // Second send attempt with stale revision -> 409 Conflict, no second send
        let (retry_old_status, _) = server
            .post_json(
                &format!("{path}/send"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(retry_old_status, StatusCode::CONFLICT);

        // Second send attempt even with updated revision -> 409 Conflict (already sent!)
        let (retry_new_status, _) = server
            .post_json(
                &format!("{path}/send"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 3 }),
            )
            .await;
        assert_eq!(retry_new_status, StatusCode::CONFLICT);
        assert_eq!(sent_payloads.lock().unwrap().len(), 1);

        // GET suggestion reflects sent state and receipt metadata
        let (fetched_status, fetched_json) = server.get_auth(&path).await;
        assert_eq!(fetched_status, StatusCode::OK);
        assert_eq!(fetched_json["state"], "sent");
        assert_eq!(fetched_json["revision"], 3);
        assert_eq!(fetched_json["sent_account"], "ops@example.com");
        assert_eq!(fetched_json["sent_message_id"], "gmail-msg-1");

        // GET /api/email-drafts/pending excludes the sent draft
        let (pending_status, pending_json) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(pending_status, StatusCode::OK);
        assert_eq!(pending_json["drafts"].as_array().unwrap().len(), 0);

        mock_task.abort();
    }

    #[tokio::test]
    async fn send_rejects_stale_revision_dismissed_and_crlf_injection() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);

        let (active_id, dismissed_id) = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            let active = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "alice@example.com",
                "Hello",
                "Body",
                "suggested",
                1,
            );
            let dismissed = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "",
                "",
                "",
                "dismissed",
                2,
            );
            (active, dismissed)
        };

        let (mock_api, sent_payloads, mock_task) = start_mock_gmail().await;
        let server = start_workspace_server(temp.path(), history, Some(vault), mock_api).await;

        let active_send = format!("/api/history/local/t1/101/email-drafts/{active_id}/send");
        let dismissed_send = format!("/api/history/local/t1/101/email-drafts/{dismissed_id}/send");

        // Stale revision -> 409 Conflict
        let (stale_status, _) = server
            .post_json(
                &active_send,
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 99 }),
            )
            .await;
        assert_eq!(stale_status, StatusCode::CONFLICT);

        // Dismissed draft -> 409 Conflict
        let (dismissed_status, _) = server
            .post_json(
                &dismissed_send,
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(dismissed_status, StatusCode::CONFLICT);

        // CRLF injection in subject, to, account_id, and empty fields -> 400 Bad Request
        for bad_payload in [
            json!({ "revision": 1, "subject": "Hello\r\nBcc: evil@attacker.com" }),
            json!({ "revision": 1, "subject": "Hello\nBcc: evil@attacker.com" }),
            json!({ "revision": 1, "to": ["alice@example.com\r\nBcc: evil@attacker.com"] }),
            json!({ "revision": 1, "account_id": "acc_send\r\nX-Inject: 1" }),
            json!({ "revision": 1, "to": [] }),
            json!({ "revision": 1, "subject": "   " }),
            json!({ "revision": 1, "body": "   " }),
        ] {
            let (status, body) = server
                .post_json(&active_send, &server.origin, Some(TEST_TOKEN), &bad_payload)
                .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "expected 400 for payload {bad_payload}, got {body}"
            );
        }

        // Mock Gmail was never called
        assert!(sent_payloads.lock().unwrap().is_empty());
        mock_task.abort();
    }

    #[tokio::test]
    async fn send_enforces_account_resolution_and_person_auth() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        let message_id = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "alice@example.com",
                "Hello",
                "Body",
                "suggested",
                1,
            )
        };

        let (mock_api, sent_payloads, mock_task) = start_mock_gmail().await;
        let server =
            start_workspace_server(temp.path(), history.clone(), Some(vault.clone()), mock_api)
                .await;
        let send_path = format!("/api/history/local/t1/101/email-drafts/{message_id}/send");

        // Missing Bearer token -> 401 Unauthorized (bots/helpers have no workspace token)
        let (unauth_status, _) = server
            .post_json(&send_path, &server.origin, None, &json!({ "revision": 1 }))
            .await;
        assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

        // Cross-origin POST -> 403 Forbidden
        let (cross_origin_status, _) = server
            .post_json(
                &send_path,
                "https://evil.example",
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(cross_origin_status, StatusCode::FORBIDDEN);

        // No connected send-capable Gmail account -> 409 Conflict
        let (no_account_status, _) = server
            .post_json(
                &send_path,
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(no_account_status, StatusCode::CONFLICT);

        // Multiple send-capable accounts without account_id -> 400 Bad Request (ambiguous)
        seed_gmail_account(&history, &vault, "acc_1", "one@example.com", "One", true, true);
        seed_gmail_account(&history, &vault, "acc_2", "two@example.com", "Two", true, true);
        let (ambiguous_status, _) = server
            .post_json(
                &send_path,
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(ambiguous_status, StatusCode::BAD_REQUEST);

        // Explicit account_id resolves cleanly -> 200 OK
        let (chosen_status, chosen_json) = server
            .post_json(
                &send_path,
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1, "account_id": "acc_2" }),
            )
            .await;
        assert_eq!(chosen_status, StatusCode::OK, "body: {chosen_json}");
        assert_eq!(chosen_json["sent_account"], "two@example.com");
        assert_eq!(sent_payloads.lock().unwrap().len(), 1);

        mock_task.abort();
    }

    #[test]
    fn migration_168_preserves_existing_email_drafts_and_outbound_fk() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        for script in history::migrations().iter().take(167) {
            db.execute_batch(script).unwrap();
        }
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key)
             VALUES (1, 'local', 't1', 100, 'bot', 'task', 'sent', 'launch', 100, 'L1')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
             VALUES (2, 'L1', 'local', 't1', 100, 'bot', 'reply', 'received', 'draft', 'Email draft', 101)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO email_drafts (message, launch, recipients, subject, body, fingerprint)
             VALUES (2, 'L1', 'alice@example.com', 'Subject', 'Body', x'01')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO outbound_drafts (id, owner, project, legacy_message)
             VALUES ('00000000000000000000000000000001', 'bot', 'proj', 2)",
            [],
        )
        .unwrap();

        history::migrate(&db, None).unwrap();

        let fk_violations: i64 = db
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |_| Ok(1i64))
            .unwrap()
            .count() as i64;
        assert_eq!(fk_violations, 0);
        let (state, rev): (String, i64) = db
            .query_row(
                "SELECT state, revision FROM email_drafts WHERE message = 2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "suggested");
        assert_eq!(rev, 1);

        // Verify 'sending' and 'uncertain' states satisfy the migrated CHECK constraint.
        for next_state in ["sending", "uncertain", "sent"] {
            db.execute(
                "UPDATE email_drafts SET state = ?1 WHERE message = 2",
                [next_state],
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn pending_excludes_staged_sending_and_uncertain_drafts() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);

        let keep_id = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-1111", "launch-a", "t1", 101, None);
            let keep = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-1111",
                "keep@example.com",
                "Keep draft",
                "Visible pending body",
                "suggested",
                1,
            );
            let staged = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-1111",
                "staged@example.com",
                "Staged draft",
                "Already in Approvals",
                "suggested",
                2,
            );
            db.execute(
                "INSERT INTO outbound_drafts (id, owner, project, legacy_message)
                 VALUES ('00000000000000000000000000000002', 'bot-alpha', 'proj', ?1)",
                [staged],
            )
            .unwrap();
            let _sending = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-1111",
                "inflight@example.com",
                "Sending draft",
                "In flight",
                "sending",
                3,
            );
            let _uncertain = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-1111",
                "uncertain@example.com",
                "Uncertain draft",
                "Outcome unknown",
                "uncertain",
                4,
            );
            keep
        };

        let server =
            start_workspace_server(temp.path(), history, Some(vault), GmailApi::default()).await;
        let (status, body) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(status, StatusCode::OK);
        let drafts = body["drafts"].as_array().unwrap();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0]["message"], keep_id);
        assert_eq!(drafts[0]["subject"], "Keep draft");
    }

    #[tokio::test]
    async fn inflight_sending_blocks_concurrent_stage_download_dismiss_and_send() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);
        let signer = crate::fleet_policy::tests::Fixture::new(
            temp.path(),
            crate::fleet_policy::tests::WORKSPACE,
            true,
        );
        signer
            .publish(signer.publication(
                crate::fleet_policy::tests::policy(1, vec![]),
                crate::fleet_policy::tests::WORKSPACE,
            ))
            .unwrap();

        let message_id = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "alice@example.com",
                "Hello",
                "Original body",
                "suggested",
                1,
            )
        };

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let sent_count = Arc::new(StdMutex::new(0usize));
        let started_srv = started.clone();
        let release_srv = release.clone();
        let sent_srv = sent_count.clone();
        let app = Router::new().route(
            "/gmail/v1/users/me/messages/send",
            axum_post(move |Json(_body): Json<Value>| {
                let started_srv = started_srv.clone();
                let release_srv = release_srv.clone();
                let sent_srv = sent_srv.clone();
                async move {
                    let idx = {
                        let mut c = sent_srv.lock().unwrap();
                        *c += 1;
                        *c
                    };
                    started_srv.notify_one();
                    release_srv.notified().await;
                    Json(json!({ "id": format!("gmail-msg-{idx}"), "threadId": "t-1" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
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

        let server = start_workspace_server_with_policy(
            temp.path(),
            history,
            Some(vault),
            api,
            Some(signer.authority.clone()),
        )
        .await;
        let base = format!("/api/history/local/t1/101/email-drafts/{message_id}");

        let send_origin = server.origin.clone();
        let send_url = format!("{send_origin}{base}/send");
        let send_task = tokio::spawn(async move {
            let res = reqwest::Client::new()
                .post(send_url)
                .header("Origin", &send_origin)
                .bearer_auth(TEST_TOKEN)
                .header("Content-Type", "application/json")
                .body(json!({ "revision": 1 }).to_string())
                .send()
                .await
                .unwrap();
            let status = res.status();
            let text = res.text().await.unwrap();
            (status, serde_json::from_str::<Value>(&text).unwrap())
        });

        // Wait until Gmail POST is actively in-flight.
        started.notified().await;

        // GET reflects 'sending' state and pending excludes it.
        let (get_status, get_json) = server.get_auth(&base).await;
        assert_eq!(get_status, StatusCode::OK);
        assert_eq!(get_json["state"], "sending");
        assert_eq!(get_json["revision"], 2);
        let (pending_status, pending_json) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(pending_status, StatusCode::OK);
        assert_eq!(pending_json["drafts"].as_array().unwrap().len(), 0);

        // Concurrent send, stage, download, and dismiss all return 409 Conflict (with both old and new revision).
        for rev in [1, 2] {
            let (s_status, _) = server
                .post_json(&format!("{base}/send"), &server.origin, Some(TEST_TOKEN), &json!({ "revision": rev }))
                .await;
            assert_eq!(s_status, StatusCode::CONFLICT, "concurrent send rev={rev}");

            let (st_status, _) = server
                .post_json(
                    &format!("{base}/stage"),
                    &server.origin,
                    Some(TEST_TOKEN),
                    &json!({
                        "revision": rev,
                        "version": 0,
                        "email": {
                            "sender": "ops@example.com",
                            "to": ["alice@example.com"],
                            "cc": [],
                            "bcc": [],
                            "subject": "Hello",
                            "in_reply_to": null,
                            "thread_id": null,
                            "body": "Original body"
                        }
                    }),
                )
                .await;
            assert_eq!(st_status, StatusCode::CONFLICT, "concurrent stage rev={rev}");

            let (dl_status, _) = server
                .post_json(
                    &format!("{base}/download"),
                    &server.origin,
                    Some(TEST_TOKEN),
                    &json!({
                        "revision": rev,
                        "draft": {
                            "to": "alice@example.com",
                            "subject": "Hello",
                            "body": "Original body"
                        }
                    }),
                )
                .await;
            assert_eq!(dl_status, StatusCode::CONFLICT, "concurrent download rev={rev}");

            let (dis_status, _) = server
                .post_json(
                    &format!("{base}/dismiss"),
                    &server.origin,
                    Some(TEST_TOKEN),
                    &json!({ "revision": rev }),
                )
                .await;
            assert_eq!(dis_status, StatusCode::CONFLICT, "concurrent dismiss rev={rev}");
        }

        // Release Gmail response and verify the original send completes cleanly.
        release.notify_one();
        let (final_status, final_json) = send_task.await.unwrap();
        assert_eq!(final_status, StatusCode::OK, "body: {final_json}");
        assert_eq!(final_json["state"], "sent");
        assert_eq!(final_json["revision"], 3);
        assert_eq!(final_json["sent_message_id"], "gmail-msg-1");
        assert_eq!(*sent_count.lock().unwrap(), 1);

        mock_task.abort();
    }

    #[tokio::test]
    async fn client_disconnect_mid_send_still_durably_records_sent_state() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);

        let message_id = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "alice@example.com",
                "Disconnect test",
                "Body survives disconnect",
                "suggested",
                1,
            )
        };

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let started_srv = started.clone();
        let release_srv = release.clone();
        let app = Router::new().route(
            "/gmail/v1/users/me/messages/send",
            axum_post(move |Json(_body): Json<Value>| {
                let started_srv = started_srv.clone();
                let release_srv = release_srv.clone();
                async move {
                    started_srv.notify_one();
                    release_srv.notified().await;
                    Json(json!({ "id": "gmail-durable-1", "threadId": "t-1" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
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

        let server = start_workspace_server(temp.path(), history, Some(vault), api).await;
        let base = format!("/api/history/local/t1/101/email-drafts/{message_id}");

        let send_origin = server.origin.clone();
        let send_url = format!("{send_origin}{base}/send");
        let client_task = tokio::spawn(async move {
            let _ = reqwest::Client::new()
                .post(send_url)
                .header("Origin", &send_origin)
                .bearer_auth(TEST_TOKEN)
                .header("Content-Type", "application/json")
                .body(json!({ "revision": 1 }).to_string())
                .send()
                .await;
        });

        // Wait until Gmail has received the POST, then abort the HTTP client mid-request.
        started.notified().await;
        client_task.abort();
        let _ = client_task.await;

        // Release Gmail's 200 OK response after the client disconnected.
        release.notify_one();

        // Detached task must still durably record 'sent' metadata in SQLite.
        let mut recorded = None;
        for _ in 0..40 {
            let (status, json) = server.get_auth(&base).await;
            assert_eq!(status, StatusCode::OK);
            if json["state"] == "sent" {
                recorded = Some(json);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let recorded = recorded.expect("detached send task should record state='sent'");
        assert_eq!(recorded["state"], "sent");
        assert_eq!(recorded["revision"], 3);
        assert_eq!(recorded["sent_account"], "ops@example.com");
        assert_eq!(recorded["sent_message_id"], "gmail-durable-1");
        assert!(recorded["sent_at_ms"].as_i64().unwrap() > 0);

        mock_task.abort();
    }

    #[tokio::test]
    async fn uncertain_gmail_outcome_marks_uncertain_and_blocks_duplicate_retry() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);
        let signer = crate::fleet_policy::tests::Fixture::new(
            temp.path(),
            crate::fleet_policy::tests::WORKSPACE,
            true,
        );
        signer
            .publish(signer.publication(
                crate::fleet_policy::tests::policy(1, vec![]),
                crate::fleet_policy::tests::WORKSPACE,
            ))
            .unwrap();

        let message_id = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "alice@example.com",
                "Uncertain test",
                "Body",
                "suggested",
                1,
            )
        };

        // Raw TCP server that accepts, reads request bytes, and drops connection without replying
        // -> triggers SendReply::Uncertain in GmailApi::send_raw.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(StdMutex::new(0usize));
        let attempts_srv = attempts.clone();
        let mock_task = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                *attempts_srv.lock().unwrap() += 1;
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                drop(stream);
            }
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

        let server = start_workspace_server_with_policy(
            temp.path(),
            history,
            Some(vault),
            api,
            Some(signer.authority.clone()),
        )
        .await;
        let base = format!("/api/history/local/t1/101/email-drafts/{message_id}");

        // First send hits network drop after request sent -> 502 with clear message.
        let (status, body) = server
            .post_json(&format!("{base}/send"), &server.origin, Some(TEST_TOKEN), &json!({ "revision": 1 }))
            .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "body: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or("")
                .contains("Delivery could not be confirmed; check Gmail Sent before resending"),
            "unexpected error: {body}"
        );
        assert_eq!(*attempts.lock().unwrap(), 1);

        // Draft transitioned to 'uncertain' (revision 3) and is excluded from pending.
        let (get_status, get_json) = server.get_auth(&base).await;
        assert_eq!(get_status, StatusCode::OK);
        assert_eq!(get_json["state"], "uncertain");
        assert_eq!(get_json["revision"], 3);
        let (_, pending_json) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(pending_json["drafts"].as_array().unwrap().len(), 0);

        // Duplicate retry on send, stage, download, and dismiss are all blocked with 409 Conflict.
        let (retry_status, retry_body) = server
            .post_json(&format!("{base}/send"), &server.origin, Some(TEST_TOKEN), &json!({ "revision": 3 }))
            .await;
        assert_eq!(retry_status, StatusCode::CONFLICT, "body: {retry_body}");
        assert_eq!(*attempts.lock().unwrap(), 1, "must not resend after uncertain outcome");

        let (dl_status, _) = server
            .post_json(
                &format!("{base}/download"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({
                    "revision": 3,
                    "draft": { "to": "alice@example.com", "subject": "Uncertain test", "body": "Body" }
                }),
            )
            .await;
        assert_eq!(dl_status, StatusCode::CONFLICT);

        let (dis_status, _) = server
            .post_json(&format!("{base}/dismiss"), &server.origin, Some(TEST_TOKEN), &json!({ "revision": 3 }))
            .await;
        assert_eq!(dis_status, StatusCode::CONFLICT);

        let (st_status, _) = server
            .post_json(
                &format!("{base}/stage"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({
                    "revision": 3,
                    "version": 0,
                    "email": {
                        "sender": "ops@example.com",
                        "to": ["alice@example.com"],
                        "cc": [],
                        "bcc": [],
                        "subject": "Uncertain test",
                        "in_reply_to": null,
                        "thread_id": null,
                        "body": "Body"
                    }
                }),
            )
            .await;
        assert_eq!(st_status, StatusCode::CONFLICT);

        mock_task.abort();
    }

    #[tokio::test]
    async fn definitive_gmail_rejection_rolls_back_sending_and_allows_retry() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);

        let message_id = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "alice@example.com",
                "Initial subject",
                "Initial body",
                "suggested",
                1,
            )
        };

        let attempts = Arc::new(StdMutex::new(0usize));
        let attempts_srv = attempts.clone();
        let app = Router::new().route(
            "/gmail/v1/users/me/messages/send",
            axum_post(move |Json(_body): Json<Value>| {
                let attempts_srv = attempts_srv.clone();
                async move {
                    let n = {
                        let mut c = attempts_srv.lock().unwrap();
                        *c += 1;
                        *c
                    };
                    if n == 1 {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": { "code": 400, "message": "Invalid recipient" } })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({ "id": "gmail-retry-ok", "threadId": "t-1" })),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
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

        let server = start_workspace_server(temp.path(), history, Some(vault), api).await;
        let base = format!("/api/history/local/t1/101/email-drafts/{message_id}");

        // First attempt gets definitive 400 from Gmail -> returns 502 and rolls back to 'suggested' (rev 3).
        let (fail_status, _) = server
            .post_json(
                &format!("{base}/send"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1, "subject": "Retried subject" }),
            )
            .await;
        assert_eq!(fail_status, StatusCode::BAD_GATEWAY);

        let (get_status, get_json) = server.get_auth(&base).await;
        assert_eq!(get_status, StatusCode::OK);
        assert_eq!(get_json["state"], "suggested");
        assert_eq!(get_json["revision"], 3);
        assert_eq!(get_json["draft"]["subject"], "Retried subject");

        // Still appears in /api/email-drafts/pending so the user can retry.
        let (_, pending_json) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(pending_json["drafts"].as_array().unwrap().len(), 1);
        assert_eq!(pending_json["drafts"][0]["revision"], 3);

        // Clean retry with revision 3 succeeds -> state='sent', revision=5.
        let (ok_status, ok_json) = server
            .post_json(
                &format!("{base}/send"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 3 }),
            )
            .await;
        assert_eq!(ok_status, StatusCode::OK, "body: {ok_json}");
        assert_eq!(ok_json["state"], "sent");
        assert_eq!(ok_json["revision"], 5);
        assert_eq!(ok_json["sent_message_id"], "gmail-retry-ok");
        assert_eq!(*attempts.lock().unwrap(), 2);

        mock_task.abort();
    }

    #[tokio::test]
    async fn trailing_comma_in_stored_csv_sends_cleanly_without_to_override() {
        assert!(normalize_send_recipients_csv(", , ").is_err());
        assert!(normalize_send_recipients_csv("alice@example.com, invalid-addr,").is_err());
        assert_eq!(
            normalize_send_recipients_csv("alice@example.com, , bob@example.com, ").unwrap(),
            vec!["alice@example.com".to_owned(), "bob@example.com".to_owned()]
        );

        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc_send", "ops@example.com", "Ops", true, true);

        let message_id = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "alice@example.com, , bob@example.com, ",
                "CSV trailing comma",
                "Body",
                "suggested",
                1,
            )
        };

        let (mock_api, sent_payloads, mock_task) = start_mock_gmail().await;
        let server = start_workspace_server(temp.path(), history, Some(vault), mock_api).await;
        let send_path = format!("/api/history/local/t1/101/email-drafts/{message_id}/send");

        let (status, suggestion) = server
            .post_json(&send_path, &server.origin, Some(TEST_TOKEN), &json!({ "revision": 1 }))
            .await;
        assert_eq!(status, StatusCode::OK, "body: {suggestion}");
        assert_eq!(suggestion["state"], "sent");
        assert_eq!(suggestion["draft"]["to"], "alice@example.com, bob@example.com");
        assert_eq!(sent_payloads.lock().unwrap().len(), 1);

        mock_task.abort();
    }

    #[tokio::test]
    async fn pending_excludes_stale_drafts_by_default_and_honors_max_age_hours_override() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();

        let (fresh_id, stale_72h_id, ancient_800h_id) = {
            let db = history.db().unwrap();
            seed_bot_launch(
                &db,
                "bot-alpha",
                "Alpha",
                "alpha-agent",
                "launch-a",
                "t1",
                101,
                None,
            );
            let fresh = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "fresh@example.com",
                "Fresh draft",
                "Fresh body",
                "suggested",
                1,
            );
            let stale_72h = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "stale@example.com",
                "Stale 72h draft",
                "Stale body",
                "suggested",
                2,
            );
            let ancient_800h = seed_draft(
                &db,
                "launch-a",
                "t1",
                101,
                "alpha-agent",
                "ancient@example.com",
                "Ancient 800h draft",
                "Ancient body",
                "suggested",
                3,
            );
            let current_ms = now();
            db.execute(
                "UPDATE journal SET at_ms = ?1 WHERE id = ?2",
                params![current_ms - 72 * HOUR_MS, stale_72h],
            )
            .unwrap();
            db.execute(
                "UPDATE journal SET at_ms = ?1 WHERE id = ?2",
                params![current_ms - 800 * HOUR_MS, ancient_800h],
            )
            .unwrap();
            (fresh, stale_72h, ancient_800h)
        };

        let server = start_workspace_server(temp.path(), history, None, GmailApi::default()).await;

        // Default 48h TTL: only the fresh draft is returned.
        let (status, default_json) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(status, StatusCode::OK);
        let default_ids: Vec<i64> = default_json["drafts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["message"].as_i64().unwrap())
            .collect();
        assert_eq!(default_ids, vec![fresh_id]);

        // Explicit max_age_hours=96 includes both fresh and 72h drafts, excluding 800h.
        let (status, override_json) = server
            .get_auth("/api/email-drafts/pending?max_age_hours=96")
            .await;
        assert_eq!(status, StatusCode::OK);
        let override_ids: Vec<i64> = override_json["drafts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["message"].as_i64().unwrap())
            .collect();
        assert_eq!(override_ids, vec![stale_72h_id, fresh_id]);

        // Clamping: max_age_hours=9999 clamps to 720h, still excluding the 800h draft.
        let (status, clamped_json) = server
            .get_auth("/api/email-drafts/pending?max_age_hours=9999")
            .await;
        assert_eq!(status, StatusCode::OK);
        let clamped_ids: Vec<i64> = clamped_json["drafts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["message"].as_i64().unwrap())
            .collect();
        assert_eq!(clamped_ids, vec![stale_72h_id, fresh_id]);

        // max_age_hours=0 disables cutoff and returns all suggested drafts.
        let (status, all_json) = server
            .get_auth("/api/email-drafts/pending?max_age_hours=0")
            .await;
        assert_eq!(status, StatusCode::OK);
        let all_ids: Vec<i64> = all_json["drafts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["message"].as_i64().unwrap())
            .collect();
        assert_eq!(all_ids, vec![ancient_800h_id, stale_72h_id, fresh_id]);
    }

    #[tokio::test]
    async fn propose_email_explicit_from_and_account_persist_expose_and_send() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        seed_gmail_account(&history, &vault, "acc_primary", "primary@example.com", "Primary", true, true);
        seed_gmail_account(&history, &vault, "acc_studio", "studio@example.com", "Studio", true, true);

        let (msg_from_email, msg_from_id) = {
            let mut db = history.db().unwrap();
            db.execute("UPDATE gmail_accounts SET created_ms = 1000 WHERE id = 'acc_primary'", []).unwrap();
            db.execute("UPDATE gmail_accounts SET created_ms = 2000 WHERE id = 'acc_studio'", []).unwrap();
            seed_bot_launch(&db, "bot-studio", "Studio", "studio-agent", "launch-studio", "t-studio", 501, None);
            let ts = now();
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('acc_studio', 'Studio', 'read_send', ?1)",
                [ts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('acc_primary', 'Studio', 'draft_only', ?1)",
                [ts],
            )
            .unwrap();

            // 1. Explicit 'from' by email address persists and resolves to acc_studio.
            let created = publish_for_launch(
                &mut db,
                "launch-studio",
                r#"{"to":"client@example.com","subject":"Proposal","body":"Hello from Example Studio.","from":"studio@example.com"}"#,
            )
            .unwrap();
            assert!(created);

            // Duplicate with matching 'from' + 'account' (same resolved account) deduplicates cleanly.
            let dup = publish_for_launch(
                &mut db,
                "launch-studio",
                r#"{"to":"client@example.com","subject":"Proposal","body":"Hello from Example Studio.","from":"studio@example.com","account":"acc_studio"}"#,
            )
            .unwrap();
            assert!(!dup);

            // 2. Same to/subject/body with explicit 'account' by account_id does NOT collide (different fingerprint).
            let created_primary = publish_for_launch(
                &mut db,
                "launch-studio",
                r#"{"to":"client@example.com","subject":"Proposal","body":"Hello from Example Studio.","account":"acc_primary"}"#,
            )
            .unwrap();
            assert!(created_primary);

            let mut stmt = db
                .prepare("SELECT message, requested_from FROM email_drafts ORDER BY message ASC")
                .unwrap();
            let rows: Vec<(i64, Option<String>)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].1.as_deref(), Some("studio@example.com"));
            assert_eq!(rows[1].1.as_deref(), Some("primary@example.com"));
            (rows[0].0, rows[1].0)
        };

        let (mock_api, sent_payloads, mock_task) = start_mock_gmail().await;
        let server = start_workspace_server(temp.path(), history, Some(vault), mock_api).await;

        // Verify Suggestion exposes draft.from, preferred_from, preferred_account_id, and ordered gmail_accounts.
        let (status, sug_studio) = server
            .get_auth(&format!("/api/history/local/t-studio/501/email-drafts/{msg_from_email}"))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sug_studio["draft"]["from"], "studio@example.com");
        assert_eq!(sug_studio["preferred_from"], "studio@example.com");
        assert_eq!(sug_studio["preferred_account_id"], "acc_studio");
        assert_eq!(sug_studio["gmail_accounts"][0]["id"], "acc_studio");
        assert_eq!(sug_studio["gmail_accounts"].as_array().unwrap().len(), 2);

        // Verify /api/email-drafts/pending exposes explicit from & preferred account for each draft.
        let (status, pending_json) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(status, StatusCode::OK);
        let drafts = pending_json["drafts"].as_array().unwrap();
        assert_eq!(drafts.len(), 2);
        let d_primary = drafts.iter().find(|d| d["message"] == msg_from_id).unwrap();
        assert_eq!(d_primary["from"], "primary@example.com");
        assert_eq!(d_primary["preferred_from"], "primary@example.com");
        assert_eq!(d_primary["preferred_account_id"], "acc_primary");
        assert_eq!(d_primary["gmail_accounts"][0]["id"], "acc_primary");

        let d_studio = drafts.iter().find(|d| d["message"] == msg_from_email).unwrap();
        assert_eq!(d_studio["from"], "studio@example.com");
        assert_eq!(d_studio["preferred_from"], "studio@example.com");
        assert_eq!(d_studio["preferred_account_id"], "acc_studio");
        assert_eq!(d_studio["gmail_accounts"][0]["id"], "acc_studio");

        // Send without account_id uses persisted explicit 'from'.
        let (status, sent_studio) = server
            .post_json(
                &format!("/api/history/local/t-studio/501/email-drafts/{msg_from_email}/send"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body: {sent_studio}");
        assert_eq!(sent_studio["sent_account"], "studio@example.com");

        let (status, sent_primary) = server
            .post_json(
                &format!("/api/history/local/t-studio/501/email-drafts/{msg_from_id}/send"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body: {sent_primary}");
        assert_eq!(sent_primary["sent_account"], "primary@example.com");
        assert_eq!(sent_payloads.lock().unwrap().len(), 2);

        mock_task.abort();
    }

    #[tokio::test]
    async fn propose_email_without_from_prioritizes_bot_grant_over_earlier_account() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        seed_gmail_account(&history, &vault, "acc_primary", "primary@example.com", "Primary", true, true);
        seed_gmail_account(&history, &vault, "acc_studio", "studio@example.com", "Studio", true, true);

        let message_id = {
            let mut db = history.db().unwrap();
            db.execute("UPDATE gmail_accounts SET created_ms = 1000 WHERE id = 'acc_primary'", []).unwrap();
            db.execute("UPDATE gmail_accounts SET created_ms = 2000 WHERE id = 'acc_studio'", []).unwrap();
            seed_bot_launch(&db, "bot-studio", "Studio", "studio-agent", "launch-studio", "t-studio", 502, None);
            db.execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc_studio', 'Studio', 'send_only', ?1)",
                [now()],
            )
            .unwrap();

            let created = publish_for_launch(
                &mut db,
                "launch-studio",
                r#"{"to":"lead@example.com","subject":"Intro","body":"Hi from Example Studio."}"#,
            )
            .unwrap();
            assert!(created);

            db.query_row("SELECT message FROM email_drafts LIMIT 1", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };

        let (mock_api, sent_payloads, mock_task) = start_mock_gmail().await;
        let server = start_workspace_server(temp.path(), history, Some(vault), mock_api).await;

        // Suggestion prioritizes Studio's granted account while keeping both accounts selectable.
        let (status, sug) = server
            .get_auth(&format!("/api/history/local/t-studio/502/email-drafts/{message_id}"))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(sug["draft"].get("from").is_none());
        assert_eq!(sug["preferred_from"], "studio@example.com");
        assert_eq!(sug["preferred_account_id"], "acc_studio");
        assert_eq!(sug["gmail_accounts"][0]["id"], "acc_studio");
        assert_eq!(sug["gmail_accounts"][1]["id"], "acc_primary");

        // /api/email-drafts/pending also prioritizes Studio's granted account.
        let (status, pending_json) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(status, StatusCode::OK);
        let d = &pending_json["drafts"][0];
        assert_eq!(d["preferred_from"], "studio@example.com");
        assert_eq!(d["preferred_account_id"], "acc_studio");
        assert_eq!(d["gmail_accounts"][0]["id"], "acc_studio");
        assert_eq!(d["gmail_accounts"][1]["id"], "acc_primary");

        // POST .../send without account_id sends from studio@example.com (not primary@example.com).
        let (status, sent) = server
            .post_json(
                &format!("/api/history/local/t-studio/502/email-drafts/{message_id}/send"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body: {sent}");
        assert_eq!(sent["state"], "sent");
        assert_eq!(sent["sent_account"], "studio@example.com");
        assert_eq!(sent_payloads.lock().unwrap().len(), 1);

        mock_task.abort();
    }

    #[test]
    fn propose_email_from_validation_rejects_invalid_conflicting_ungranted_and_readonly() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        // Legacy/no-Gmail setup: explicit from works, conflicting from+account rejected.
        {
            let mut db = history.db().unwrap();
            seed_bot_launch(&db, "bot-studio", "Studio", "studio-agent", "launch-legacy", "t-leg", 600, None);
            assert!(
                publish_for_launch(
                    &mut db,
                    "launch-legacy",
                    r#"{"to":"a@example.com","subject":"Legacy","body":"Hi","from":"ops@example.com"}"#,
                )
                .unwrap()
            );
            let err = publish_for_launch(
                &mut db,
                "launch-legacy",
                r#"{"to":"a@example.com","subject":"Legacy","body":"Hi","from":"ops@example.com","account":"other@example.com"}"#,
            )
            .unwrap_err();
            assert!(err.contains("Conflicting"), "{err}");
        }

        // Now connect Gmail accounts: sendable granted, sendable ungranted, read-only OAuth, read-grant.
        seed_gmail_account(&history, &vault, "acc_studio", "studio@example.com", "Studio", true, true);
        seed_gmail_account(&history, &vault, "acc_other", "other@example.com", "Other", true, true);
        seed_gmail_account(&history, &vault, "acc_ro_scope", "ro-scope@example.com", "ROScope", false, true);
        seed_gmail_account(&history, &vault, "acc_ro_grant", "ro-grant@example.com", "ROGrant", true, true);

        let mut db = history.db().unwrap();
        let ts = now();
        db.execute(
            "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('acc_studio', 'Studio', 'read_send', ?1)",
            [ts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('acc_ro_scope', 'Studio', 'draft_only', ?1)",
            [ts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('acc_ro_grant', 'Studio', 'read', ?1)",
            [ts],
        )
        .unwrap();

        // Control chars rejected.
        let err = publish_for_launch(
            &mut db,
            "launch-legacy",
            "{\"to\":\"a@example.com\",\"subject\":\"S\",\"body\":\"B\",\"from\":\"studio@example.com\\r\\nBcc: evil@example.com\"}",
        )
        .unwrap_err();
        assert!(err.contains("Invalid `from`"), "{err}");

        // Overly long (>254 bytes) rejected.
        let long_from = format!("{}@example.com", "a".repeat(250));
        let err = publish_for_launch(
            &mut db,
            "launch-legacy",
            &json!({"to":"a@example.com","subject":"S","body":"B","from":long_from}).to_string(),
        )
        .unwrap_err();
        assert!(err.contains("Invalid `from`"), "{err}");

        // Ungranted account rejected.
        let err = publish_for_launch(
            &mut db,
            "launch-legacy",
            r#"{"to":"a@example.com","subject":"S","body":"B","from":"other@example.com"}"#,
        )
        .unwrap_err();
        assert!(err.contains("not granted"), "{err}");

        // Read-only grant rejected.
        let err = publish_for_launch(
            &mut db,
            "launch-legacy",
            r#"{"to":"a@example.com","subject":"S","body":"B","from":"ro-grant@example.com"}"#,
        )
        .unwrap_err();
        assert!(err.contains("grant is `read`"), "{err}");

        // Read-only OAuth scope account rejected.
        let err = publish_for_launch(
            &mut db,
            "launch-legacy",
            r#"{"to":"a@example.com","subject":"S","body":"B","from":"ro-scope@example.com"}"#,
        )
        .unwrap_err();
        assert!(err.contains("read-only"), "{err}");

        // Conflicting from + account rejected.
        db.execute(
            "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('acc_other', 'Studio', 'draft_only', ?1)",
            [ts],
        )
        .unwrap();
        let err = publish_for_launch(
            &mut db,
            "launch-legacy",
            r#"{"to":"a@example.com","subject":"S","body":"B","from":"studio@example.com","account":"acc_other"}"#,
        )
        .unwrap_err();
        assert!(err.contains("Conflicting"), "{err}");
    }

    #[test]
    fn migration_176_adds_requested_from_and_dismiss_clears_it() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let mut db = history.db().unwrap();
        let version: usize = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert!(version >= 176, "expected user_version >= 176, got {version}");

        seed_bot_launch(&db, "bot-studio", "Studio", "studio-agent", "launch-m176", "t-m176", 701, None);
        assert!(
            publish_for_launch(
                &mut db,
                "launch-m176",
                r#"{"to":"a@example.com","subject":"Mig","body":"Body","from":"studio@example.com"}"#,
            )
            .unwrap()
        );
        let (msg, req_from): (i64, Option<String>) = db
            .query_row(
                "SELECT message, requested_from FROM email_drafts LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(req_from.as_deref(), Some("studio@example.com"));

        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        dismiss_by_message_on(&tx, msg, Some(1)).unwrap();
        tx.commit().unwrap();

        let (state, req_from_after): (String, Option<String>) = db
            .query_row(
                "SELECT state, requested_from FROM email_drafts WHERE message = ?1",
                [msg],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "dismissed");
        assert!(req_from_after.is_none());
    }

    /// Records every write that reaches Gmail as `{"to": "drafts" | "send", "body": …}`. `status` is the answer to a
    /// new draft. The thread `thread-9` holds one message.
    async fn start_mock_gmail_drafts(
        status: StatusCode,
    ) -> (GmailApi, Arc<StdMutex<Vec<Value>>>, JoinHandle<()>) {
        let (mut api, _, unused) = start_mock_gmail().await;
        unused.abort();
        let writes: Arc<StdMutex<Vec<Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let (drafts, sends) = (writes.clone(), writes.clone());
        let app = Router::new()
            .route(
                "/gmail/v1/users/me/drafts",
                axum_post(move |Json(body): Json<Value>| {
                    let drafts = drafts.clone();
                    async move {
                        let thread = body["message"]["threadId"].clone();
                        drafts.lock().unwrap().push(json!({ "to": "drafts", "body": body }));
                        (
                            status,
                            Json(json!({ "id": "r-77", "message": { "id": "m-77", "threadId": thread } })),
                        )
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/send",
                axum_post(move |Json(body): Json<Value>| {
                    let sends = sends.clone();
                    async move {
                        sends.lock().unwrap().push(json!({ "to": "send", "body": body }));
                        Json(json!({ "id": "sent-1", "threadId": "thread-9" }))
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/threads/{id}",
                axum::routing::get(|| async {
                    Json(json!({
                        "id": "thread-9",
                        "messages": [{
                            "id": "m-1",
                            "threadId": "thread-9",
                            "payload": { "headers": [
                                { "name": "Message-ID", "value": "<last@example.com>" },
                                { "name": "Subject", "value": "Lease terms" }
                            ] }
                        }]
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        api.api_base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (api, writes, task)
    }

    fn set_scopes(history: &History, account: &str, scopes: &str) {
        history
            .db()
            .unwrap()
            .execute("UPDATE gmail_accounts SET scopes=?2 WHERE id=?1", params![account, scopes])
            .unwrap();
    }

    fn grant(history: &History, account: &str, bot: &str, access: &str) {
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO gmail_bot_grants (account_id, bot_name, access, updated_ms) VALUES (?1, ?2, ?3, ?4)",
                params![account, bot, access, now()],
            )
            .unwrap();
    }

    fn only_card(history: &History) -> i64 {
        history
            .db()
            .unwrap()
            .query_row("SELECT message FROM email_drafts", [], |row| row.get(0))
            .unwrap()
    }

    /// The headers of the email in a recorded Gmail write.
    fn headers_of(write: &Value) -> String {
        let message = if write["to"] == "drafts" { &write["body"]["message"] } else { &write["body"] };
        let eml = gmail_integration::decode_gmail_base64(message["raw"].as_str().unwrap()).unwrap();
        eml.split("\r\n\r\n").next().unwrap().to_owned()
    }

    const REPLY: &str = r#"{"to":"ana@example.com","subject":"Re: Lease terms","body":"Hi Ana","account":"ops@example.com",
        "cc":"cc@example.com","bcc":"bcc@example.com","thread_id":"thread-9","in_reply_to":"<last@example.com>"}"#;

    /// Save as draft in Gmail writes the edited reply into its thread, once, and the card leaves the Inbox.
    #[tokio::test]
    async fn save_draft_writes_the_edited_reply_to_gmail_and_settles_the_card() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc", "ops@example.com", "Ops", true, true);
        grant(&history, "acc", "Alpha", "draft_only");
        {
            let mut db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            assert!(publish_for_launch(&mut db, "launch-a", REPLY).unwrap());
            // The same email again keeps the one card.
            assert!(!publish_for_launch(&mut db, "launch-a", REPLY).unwrap());
        }
        let message = only_card(&history);
        let (api, writes, mock) = start_mock_gmail_drafts(StatusCode::OK).await;
        let server = start_workspace_server(temp.path(), history.clone(), Some(vault), api).await;
        let path = format!("/api/history/local/t1/101/email-drafts/{message}");

        let (status, pending) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(status, StatusCode::OK);
        let card = &pending["drafts"][0];
        assert_eq!(card["cc"], json!(["cc@example.com"]));
        assert_eq!(card["bcc"], json!(["bcc@example.com"]));
        assert_eq!(card["thread_id"], "thread-9");
        assert_eq!(card["gmail_accounts"][0]["can_send"], true);
        assert_eq!(card["gmail_accounts"][0]["can_draft"], true);

        let (status, saved) = server
            .post_json(
                &format!("{path}/save-draft"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({
                    "revision": 1,
                    "account_id": "acc",
                    "to": ["edited@example.com"],
                    "subject": "Re: Lease terms",
                    "body": "Edited body",
                    "cc": ["cc@example.com"],
                    "bcc": ["bcc@example.com"]
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body: {saved}");
        assert_eq!(saved["state"], "saved_draft");
        assert_eq!(saved["revision"], 3);
        assert_eq!(saved["saved_account"], "ops@example.com");
        assert_eq!(saved["gmail_draft_id"], "r-77");
        assert!(saved["saved_at_ms"].is_i64());
        assert_eq!(saved["draft"]["to"], "edited@example.com");
        assert_eq!(saved["draft"]["body"], "Edited body");
        assert!(saved.get("sent_at_ms").is_none());
        {
            let writes = writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0]["to"], "drafts");
            assert_eq!(writes[0]["body"]["message"]["threadId"], "thread-9");
            let headers = headers_of(&writes[0]);
            for line in [
                "From: ops@example.com",
                "To: edited@example.com",
                "Cc: cc@example.com",
                "Bcc: bcc@example.com",
                "In-Reply-To: <last@example.com>",
                "References: <last@example.com>",
            ] {
                assert!(headers.lines().any(|have| have == line), "{line} in {headers}");
            }
        }

        let (_, pending) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(pending["drafts"], json!([]));
        for action in ["save-draft", "send", "dismiss"] {
            let (status, refused) = server
                .post_json(
                    &format!("{path}/{action}"),
                    &server.origin,
                    Some(TEST_TOKEN),
                    &json!({ "revision": 3 }),
                )
                .await;
            assert_eq!(status, StatusCode::CONFLICT, "{action}");
            assert_eq!(refused["error"], SAVED_CONFLICT, "{action}");
        }
        assert_eq!(writes.lock().unwrap().len(), 1);
        mock.abort();
    }

    /// Send keeps the thread and the copies too, but only when the app showed the copies to the person.
    #[tokio::test]
    async fn send_keeps_the_thread_and_refuses_copies_the_app_did_not_show() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc", "ops@example.com", "Ops", true, true);
        seed_gmail_account(&history, &vault, "other", "two@example.com", "Two", true, true);
        grant(&history, "acc", "Alpha", "draft_only");
        {
            let mut db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            assert!(publish_for_launch(&mut db, "launch-a", REPLY).unwrap());
        }
        let message = only_card(&history);
        let (api, writes, mock) = start_mock_gmail_drafts(StatusCode::OK).await;
        let server = start_workspace_server(temp.path(), history.clone(), Some(vault), api).await;
        let send = format!("/api/history/local/t1/101/email-drafts/{message}/send");
        let shown = json!({
            "revision": 1, "account_id": "other", "cc": ["cc@example.com"], "bcc": ["bcc@example.com"]
        });
        for (request, reason) in [
            (json!({ "revision": 1 }), "Cc or Bcc"),
            (json!({ "revision": 1, "cc": ["cc@example.com"] }), "changed"),
        ] {
            let (status, refused) = server
                .post_json(&send, &server.origin, Some(TEST_TOKEN), &request)
                .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(refused["error"].as_str().unwrap().contains(reason), "{refused}");
        }
        assert!(writes.lock().unwrap().is_empty());

        let (status, sent) = server.post_json(&send, &server.origin, Some(TEST_TOKEN), &shown).await;
        assert_eq!(status, StatusCode::OK, "body: {sent}");
        assert_eq!(sent["state"], "sent");
        let writes = writes.lock().unwrap();
        assert_eq!(writes[0]["to"], "send");
        // The thread is in the mailbox the bot named, not in the one the person chose.
        assert!(writes[0]["body"].get("threadId").is_none());
        assert!(headers_of(&writes[0]).contains("In-Reply-To: <last@example.com>"));
        mock.abort();
    }

    /// Each button follows the permission it needs, and the refusal says what to do.
    #[tokio::test]
    async fn save_and_send_follow_the_permissions_of_the_account() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc", "ops@example.com", "Ops", true, true);
        let message = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            // No recipient yet: a draft may lack it, a sent email may not.
            seed_draft(&db, "launch-a", "t1", 101, "alpha-agent", "", "", "Body", "suggested", 1)
        };
        let (api, writes, mock) = start_mock_gmail_drafts(StatusCode::OK).await;
        let server = start_workspace_server(temp.path(), history.clone(), Some(vault), api).await;
        let path = format!("/api/history/local/t1/101/email-drafts/{message}");
        let ready = json!({ "revision": 1, "to": ["ana@example.com"], "subject": "Hi" });

        // Connected before drafts were allowed: send only.
        set_scopes(&history, "acc", &gmail_oauth::scope_string_for(true, false));
        let (_, card) = server.get_auth(&path).await;
        assert_eq!(card["gmail_accounts"][0]["can_send"], true);
        assert_eq!(card["gmail_accounts"][0]["can_draft"], false);
        for request in [json!({ "revision": 1 }), json!({ "revision": 1, "account_id": "acc" })] {
            let (status, refused) = server
                .post_json(&format!("{path}/save-draft"), &server.origin, Some(TEST_TOKEN), &request)
                .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(refused["error"].as_str().unwrap().contains("draft"), "{refused}");
        }

        // Drafts only: the card still offers the account, and Send says why it cannot.
        set_scopes(&history, "acc", &gmail_oauth::scope_string_for(false, true));
        let (_, card) = server.get_auth(&path).await;
        assert_eq!(card["preferred_account_id"], Value::Null);
        assert_eq!(card["gmail_accounts"][0]["can_send"], false);
        assert_eq!(card["gmail_accounts"][0]["can_draft"], true);
        let mut chosen = ready.clone();
        chosen["account_id"] = json!("acc");
        let (status, refused) = server
            .post_json(&format!("{path}/send"), &server.origin, Some(TEST_TOKEN), &chosen)
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(refused["error"].as_str().unwrap().contains("save drafts but not send"), "{refused}");
        let (status, saved) = server
            .post_json(
                &format!("{path}/save-draft"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1 }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body: {saved}");
        assert_eq!(saved["state"], "saved_draft");
        assert_eq!(writes.lock().unwrap().len(), 1);
        mock.abort();
    }

    /// A save that Gmail refuses keeps the edits and opens the card again. One that never ended does so later.
    #[tokio::test]
    async fn a_failed_or_interrupted_save_opens_the_card_again() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc", "ops@example.com", "Ops", true, true);
        let message = {
            let db = history.db().unwrap();
            seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
            seed_draft(&db, "launch-a", "t1", 101, "alpha-agent", "a@example.com", "S", "B", "suggested", 1)
        };
        let (api, _writes, mock) = start_mock_gmail_drafts(StatusCode::FORBIDDEN).await;
        let server = start_workspace_server(temp.path(), history.clone(), Some(vault), api).await;
        let path = format!("/api/history/local/t1/101/email-drafts/{message}");
        let (status, refused) = server
            .post_json(
                &format!("{path}/save-draft"),
                &server.origin,
                Some(TEST_TOKEN),
                &json!({ "revision": 1, "body": "Edited" }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(refused["error"].as_str().unwrap().contains("403"), "{refused}");
        let (_, card) = server.get_auth(&path).await;
        assert_eq!(card["state"], "suggested");
        assert_eq!(card["draft"]["body"], "Edited");
        assert_eq!(card["revision"], 3);

        let hold = |since: i64| {
            history
                .db()
                .unwrap()
                .execute(
                    "UPDATE email_drafts SET state='saving',saving_since_ms=?2 WHERE message=?1",
                    params![message, since],
                )
                .unwrap();
        };
        hold(now());
        let (_, pending) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(pending["drafts"], json!([]));
        let (status, busy) = server
            .post_json(&format!("{path}/send"), &server.origin, Some(TEST_TOKEN), &json!({ "revision": 3 }))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(busy["error"], SAVING_CONFLICT);
        hold(now() - SAVE_STALE_MS - 1);
        let (_, pending) = server.get_auth("/api/email-drafts/pending").await;
        assert_eq!(pending["drafts"][0]["state"], "suggested");
        assert_eq!(pending["drafts"][0]["revision"], 4);
        mock.abort();
    }

    /// The `gmail_draft` tool makes the same card as `propose-email` and writes nothing to Gmail. A bot that can read
    /// the thread gets its subject and Message-ID filled in.
    #[tokio::test]
    async fn gmail_draft_tool_makes_the_same_card_and_leaves_gmail_alone() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_gmail_account(&history, &vault, "acc", "ops@example.com", "Ops", true, true);
        grant(&history, "acc", "Alpha", "read_draft");
        seed_bot_launch(
            &history.db().unwrap(), "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None,
        );
        let (api, writes, mock) = start_mock_gmail_drafts(StatusCode::OK).await;
        let workspace = test_workspace(temp.path(), history.clone(), Some(vault), None, 0);
        let draft = |args: Value| {
            let (workspace, api) = (&workspace, &api);
            async move {
                let ask = gmail_integration::parse_mcp_call("gmail_draft", &args).unwrap().unwrap();
                let answer = gmail_integration::answer_with_api(
                    workspace, Ok("local".to_owned()), "launch-a", ask, api,
                )
                .await?;
                Ok::<Value, String>(serde_json::from_str(&answer).unwrap())
            }
        };

        let reply = draft(json!({
            "to": "ana@example.com", "body": "Hi Ana", "cc": "cc@example.com", "bcc": "bcc@example.com",
            "thread_id": "thread-9", "account": "Ops"
        }))
        .await
        .unwrap();
        assert_eq!(reply["proposed"], true);
        assert_eq!(reply["saved_in_gmail"], false);
        assert_eq!(reply["sent"], false);
        assert_eq!(reply["subject"], "Re: Lease terms");
        assert_eq!(reply["account"], "ops@example.com");
        // `propose-email` with the same reply finds that card.
        assert!(!publish_for_launch(&mut history.db().unwrap(), "launch-a", REPLY).unwrap());
        {
            let db = history.db().unwrap();
            let cards = list_pending_drafts(&db, None, None, now()).unwrap();
            assert_eq!(cards.len(), 1);
            assert_eq!(cards[0].message, reply["card_id"].as_i64().unwrap());
            assert_eq!(cards[0].in_reply_to.as_deref(), Some("<last@example.com>"));
            assert_eq!(cards[0].from.as_deref(), Some("ops@example.com"));
        }

        let fresh = draft(json!({ "to": "ana@example.com", "subject": "New", "body": "Hi" })).await.unwrap();
        assert_eq!(fresh["account"], Value::Null);
        let error = draft(json!({ "to": "ana@example.com", "body": "No subject" })).await.unwrap_err();
        assert!(error.contains("subject"), "{error}");
        let error = draft(json!({
            "to": "ana@example.com", "subject": "S", "body": "B", "account": "someone@else.com"
        }))
        .await
        .unwrap_err();
        assert!(error.contains("denied"), "{error}");
        assert!(writes.lock().unwrap().is_empty());
        mock.abort();
    }

    #[test]
    fn a_reply_proposal_needs_its_headers_and_its_mailbox() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let mut db = history.db().unwrap();
        seed_bot_launch(&db, "bot-alpha", "Alpha", "alpha-agent", "launch-a", "t1", 101, None);
        for (extra, reason) in [
            (r#""thread_id":"thread-9","from":"ops@example.com""#, "in_reply_to"),
            (r#""thread_id":"thread-9","in_reply_to":"<a@b.com>""#, "account"),
            (r#""thread_id":"../x","in_reply_to":"<a@b.com>""#, "reply IDs"),
            (r#""in_reply_to":"<a@b.com>\r\nBcc: x@example.com""#, "reply IDs"),
            (r#""bcc":"Ana <ana@example.com>""#, "addresses"),
            (r#""unknown":1"#, "Use JSON"),
        ] {
            let input = format!(r#"{{"to":"a@example.com","subject":"S","body":"B",{extra}}}"#);
            let error = publish_for_launch(&mut db, "launch-a", &input).unwrap_err();
            assert!(error.contains(reason), "{extra}: {error}");
        }
    }

    /// Version 181 keeps every card, and a replay keeps the columns it added.
    #[test]
    fn migration_181_keeps_cards_and_can_be_replayed() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        history::migrate(&db, None).unwrap();
        // Back to the columns of version 180.
        for column in [
            "cc", "bcc", "in_reply_to", "thread_id", "saving_since_ms", "saved_account", "saved_at_ms", "gmail_draft_id",
        ] {
            db.execute_batch(&format!("ALTER TABLE email_drafts DROP COLUMN {column};")).unwrap();
        }
        db.execute_batch(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key)
                 VALUES (1, 'local', 't1', 100, 'bot', 'task', 'sent', 'launch', 100, 'L1');
             INSERT INTO journal (id, reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                 VALUES (2, 'L1', 'local', 't1', 100, 'bot', 'reply', 'received', 'draft', 'Email draft', 101);
             INSERT INTO email_drafts (message, launch, recipients, subject, body, fingerprint, state, sent_account, requested_from)
                 VALUES (2, 'L1', 'a@example.com', 'S', 'B', x'01', 'sent', 'ops@example.com', 'ops@example.com');
             INSERT INTO outbound_drafts (id, owner, project, legacy_message)
                 VALUES ('00000000000000000000000000000001', 'bot', 'proj', 2);
             PRAGMA user_version = 180;",
        )
        .unwrap();
        history::migrate(&db, None).unwrap();
        let kept: (String, String, String) = db
            .query_row(
                "SELECT state, sent_account, requested_from FROM email_drafts WHERE message = 2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(kept, ("sent".into(), "ops@example.com".into(), "ops@example.com".into()));
        let broken = db
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |_| Ok(()))
            .unwrap()
            .count();
        assert_eq!(broken, 0);

        db.execute_batch(
            "UPDATE email_drafts SET state='saved_draft', gmail_draft_id='r-1', cc='cc@example.com';
             PRAGMA user_version = 180;",
        )
        .unwrap();
        history::migrate(&db, None).unwrap();
        let saved: (String, String, String) = db
            .query_row(
                "SELECT state, gmail_draft_id, cc FROM email_drafts WHERE message = 2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(saved, ("saved_draft".into(), "r-1".into(), "cc@example.com".into()));
    }
}
