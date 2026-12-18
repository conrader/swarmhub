use crate::{
    ApiError, Workspace, agent, bots,
    core::Failure,
    file_download_response,
    gmail_integration::{self, GmailApi, SendableAccount},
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
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

const BODY_LIMIT: usize = 24 * 1024;
const REQUEST_LIMIT: usize = 160 * 1024;
const PENDING_LIMIT: usize = 50;
const PREVIEW_CHARS: usize = 200;
const FILENAME: &str = "swarmhub-email-draft.eml";
const CHANGED: ApiError = ApiError::Conflict(
    "This email draft changed. Close and reopen it to review the latest version.",
);

static IN_FLIGHT_SENDS: OnceLock<Mutex<HashSet<(PathBuf, i64)>>> = OnceLock::new();

struct SendGuard {
    key: (PathBuf, i64),
}

impl SendGuard {
    fn acquire(path: PathBuf, message: i64) -> Result<Self, ApiError> {
        let set = IN_FLIGHT_SENDS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = set.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (path, message);
        if !guard.insert(key.clone()) {
            return Err(ApiError::Conflict(
                "This email draft is already being sent.",
            ));
        }
        Ok(Self { key })
    }
}

impl Drop for SendGuard {
    fn drop(&mut self) {
        if let Some(set) = IN_FLIGHT_SENDS.get() {
            let mut guard = set.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&self.key);
        }
    }
}

#[derive(Deserialize)]
struct Location {
    core: String,
    id: String,
    created: u64,
    message: i64,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    to: String,
    subject: String,
    body: String,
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
}

#[derive(Deserialize)]
struct PendingQuery {
    #[serde(default)]
    bot: Option<String>,
}

#[derive(Serialize)]
struct PendingResponse {
    drafts: Vec<PendingEmailDraft>,
}

#[derive(Serialize)]
struct DraftSession {
    core: String,
    address: String,
    created_ms: u64,
}

#[derive(Serialize)]
struct PendingEmailDraft {
    message: i64,
    bot_id: String,
    bot_name: String,
    session: DraftSession,
    state: String,
    revision: i64,
    created_ms: i64,
    to: Vec<String>,
    subject: String,
    body_preview: String,
    body: String,
    gmail_accounts: Vec<SendableAccount>,
}

#[derive(Serialize)]
struct Suggestion {
    state: String,
    revision: i64,
    draft: Option<Draft>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    can_stage: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    staged: Option<Version>,
    comms: bool,
    verified_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_message_id: Option<String>,
    gmail_accounts: Vec<SendableAccount>,
}

pub fn routes() -> Router<Workspace> {
    routes_with_gmail_api(GmailApi::default())
}

pub(crate) fn routes_with_gmail_api(api: GmailApi) -> Router<Workspace> {
    let send_api = Arc::new(api);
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
                async move { send_with_api(state, path, body, &api).await }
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
        "SELECT d.state,d.revision,d.recipients,d.subject,d.body,d.sent_account,d.sent_at_ms,d.sent_message_id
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
                sent_account: row.get(5)?,
                sent_at_ms: row.get(6)?,
                sent_message_id: row.get(7)?,
                gmail_accounts: Vec::new(),
            })
        },
    )
    .optional()
    .map_err(StoreError::from)?
    .ok_or(ApiError::NotFound)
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
    result.gmail_accounts = gmail_integration::list_sendable_accounts(db)?;
    Ok(())
}

async fn read(
    State(w): State<Workspace>,
    Path(at): Path<Location>,
) -> Result<Json<Suggestion>, parks::Error> {
    let mut db = w.history.db()?;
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
    if current.state == "dismissed" || current.state == "sent" || current.revision != input.revision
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

impl Draft {
    fn normalize(self) -> Result<Self, Failure> {
        if self.to.len() > 1024 || self.to.chars().any(control) {
            return Err(Failure::Input(
                "Enter up to ten email addresses separated by commas.",
            ));
        }
        let raw = self.to.trim();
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
        Ok(Self {
            to: addresses.join(", "),
            subject: self.subject.trim().to_owned(),
            body,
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
    address_header(&mut headers, "To", &draft.to);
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
    let draft = review.draft.normalize()?;
    let revision = {
        let mut db = w.history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let current = suggestion(&tx, &at)?;
        if current.state == "dismissed" {
            return Err(ApiError::Conflict("This email draft was dismissed."));
        }
        if current.state == "sent" {
            return Err(ApiError::Conflict("This email draft was already sent."));
        }
        if outbound::latest_legacy(&tx, at.message).map_err(|_| StoreError)?.is_some() {
            return Err(ApiError::Conflict("Open the staged draft to download its saved revision."));
        }
        // A retry of the exact accepted contents always produces the same
        // file without changing the saved record, even with an older revision.
        if current.state == "reviewed" && current.draft.as_ref() == Some(&draft) {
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

async fn dismiss(
    State(w): State<Workspace>,
    Path(at): Path<Location>,
    Json(review): Json<Dismiss>,
) -> Result<Json<Value>, ApiError> {
    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    let current = suggestion(&tx, &at)?;
    if outbound::latest_legacy(&tx, at.message).map_err(|_| StoreError)?.is_some() {
        return Err(ApiError::Conflict("Manage the staged draft from Approvals."));
    }
    if current.state == "sent" {
        return Err(ApiError::Conflict("This email draft was already sent."));
    }
    if current.state != "dismissed" {
        if current.revision != review.revision {
            return Err(CHANGED);
        }
        tx.execute(
            "UPDATE email_drafts SET recipients=NULL,subject=NULL,body=NULL,state='dismissed',revision=revision+1 WHERE message=?1",
            [at.message],
        ).map_err(StoreError::from)?;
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
    let draft: Draft =
        serde_json::from_str(input).map_err(|_| "Use JSON with to, subject, and body.".to_owned())?;
    let draft = draft
        .normalize()
        .map_err(|_| "Check the draft addresses, subject, and plain-text body.".to_owned())?;
    let encoded = serde_json::to_vec(&draft).map_err(|_| "Could not encode email draft.".to_owned())?;
    let fingerprint = digest(&SHA256, &encoded);
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| publish_error(e).to_owned())?;
    match bots::of_launch(&tx, launch).map_err(|e| publish_error(e).to_owned())? {
        bots::Who::Bot(bot) => {
            crate::gmail_integration::ensure_bot_can_propose_email(&tx, &bot.name, Some(&bot.id))?;
        }
        bots::Who::Helper => {
            if crate::gmail_integration::has_enabled_gmail_accounts(&tx)
                .map_err(|e| publish_error(e).to_owned())?
            {
                return Err(
                    "Gmail draft permission is strictly scoped per registered bot and is not granted to helper sessions."
                        .to_owned(),
                );
            }
        }
        bots::Who::Nobody => {}
    }
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM email_drafts WHERE launch=?1 AND fingerprint=?2)",
            params![launch, fingerprint.as_ref()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| publish_error(e).to_owned())?
    {
        return Ok(false);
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
        "INSERT INTO email_drafts(message,launch,recipients,subject,body,fingerprint) VALUES(?1,?2,?3,?4,?5,?6)",
        params![message, launch, draft.to, draft.subject, draft.body, fingerprint.as_ref()],
    )
    .map_err(|e| publish_error(e).to_owned())?;
    tx.commit().map_err(|e| publish_error(e).to_owned())?;
    Ok(true)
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
            println!("Email draft added to the conversation for review. Nothing was sent.");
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

enum SendError {
    BadRequest(&'static str),
    Api(ApiError),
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
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SendError::BadRequest(
            "Enter at least one recipient email address before sending.",
        ));
    }
    let parts: Vec<String> = trimmed.split(',').map(|s| s.trim().to_owned()).collect();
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
    api: &GmailApi,
) -> Result<Json<Suggestion>, SendError> {
    if let Some(ref account_id) = input.account_id
        && (account_id.len() > 254 || account_id.chars().any(control))
    {
        return Err(SendError::BadRequest("Invalid Gmail account identifier."));
    }
    let override_to = match input.to.as_deref() {
        Some(list) => Some(normalize_send_recipients_list(list)?),
        None => None,
    };
    let override_subject = match input.subject.as_deref() {
        Some(subject) => Some(normalize_send_subject(subject)?),
        None => None,
    };
    let override_body = match input.body.as_deref() {
        Some(body) => Some(normalize_send_body(body)?),
        None => None,
    };

    let _in_flight = SendGuard::acquire(w.history.file().to_path_buf(), at.message)?;

    let (recipients, subject, body, account) = {
        let mut db = w.history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let current = suggestion(&tx, &at)?;
        if outbound::latest_legacy(&tx, at.message)
            .map_err(|_| StoreError)?
            .is_some()
        {
            return Err(ApiError::Conflict("Manage the staged draft from Approvals.").into());
        }
        if current.state == "sent" {
            return Err(ApiError::Conflict("This email draft was already sent.").into());
        }
        if current.state == "dismissed" {
            return Err(ApiError::Conflict("This email draft was dismissed.").into());
        }
        if current.revision != input.revision {
            return Err(CHANGED.into());
        }
        let stored = current
            .draft
            .ok_or(ApiError::Conflict("This email draft has no content."))?;

        let recipients = match override_to {
            Some(list) => list,
            None => normalize_send_recipients_csv(&stored.to)?,
        };
        let subject = match override_subject {
            Some(value) => value,
            None => normalize_send_subject(&stored.subject)?,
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
        let account = gmail_integration::resolve_person_send_account(
            &tx,
            input.account_id.as_deref(),
            preferred_from.as_deref(),
        )?;
        (recipients, subject, body, account)
    };

    let vault = w.vault.as_ref().ok_or(ApiError::Conflict(
        "SwarmHub Vault must be configured to send Gmail messages.",
    ))?;

    let send_ts = now();
    let rfc_message_id = format!(
        "<draft-{}-r{}-{}@outbound.swarmhub.invalid>",
        at.message, input.revision, send_ts
    );
    let email = Email {
        sender: account.email.clone(),
        to: recipients.clone(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: subject.clone(),
        in_reply_to: None,
        thread_id: None,
        body: body.clone(),
    };
    let provider_id = gmail_integration::send_person_email_with_api(
        &w.history,
        vault,
        api,
        &account,
        &email,
        &rfc_message_id,
        send_ts,
    )
    .await?;
    let sent_message_id = provider_id
        .filter(|id| !id.is_empty())
        .unwrap_or(rfc_message_id);
    let recorded_ts = now();
    let recipients_csv = recipients.join(", ");

    let mut db = w.history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    let updated = tx
        .execute(
            "UPDATE email_drafts
             SET recipients=?2,
                 subject=?3,
                 body=?4,
                 state='sent',
                 revision=revision+1,
                 sent_account=?5,
                 sent_at_ms=?6,
                 sent_message_id=?7
             WHERE message=?1 AND revision=?8 AND state IN ('suggested','reviewed')",
            params![
                at.message,
                recipients_csv,
                subject,
                body,
                account.email,
                recorded_ts,
                sent_message_id,
                input.revision
            ],
        )
        .map_err(StoreError::from)?;
    if updated != 1 {
        return Err(CHANGED.into());
    }
    let mut result = suggestion(&tx, &at)?;
    populate_suggestion_context(&w, &tx, at.message, &mut result)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(Json(result))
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
    let gmail_accounts = gmail_integration::list_sendable_accounts(&db)?;
    let mut stmt = db
        .prepare(
            "SELECT d.message, d.launch, j.core_id, j.address, j.created_ms,
                    d.state, d.revision, j.at_ms, d.recipients, d.subject, d.body
             FROM email_drafts d
             JOIN journal j ON j.id = d.message
             WHERE d.state = 'suggested'
             ORDER BY d.message DESC",
        )
        .map_err(StoreError::from)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, u64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(StoreError::from)?;

    let mut drafts = Vec::new();
    for (
        message,
        launch,
        core,
        address,
        session_created_ms,
        state,
        revision,
        created_ms,
        recipients,
        subject,
        body,
    ) in rows
    {
        if drafts.len() >= PENDING_LIMIT {
            break;
        }
        let bots::Who::Bot(bot) = bots::of_launch(&db, &launch).map_err(StoreError::from)? else {
            continue;
        };
        if let Some(filter) = bot_filter
            && bot.id != filter
        {
            continue;
        }
        let to = recipients
            .as_deref()
            .map(parse_recipients_csv)
            .unwrap_or_default();
        let subject = subject.unwrap_or_default();
        let body = body.unwrap_or_default();
        drafts.push(PendingEmailDraft {
            message,
            bot_id: bot.id,
            bot_name: bot.name,
            session: DraftSession {
                core,
                address,
                created_ms: session_created_ms,
            },
            state,
            revision,
            created_ms,
            to,
            subject,
            body_preview: body_preview(&body),
            body,
            gmail_accounts: gmail_accounts.clone(),
        });
    }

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

    async fn start_workspace_server(
        root: &std::path::Path,
        history: History,
        vault: Option<Vault>,
        api: GmailApi,
    ) -> TestServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let workspace = Workspace {
            core: Core(root.join("core.sock")),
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
            vault,
            slack: None,
            browser_boxes: Default::default(),
            port,
            token: TEST_TOKEN.to_owned(),
        };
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
            json!([{"id": "acc_send", "email": "ops@example.com", "label": "Ops"}])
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
        assert_eq!(suggestion["revision"], 2);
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
            json!([{"id": "acc_send", "email": "ops@example.com", "label": "Ops"}])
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
                &json!({ "revision": 2 }),
            )
            .await;
        assert_eq!(retry_new_status, StatusCode::CONFLICT);
        assert_eq!(sent_payloads.lock().unwrap().len(), 1);

        // GET suggestion reflects sent state and receipt metadata
        let (fetched_status, fetched_json) = server.get_auth(&path).await;
        assert_eq!(fetched_status, StatusCode::OK);
        assert_eq!(fetched_json["state"], "sent");
        assert_eq!(fetched_json["revision"], 2);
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
    }
}
