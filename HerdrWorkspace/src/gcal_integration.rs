//! Native Google Calendar API v3 integration: operator management routes, per-bot access control,
//! MCP tool definitions/parsers, and `swarmhub-herdr gcal ...` CLI.

use crate::{
    ApiError, Workspace,
    core::Failure,
    gcal_oauth::{
        self, ClientCredentials, GOOGLE_CALENDAR_API_BASE, GOOGLE_TOKEN_URL, SCOPE_READ_WRITE,
        TokenBundle, bounded_bytes, load_client_credentials, read_token_bundle, sanitize_label,
        valid_credential, write_token_bundle,
    },
    history::{History, StoreError, now},
    vault::Vault,
};
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    routing::{get, patch, post, put},
};
use chrono::{DateTime, FixedOffset, NaiveDate};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Client, StatusCode, Url};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{LazyLock, Mutex},
    time::Duration,
};

pub(crate) const CLI_USAGE: &str = "Google Calendar (granted bots):
  swarmhub-herdr gcal calendars [--account ID_OR_EMAIL]
  swarmhub-herdr gcal events --from RFC3339 --to RFC3339 [--calendar ID] [--query Q] [--limit N] [--account ID_OR_EMAIL]
  swarmhub-herdr gcal freebusy --from RFC3339 --to RFC3339 [--calendars ID1,ID2] [--account ID_OR_EMAIL]
  swarmhub-herdr gcal create --summary TEXT --start RFC3339 --end RFC3339 [--description TEXT] [--location TEXT] [--attendees A,B] [--calendar ID] [--timezone TZ] [--account ID_OR_EMAIL]
  swarmhub-herdr gcal update --event-id ID [--calendar ID] [--summary TEXT] [--start RFC3339] [--end RFC3339] [--description TEXT] [--location TEXT] [--attendees A,B] [--timezone TZ] [--account ID_OR_EMAIL]
  swarmhub-herdr gcal delete --event-id ID [--calendar ID] [--account ID_OR_EMAIL]";

const ACCESS_NONE: &str = "none";
const ACCESS_READ: &str = "read";
const ACCESS_READ_WRITE: &str = "read_write";

const MAX_EVENT_LIMIT: u32 = 50;
const DEFAULT_EVENT_LIMIT: u32 = 25;
const MAX_FREEBUSY_CALENDARS: usize = 20;
const MAX_ATTENDEES: usize = 50;
const MAX_API_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const TOKEN_REFRESH_MARGIN_MS: i64 = 60_000;

/// RFC 3986 path-segment percent encoding set (preserves unreserved chars `-._~`).
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Clone)]
struct CachedToken {
    access_token: String,
    expires_at_ms: i64,
}

static TOKEN_CACHE: LazyLock<Mutex<HashMap<String, CachedToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static PROD_HTTP: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(25))
        .build()
        .expect("fixed Google Calendar HTTP client")
});

pub(crate) fn evict_cached_token(account_id: &str) {
    if let Ok(mut guard) = TOKEN_CACHE.lock() {
        guard.remove(account_id);
    }
}

fn read_cached_token(account_id: &str, now_ms: i64) -> Option<String> {
    let guard = TOKEN_CACHE.lock().ok()?;
    let cached = guard.get(account_id)?;
    if cached.expires_at_ms > now_ms.saturating_add(TOKEN_REFRESH_MARGIN_MS) {
        Some(cached.access_token.clone())
    } else {
        None
    }
}

fn store_cached_token(account_id: &str, access_token: String, expires_at_ms: i64) {
    if let Ok(mut guard) = TOKEN_CACHE.lock() {
        guard.insert(
            account_id.to_owned(),
            CachedToken {
                access_token,
                expires_at_ms,
            },
        );
    }
}

#[derive(Clone, Debug)]
struct AccountRow {
    id: String,
    email: String,
    label: String,
    scopes: String,
    default_calendar_id: String,
    timezone: String,
    enabled: bool,
    vault_token_key: String,
    last_sync_ms: Option<i64>,
    last_error: Option<String>,
    created_ms: i64,
    updated_ms: i64,
}

/// Public operator-facing view of a connected Google Calendar account. NEVER includes tokens or vault keys.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AccountView {
    pub id: String,
    pub email: String,
    pub label: String,
    pub scopes: String,
    pub default_calendar_id: String,
    pub timezone: String,
    pub enabled: bool,
    pub last_sync_ms: Option<i64>,
    pub last_error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub grants: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
struct BotSummary {
    id: String,
    name: String,
}

#[derive(Clone, Debug, Serialize)]
struct AccountsListing {
    oauth_configured: bool,
    oauth_mode: &'static str,
    oauth_source: Option<&'static str>,
    vault_configured: bool,
    redirect_uri: String,
    bots: Vec<BotSummary>,
    accounts: Vec<AccountView>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToggleBody {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchAccountBody {
    label: Option<String>,
    default_calendar_id: Option<String>,
    timezone: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutGrantsBody {
    grants: BTreeMap<String, String>,
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/integrations/gcal/accounts", get(list_accounts_route))
        .route(
            "/api/integrations/gcal/accounts/{id}",
            patch(patch_account_route).delete(delete_account_route),
        )
        .route(
            "/api/integrations/gcal/accounts/{id}/toggle",
            post(toggle_account_route),
        )
        .route(
            "/api/integrations/gcal/accounts/{id}/grants",
            put(put_grants_route),
        )
        .route(
            "/api/integrations/gcal/accounts/{id}/test",
            post(test_account_route),
        )
}

fn parse_json<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(value)| value)
        .map_err(|_| Failure::Input("Invalid JSON request body.").into())
}

fn valid_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_calendar_id(id: &str) -> Result<&str, String> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed == "."
        || trimmed == ".."
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("Calendar ID must be 1 to 256 non-whitespace printable characters.".into());
    }
    Ok(trimmed)
}

fn valid_event_id(id: &str) -> Result<&str, String> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed == "."
        || trimmed == ".."
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '?')
    {
        return Err("Event ID must be 1 to 256 safe printable characters.".into());
    }
    Ok(trimmed)
}

fn valid_timezone(tz: &str) -> Result<&str, String> {
    let trimmed = tz.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("Timezone must be a valid IANA timezone such as UTC or Europe/Warsaw.".into());
    }
    trimmed
        .parse::<chrono_tz::Tz>()
        .map(|_| trimmed)
        .map_err(|_| format!("Invalid IANA timezone `{trimmed}`. Use e.g. UTC or Europe/Warsaw."))
}

fn valid_access(access: &str) -> Result<&'static str, Failure> {
    match access {
        ACCESS_NONE => Ok(ACCESS_NONE),
        ACCESS_READ => Ok(ACCESS_READ),
        ACCESS_READ_WRITE => Ok(ACCESS_READ_WRITE),
        _ => Err(Failure::Input(
            "Bot grant access must be one of: none, read, read_write.",
        )),
    }
}

fn valid_bot_name(name: &str) -> Result<&str, Failure> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 120 || trimmed.chars().any(char::is_control) {
        return Err(Failure::Input(
            "Bot name must be 1 to 120 printable characters.",
        ));
    }
    Ok(trimmed)
}

fn valid_attendee_email(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 254
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!("Invalid attendee email `{raw}`."));
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return Err(format!("Invalid attendee email `{raw}`."));
    };
    if local.is_empty() || domain.is_empty() || !domain.contains('.') || domain.contains('@') {
        return Err(format!("Invalid attendee email `{raw}`."));
    }
    Ok(trimmed.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EventTime {
    DateTime(DateTime<FixedOffset>, String),
    Date(NaiveDate, String),
}

fn parse_rfc3339(raw: &str, field: &str) -> Result<DateTime<FixedOffset>, String> {
    let trimmed = raw.trim();
    DateTime::parse_from_rfc3339(trimmed).map_err(|_| {
        format!("Argument `{field}` must be an RFC3339 timestamp with offset (e.g. 2026-05-01T09:00:00Z or 2026-05-01T09:00:00+02:00).")
    })
}

fn parse_event_time(raw: &str, field: &str) -> Result<EventTime, String> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(EventTime::DateTime(dt, trimmed.to_owned()));
    }
    if trimmed.len() == 10
        && let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
    {
        return Ok(EventTime::Date(date, trimmed.to_owned()));
    }
    Err(format!(
        "Argument `{field}` must be an RFC3339 timestamp (e.g. 2026-05-01T09:00:00Z) or YYYY-MM-DD date."
    ))
}

fn validate_event_range(start: &EventTime, end: &EventTime) -> Result<(), String> {
    match (start, end) {
        (EventTime::DateTime(s, _), EventTime::DateTime(e, _)) => {
            if e <= s {
                return Err("Event `end` must be strictly after `start`.".into());
            }
            Ok(())
        }
        (EventTime::Date(s, _), EventTime::Date(e, _)) => {
            if e <= s {
                return Err("All-day event `end` date must be strictly after `start` date.".into());
            }
            Ok(())
        }
        _ => Err("Event `start` and `end` must both be RFC3339 timestamps or both YYYY-MM-DD dates.".into()),
    }
}

fn event_time_json(time: &EventTime, timezone: Option<&str>) -> Value {
    match time {
        EventTime::DateTime(_, raw) => {
            let mut obj = json!({ "dateTime": raw });
            if let Some(tz) = timezone {
                obj["timeZone"] = json!(tz);
            }
            obj
        }
        EventTime::Date(_, raw) => json!({ "date": raw }),
    }
}

fn load_account_row(db: &Connection, id: &str) -> Result<Option<AccountRow>, StoreError> {
    Ok(db
        .query_row(
            "SELECT id, email, label, scopes, default_calendar_id, timezone, enabled, vault_token_key, last_sync_ms, last_error, created_ms, updated_ms
             FROM gcal_accounts WHERE id = ?1",
            [id],
            row_to_account,
        )
        .optional()?)
}

fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<AccountRow> {
    Ok(AccountRow {
        id: row.get(0)?,
        email: row.get(1)?,
        label: row.get(2)?,
        scopes: row.get(3)?,
        default_calendar_id: row.get(4)?,
        timezone: row.get(5)?,
        enabled: row.get::<_, i64>(6)? != 0,
        vault_token_key: row.get(7)?,
        last_sync_ms: row.get(8)?,
        last_error: row.get(9)?,
        created_ms: row.get(10)?,
        updated_ms: row.get(11)?,
    })
}

fn load_grants_for_account(
    db: &Connection,
    account_id: &str,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut stmt = db.prepare(
        "SELECT bot_name, access FROM gcal_bot_grants WHERE account_id = ?1 ORDER BY bot_name COLLATE NOCASE",
    )?;
    let rows = stmt
        .query_map([account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().collect())
}

fn account_to_view(db: &Connection, row: AccountRow) -> Result<AccountView, StoreError> {
    let grants = load_grants_for_account(db, &row.id)?;
    Ok(AccountView {
        id: row.id,
        email: row.email,
        label: row.label,
        scopes: row.scopes,
        default_calendar_id: row.default_calendar_id,
        timezone: row.timezone,
        enabled: row.enabled,
        last_sync_ms: row.last_sync_ms,
        last_error: row.last_error,
        created_ms: row.created_ms,
        updated_ms: row.updated_ms,
        grants,
    })
}

fn list_all_account_views(db: &Connection) -> Result<Vec<AccountView>, StoreError> {
    let mut stmt = db.prepare(
        "SELECT id, email, label, scopes, default_calendar_id, timezone, enabled, vault_token_key, last_sync_ms, last_error, created_ms, updated_ms
         FROM gcal_accounts ORDER BY created_ms ASC, email COLLATE NOCASE ASC",
    )?;
    let accounts = stmt
        .query_map([], row_to_account)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut views = Vec::with_capacity(accounts.len());
    for acc in accounts {
        views.push(account_to_view(db, acc)?);
    }
    Ok(views)
}

fn list_active_bots(db: &Connection) -> Result<Vec<BotSummary>, StoreError> {
    let mut stmt = db.prepare(
        "SELECT id, name FROM bots WHERE removed_ms IS NULL ORDER BY created_ms ASC, id ASC",
    )?;
    let bots = stmt
        .query_map([], |row| {
            Ok(BotSummary {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(bots)
}

async fn list_accounts_route(State(w): State<Workspace>) -> Result<Json<AccountsListing>, ApiError> {
    let creds = load_client_credentials(&w.history, w.vault.as_ref())?;
    let (accounts, bots) = {
        let db = w.history.db()?;
        (list_all_account_views(&db)?, list_active_bots(&db)?)
    };
    Ok(Json(AccountsListing {
        oauth_configured: creds.is_some(),
        oauth_mode: crate::google_oauth_broker::mode(creds.as_ref()),
        oauth_source: creds.as_ref().map(|c| c.source()),
        vault_configured: w.vault.is_some(),
        redirect_uri: gcal_oauth::redirect_uri(w.port, creds.as_ref()),
        bots,
        accounts,
    }))
}

async fn toggle_account_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Result<Json<ToggleBody>, JsonRejection>,
) -> Result<Json<AccountView>, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    let body = parse_json(body)?;
    let db = w.history.db()?;
    let updated = db
        .execute(
            "UPDATE gcal_accounts SET enabled = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id, i64::from(body.enabled), now()],
        )
        .map_err(StoreError::from)?;
    if updated == 0 {
        return Err(ApiError::NotFound);
    }
    let row = load_account_row(&db, &id)?.ok_or(ApiError::NotFound)?;
    Ok(Json(account_to_view(&db, row)?))
}

async fn patch_account_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Result<Json<PatchAccountBody>, JsonRejection>,
) -> Result<Json<AccountView>, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    let body = parse_json(body)?;
    let label = match body.label.as_deref() {
        Some(raw) => Some(sanitize_label(Some(raw))?),
        None => None,
    };
    let default_calendar_id = match body.default_calendar_id.as_deref() {
        Some(raw) => Some(
            valid_calendar_id(raw)
                .map_err(|_| Failure::Input("Invalid default calendar ID."))?
                .to_owned(),
        ),
        None => None,
    };
    let timezone = match body.timezone.as_deref() {
        Some(raw) => Some(
            valid_timezone(raw)
                .map_err(|_| Failure::Input("Invalid IANA timezone."))?
                .to_owned(),
        ),
        None => None,
    };
    let db = w.history.db()?;
    let existing = load_account_row(&db, &id)?.ok_or(ApiError::NotFound)?;
    let next_label = label.unwrap_or(existing.label);
    let next_cal = default_calendar_id.unwrap_or(existing.default_calendar_id);
    let next_tz = timezone.unwrap_or(existing.timezone);
    db.execute(
        "UPDATE gcal_accounts SET label = ?2, default_calendar_id = ?3, timezone = ?4, updated_ms = ?5 WHERE id = ?1",
        params![id, next_label, next_cal, next_tz, now()],
    )
    .map_err(StoreError::from)?;
    let row = load_account_row(&db, &id)?.ok_or(ApiError::NotFound)?;
    Ok(Json(account_to_view(&db, row)?))
}

pub(crate) fn delete_account_and_cleanup(
    history: &History,
    vault: Option<&Vault>,
    id: &str,
) -> Result<bool, ApiError> {
    let existing = {
        let db = history.db()?;
        load_account_row(&db, id)?
    };
    let Some(account) = existing else {
        return Ok(false);
    };
    if let Some(vault) = vault {
        vault.remove_connector(history, &account.vault_token_key)?;
    }
    evict_cached_token(&account.id);
    {
        let mut db = history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        tx.execute(
            "DELETE FROM gcal_bot_grants WHERE account_id = ?1",
            [&account.id],
        )
        .map_err(StoreError::from)?;
        tx.execute("DELETE FROM gcal_accounts WHERE id = ?1", [&account.id])
            .map_err(StoreError::from)?;
        tx.commit().map_err(StoreError::from)?;
    }
    Ok(true)
}

async fn delete_account_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    let deleted = delete_account_and_cleanup(&w.history, w.vault.as_ref(), &id)?;
    if !deleted {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({ "deleted": true, "id": id })))
}

async fn put_grants_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Result<Json<PutGrantsBody>, JsonRejection>,
) -> Result<Json<AccountView>, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    let body = parse_json(body)?;
    if body.grants.len() > 200 {
        return Err(Failure::Input("Too many bot grants in one request.").into());
    }
    let mut validated: Vec<(String, &'static str)> = Vec::with_capacity(body.grants.len());
    for (bot_name, access) in &body.grants {
        let bot = valid_bot_name(bot_name)?;
        let level = valid_access(access)?;
        validated.push((bot.to_owned(), level));
    }
    let ts = now();
    let view = {
        let mut db = w.history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM gcal_accounts WHERE id = ?1)",
                [&id],
                |r| r.get(0),
            )
            .map_err(StoreError::from)?;
        if !exists {
            return Err(ApiError::NotFound);
        }
        for (bot_name, level) in &validated {
            tx.execute(
                "INSERT INTO gcal_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                    bot_name = excluded.bot_name,
                    access = excluded.access,
                    updated_ms = excluded.updated_ms",
                params![id, bot_name, level, ts],
            )
            .map_err(StoreError::from)?;
        }
        tx.execute(
            "UPDATE gcal_accounts SET updated_ms = ?2 WHERE id = ?1",
            params![id, ts],
        )
        .map_err(StoreError::from)?;
        tx.commit().map_err(StoreError::from)?;
        let row = load_account_row(&db, &id)?.ok_or(ApiError::NotFound)?;
        account_to_view(&db, row)?
    };
    Ok(Json(view))
}

async fn test_account_route(
    State(w): State<Workspace>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    let api = GcalApi::production();
    let result = test_account_connection(&w.history, w.vault.as_ref(), &api, &id).await?;
    Ok(Json(result))
}

#[derive(Clone)]
pub(crate) struct GcalApi {
    http: Client,
    token_url: Url,
    api_base: Url,
}

impl GcalApi {
    pub(crate) fn production() -> Self {
        Self {
            http: PROD_HTTP.clone(),
            token_url: Url::parse(GOOGLE_TOKEN_URL).expect("fixed token URL"),
            api_base: Url::parse(GOOGLE_CALENDAR_API_BASE).expect("fixed calendar API base"),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(base_url: &str) -> Self {
        Self {
            http: Client::builder().no_proxy().build().unwrap(),
            token_url: Url::parse(&format!("{base_url}/token")).unwrap(),
            api_base: Url::parse(&format!("{base_url}/calendar/v3")).unwrap(),
        }
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url, String> {
        let mut url = self.api_base.clone();
        let mut path = url.path().trim_end_matches('/').to_owned();
        for seg in segments {
            path.push('/');
            path.push_str(&utf8_percent_encode(seg, PATH_SEGMENT).to_string());
        }
        url.set_path(&path);
        Ok(url)
    }

    async fn refresh_access_token(
        &self,
        history: &History,
        vault: &Vault,
        creds: &ClientCredentials,
        account: &AccountRow,
    ) -> Result<String, String> {
        let bundle = read_token_bundle(vault, history, &account.vault_token_key)
            .map_err(|_| "Could not read Google Calendar token from Vault.".to_owned())?
            .ok_or_else(|| {
                "No Google Calendar token found in Vault. Reconnect the account.".to_owned()
            })?;

        let resp = creds.refresh(&self.http, self.token_url.as_str(),
            &bundle.issuer, &bundle.refresh_token)?
            .send()
            .await
            .map_err(|_| "Could not reach Google OAuth token endpoint.".to_owned())?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(format!(
                "Google OAuth token refresh failed (HTTP {status}). Reconnect the account."
            ));
        }
        let bytes = bounded_bytes(resp, 65_536)
            .await
            .map_err(|_| "Google OAuth token refresh returned an unreadable body.".to_owned())?;
        #[derive(Deserialize)]
        struct RefreshResp {
            scope: Option<String>,
            access_token: String,
            #[serde(default)]
            refresh_token: Option<String>,
            #[serde(default)]
            expires_in: Option<u64>,
        }
        let parsed: RefreshResp = serde_json::from_slice(&bytes)
            .map_err(|_| "Google OAuth token refresh returned invalid JSON.".to_owned())?;
        if !valid_credential(&parsed.access_token) {
            return Err("Google OAuth returned an invalid access token.".to_owned());
        }
        let expires_at_ms = now().saturating_add(
            (parsed.expires_in.unwrap_or(3600) as i64).saturating_mul(1000),
        );
        let consent = crate::google_scopes::Grant::Calendar {
            write: account.scopes == SCOPE_READ_WRITE,
        }.validate(parsed.scope.as_deref());
        if consent.is_err() {
            evict_cached_token(&account.id);
        }
        let rotated_refresh_token = parsed
            .refresh_token
            .filter(|t| t != &bundle.refresh_token);
        if rotated_refresh_token.as_deref().is_some_and(|t| !valid_credential(t)) {
            return Err("Google returned an invalid Calendar refresh token.".into());
        }
        let refresh_rotated = rotated_refresh_token.is_some();
        let mut updated_bundle = TokenBundle {
            issuer: creds.issuer(),
            refresh_token: rotated_refresh_token.unwrap_or(bundle.refresh_token),
            access_token: consent.is_ok().then(|| parsed.access_token.clone()),
            expires_at_ms: Some(expires_at_ms),
            scopes: bundle.scopes,
        };
        if write_token_bundle(vault, history, &account.vault_token_key, &updated_bundle).is_err()
            && refresh_rotated
        {
            updated_bundle.access_token = None;
            updated_bundle.expires_at_ms = None;
            write_token_bundle(vault, history, &account.vault_token_key, &updated_bundle)
                .map_err(|_| "Could not save rotated Google Calendar refresh token to Vault.")?;
        }
        consent?;
        store_cached_token(&account.id, parsed.access_token.clone(), expires_at_ms);
        Ok(parsed.access_token)
    }

    async fn access_token(
        &self,
        history: &History,
        vault: &Vault,
        creds: &ClientCredentials,
        account: &AccountRow,
        force_refresh: bool,
    ) -> Result<String, String> {
        let now_ms = now();
        if !force_refresh {
            if let Some(cached) = read_cached_token(&account.id, now_ms) {
                return Ok(cached);
            }
            if let Ok(Some(bundle)) = read_token_bundle(vault, history, &account.vault_token_key)
                && let (Some(tok), Some(exp)) = (bundle.access_token, bundle.expires_at_ms)
                && valid_credential(&tok)
                && exp > now_ms.saturating_add(TOKEN_REFRESH_MARGIN_MS)
            {
                store_cached_token(&account.id, tok.clone(), exp);
                return Ok(tok);
            }
        }
        self.refresh_access_token(history, vault, creds, account).await
    }

    async fn get_calendar_metadata(
        &self,
        access_token: &str,
        calendar_id: &str,
    ) -> Result<CalendarMetadata, ApiCallError> {
        let url = self
            .endpoint(&["calendars", calendar_id])
            .map_err(ApiCallError::Other)?;
        let resp = self
            .http
            .get(url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| ApiCallError::Other("Could not reach Google Calendar API.".into()))?;
        parse_json_response(resp).await
    }

    async fn list_calendars(
        &self,
        access_token: &str,
    ) -> Result<Vec<CalendarSummary>, ApiCallError> {
        let url = self
            .endpoint(&["users", "me", "calendarList"])
            .map_err(ApiCallError::Other)?;
        let resp = self
            .http
            .get(url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| ApiCallError::Other("Could not reach Google Calendar API.".into()))?;
        #[derive(Deserialize)]
        struct ListResp {
            #[serde(default)]
            items: Vec<CalendarListItem>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct CalendarListItem {
            id: String,
            #[serde(default)]
            summary: String,
            #[serde(default)]
            primary: bool,
            #[serde(default)]
            time_zone: Option<String>,
            #[serde(default)]
            access_role: Option<String>,
        }
        let list: ListResp = parse_json_response(resp).await?;
        Ok(list
            .items
            .into_iter()
            .map(|c| CalendarSummary {
                id: c.id,
                summary: c.summary,
                primary: c.primary,
                time_zone: c.time_zone.unwrap_or_else(|| "UTC".into()),
                access_role: c.access_role.unwrap_or_else(|| "reader".into()),
            })
            .collect())
    }

    async fn list_events(
        &self,
        access_token: &str,
        calendar_id: &str,
        time_min: &str,
        time_max: &str,
        query: Option<&str>,
        limit: u32,
    ) -> Result<Vec<EventSummary>, ApiCallError> {
        let mut url = self
            .endpoint(&["calendars", calendar_id, "events"])
            .map_err(ApiCallError::Other)?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs
                .append_pair("singleEvents", "true")
                .append_pair("orderBy", "startTime")
                .append_pair("timeMin", time_min)
                .append_pair("timeMax", time_max)
                .append_pair("maxResults", &limit.to_string());
            if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
                pairs.append_pair("q", q.trim());
            }
        }
        let resp = self
            .http
            .get(url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| ApiCallError::Other("Could not reach Google Calendar API.".into()))?;
        #[derive(Deserialize)]
        struct EventsResp {
            #[serde(default)]
            items: Vec<GoogleEvent>,
        }
        let list: EventsResp = parse_json_response(resp).await?;
        Ok(list.items.into_iter().map(EventSummary::from).collect())
    }

    async fn freebusy(
        &self,
        access_token: &str,
        calendar_ids: &[String],
        time_min: &str,
        time_max: &str,
        timezone: &str,
    ) -> Result<FreeBusyOutput, ApiCallError> {
        let url = self.endpoint(&["freeBusy"]).map_err(ApiCallError::Other)?;
        let items: Vec<Value> = calendar_ids.iter().map(|id| json!({ "id": id })).collect();
        let body = json!({
            "timeMin": time_min,
            "timeMax": time_max,
            "timeZone": timezone,
            "items": items,
        });
        let resp = self
            .http
            .post(url)
            .bearer_auth(access_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&body)
                    .map_err(|_| ApiCallError::Other("Failed to encode freeBusy request.".into()))?,
            )
            .send()
            .await
            .map_err(|_| ApiCallError::Other("Could not reach Google Calendar API.".into()))?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawFreeBusy {
            #[serde(default)]
            time_min: Option<String>,
            #[serde(default)]
            time_max: Option<String>,
            #[serde(default)]
            calendars: BTreeMap<String, RawFreeBusyCalendar>,
        }
        #[derive(Deserialize)]
        struct RawFreeBusyCalendar {
            #[serde(default)]
            busy: Vec<BusySlot>,
            #[serde(default)]
            errors: Vec<Value>,
        }
        let raw: RawFreeBusy = parse_json_response(resp).await?;
        let calendars = raw
            .calendars
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    FreeBusyCalendar {
                        busy: v.busy,
                        errors: v.errors,
                    },
                )
            })
            .collect();
        Ok(FreeBusyOutput {
            time_min: raw.time_min.unwrap_or_else(|| time_min.to_owned()),
            time_max: raw.time_max.unwrap_or_else(|| time_max.to_owned()),
            calendars,
        })
    }

    async fn create_event(
        &self,
        access_token: &str,
        calendar_id: &str,
        payload: &Value,
    ) -> Result<EventSummary, ApiCallError> {
        let url = self
            .endpoint(&["calendars", calendar_id, "events"])
            .map_err(ApiCallError::Other)?;
        let resp = self
            .http
            .post(url)
            .bearer_auth(access_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(payload)
                    .map_err(|_| ApiCallError::Other("Failed to encode event payload.".into()))?,
            )
            .send()
            .await
            .map_err(|_| ApiCallError::Other("Could not reach Google Calendar API.".into()))?;
        let event: GoogleEvent = parse_json_response(resp).await?;
        Ok(EventSummary::from(event))
    }

    async fn update_event(
        &self,
        access_token: &str,
        calendar_id: &str,
        event_id: &str,
        payload: &Value,
    ) -> Result<EventSummary, ApiCallError> {
        let url = self
            .endpoint(&["calendars", calendar_id, "events", event_id])
            .map_err(ApiCallError::Other)?;
        let resp = self
            .http
            .patch(url)
            .bearer_auth(access_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(payload)
                    .map_err(|_| ApiCallError::Other("Failed to encode event patch.".into()))?,
            )
            .send()
            .await
            .map_err(|_| ApiCallError::Other("Could not reach Google Calendar API.".into()))?;
        let event: GoogleEvent = parse_json_response(resp).await?;
        Ok(EventSummary::from(event))
    }

    async fn delete_event(
        &self,
        access_token: &str,
        calendar_id: &str,
        event_id: &str,
    ) -> Result<(), ApiCallError> {
        let url = self
            .endpoint(&["calendars", calendar_id, "events", event_id])
            .map_err(ApiCallError::Other)?;
        let resp = self
            .http
            .delete(url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| ApiCallError::Other("Could not reach Google Calendar API.".into()))?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            return Err(ApiCallError::Unauthorized);
        }
        if status == StatusCode::NO_CONTENT || status.is_success() {
            return Ok(());
        }
        Err(ApiCallError::Other(format_google_http_error(resp).await))
    }
}

enum ApiCallError {
    Unauthorized,
    Other(String),
}

async fn parse_json_response<T: for<'de> Deserialize<'de>>(
    resp: reqwest::Response,
) -> Result<T, ApiCallError> {
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        return Err(ApiCallError::Unauthorized);
    }
    if !status.is_success() {
        return Err(ApiCallError::Other(format_google_http_error(resp).await));
    }
    let bytes = bounded_bytes(resp, MAX_API_RESPONSE_BYTES)
        .await
        .map_err(|_| ApiCallError::Other("Google Calendar returned an oversized response.".into()))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiCallError::Other("Google Calendar returned unreadable JSON.".into()))
}

async fn format_google_http_error(resp: reqwest::Response) -> String {
    let status = resp.status().as_u16();
    let detail = bounded_bytes(resp, 16_384)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(|s| s.chars().filter(|c| !c.is_control()).take(200).collect::<String>())
        });
    match detail {
        Some(msg) if !msg.is_empty() => format!("Google Calendar API error (HTTP {status}): {msg}"),
        _ => format!("Google Calendar API returned HTTP {status}."),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CalendarMetadata {
    id: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    time_zone: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CalendarSummary {
    pub id: String,
    pub summary: String,
    pub primary: bool,
    #[serde(rename = "timeZone")]
    pub time_zone: String,
    #[serde(rename = "accessRole")]
    pub access_role: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleEventTime {
    #[serde(default)]
    date_time: Option<String>,
    #[serde(default)]
    date: Option<String>,
}

impl GoogleEventTime {
    fn as_str_value(self) -> String {
        self.date_time.or(self.date).unwrap_or_default()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleAttendee {
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    response_status: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleOrganizer {
    #[serde(default)]
    email: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleEvent {
    #[serde(default)]
    id: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    start: Option<GoogleEventTime>,
    #[serde(default)]
    end: Option<GoogleEventTime>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    html_link: Option<String>,
    #[serde(default)]
    attendees: Vec<GoogleAttendee>,
    #[serde(default)]
    organizer: Option<GoogleOrganizer>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct EventAttendee {
    pub email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct EventSummary {
    pub id: String,
    pub summary: String,
    pub start: String,
    pub end: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(rename = "htmlLink", skip_serializing_if = "Option::is_none")]
    pub html_link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organizer: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<EventAttendee>,
}

impl From<GoogleEvent> for EventSummary {
    fn from(ev: GoogleEvent) -> Self {
        Self {
            id: ev.id,
            summary: ev.summary.unwrap_or_else(|| "(No title)".into()),
            start: ev.start.map(GoogleEventTime::as_str_value).unwrap_or_default(),
            end: ev.end.map(GoogleEventTime::as_str_value).unwrap_or_default(),
            description: ev.description.filter(|s| !s.is_empty()),
            location: ev.location.filter(|s| !s.is_empty()),
            status: ev.status,
            html_link: ev.html_link,
            organizer: ev.organizer.and_then(|o| o.email),
            attendees: ev
                .attendees
                .into_iter()
                .filter_map(|a| {
                    a.email.map(|email| EventAttendee {
                        email,
                        status: a.response_status,
                    })
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BusySlot {
    pub start: String,
    pub end: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FreeBusyCalendar {
    pub busy: Vec<BusySlot>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FreeBusyOutput {
    pub time_min: String,
    pub time_max: String,
    pub calendars: BTreeMap<String, FreeBusyCalendar>,
}

pub(crate) async fn test_account_connection(
    history: &History,
    vault: Option<&Vault>,
    api: &GcalApi,
    account_id: &str,
) -> Result<Value, ApiError> {
    let account = {
        let db = history.db()?;
        load_account_row(&db, account_id)?.ok_or(ApiError::NotFound)?
    };
    let outcome: Result<CalendarMetadata, String> = async {
        let vault = vault.ok_or_else(|| "SwarmHub Vault is not configured.".to_owned())?;
        let creds = load_client_credentials(history, Some(vault))
            .map_err(|_| "Could not load Google OAuth client credentials.".to_owned())?
            .ok_or_else(|| "Google OAuth client credentials are not configured.".to_owned())?;
        let token = api
            .access_token(history, vault, &creds, &account, true)
            .await?;
        let cal_id = if account.default_calendar_id.is_empty() {
            "primary"
        } else {
            &account.default_calendar_id
        };
        api.get_calendar_metadata(&token, cal_id)
            .await
            .map_err(|e| match e {
                ApiCallError::Unauthorized => {
                    "Google Calendar rejected the refreshed access token.".to_owned()
                }
                ApiCallError::Other(msg) => msg,
            })
    }
    .await;

    let ts = now();
    match outcome {
        Ok(meta) => {
            let db = history.db()?;
            let next_tz = meta
                .time_zone
                .as_deref()
                .filter(|tz| account.timezone == "UTC" && tz.parse::<chrono_tz::Tz>().is_ok())
                .unwrap_or(&account.timezone);
            db.execute(
                "UPDATE gcal_accounts SET last_sync_ms = ?2, last_error = NULL, timezone = ?3, updated_ms = ?2 WHERE id = ?1",
                params![account_id, ts, next_tz],
            )
            .map_err(StoreError::from)?;
            let row = load_account_row(&db, account_id)?.ok_or(ApiError::NotFound)?;
            let view = account_to_view(&db, row)?;
            Ok(json!({
                "ok": true,
                "calendar_id": meta.id,
                "summary": meta.summary,
                "timezone": meta.time_zone.unwrap_or_else(|| view.timezone.clone()),
                "account": view,
            }))
        }
        Err(err) => {
            let db = history.db()?;
            db.execute(
                "UPDATE gcal_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1",
                params![account_id, err, ts],
            )
            .map_err(StoreError::from)?;
            let row = load_account_row(&db, account_id)?.ok_or(ApiError::NotFound)?;
            let view = account_to_view(&db, row)?;
            Ok(json!({
                "ok": false,
                "error": err,
                "account": view,
            }))
        }
    }
}

// ---------------------------------------------------------------------------
// Bot-callable commands (MCP tools + CLI)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "cmd", rename_all = "snake_case")]
pub(crate) enum GcalCommand {
    Calendars {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    Events {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        calendar_id: Option<String>,
        time_min: String,
        time_max: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    FreeBusy {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default)]
        calendar_ids: Vec<String>,
        time_min: String,
        time_max: String,
    },
    CreateEvent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        calendar_id: Option<String>,
        summary: String,
        start: String,
        end: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
        #[serde(default)]
        attendees: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
    },
    UpdateEvent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        calendar_id: Option<String>,
        event_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attendees: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
    },
    DeleteEvent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        calendar_id: Option<String>,
        event_id: String,
    },
}

impl GcalCommand {
    pub(crate) fn is_write(&self) -> bool {
        matches!(
            self,
            Self::CreateEvent { .. } | Self::UpdateEvent { .. } | Self::DeleteEvent { .. }
        )
    }

    pub(crate) fn account_hint(&self) -> Option<&str> {
        match self {
            Self::Calendars { account }
            | Self::Events { account, .. }
            | Self::FreeBusy { account, .. }
            | Self::CreateEvent { account, .. }
            | Self::UpdateEvent { account, .. }
            | Self::DeleteEvent { account, .. } => account.as_deref(),
        }
    }

    pub(crate) fn parse_mcp(name: &str, args: &Value) -> Result<Self, String> {
        let obj = args
            .as_object()
            .ok_or_else(|| "Arguments must be a JSON object.".to_owned())?;
        let reject_unknown = |allowed: &[&str]| -> Result<(), String> {
            for key in obj.keys() {
                if !allowed.contains(&key.as_str()) {
                    return Err(format!("Unknown argument `{key}` for `{name}`."));
                }
            }
            Ok(())
        };
        let req_str = |key: &str| -> Result<String, String> {
            obj.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("Missing required string argument `{key}`."))
        };
        let opt_str = |key: &str| -> Result<Option<String>, String> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
                }
                Some(_) => Err(format!("Argument `{key}` must be a string.")),
            }
        };
        let opt_str_list = |key: &str| -> Result<Option<Vec<String>>, String> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Array(items)) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let s = item
                            .as_str()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .ok_or_else(|| {
                                format!("Every element of `{key}` must be a non-empty string.")
                            })?;
                        out.push(s.to_owned());
                    }
                    Ok(Some(out))
                }
                Some(_) => Err(format!("Argument `{key}` must be an array of strings.")),
            }
        };

        match name {
            "gcal_calendars" => {
                reject_unknown(&["account"])?;
                Ok(Self::Calendars {
                    account: opt_str("account")?,
                })
            }
            "gcal_events" => {
                reject_unknown(&["account", "calendar_id", "time_min", "time_max", "query", "limit"])?;
                let limit = match obj.get("limit") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        let n = v
                            .as_u64()
                            .filter(|n| (1..=u64::from(MAX_EVENT_LIMIT)).contains(n))
                            .ok_or_else(|| {
                                format!("Argument `limit` must be an integer from 1 to {MAX_EVENT_LIMIT}.")
                            })?;
                        Some(n as u32)
                    }
                };
                Ok(Self::Events {
                    account: opt_str("account")?,
                    calendar_id: opt_str("calendar_id")?,
                    time_min: req_str("time_min")?,
                    time_max: req_str("time_max")?,
                    query: opt_str("query")?,
                    limit,
                })
            }
            "gcal_freebusy" => {
                reject_unknown(&["account", "calendar_ids", "time_min", "time_max"])?;
                Ok(Self::FreeBusy {
                    account: opt_str("account")?,
                    calendar_ids: opt_str_list("calendar_ids")?.unwrap_or_default(),
                    time_min: req_str("time_min")?,
                    time_max: req_str("time_max")?,
                })
            }
            "gcal_create_event" => {
                reject_unknown(&[
                    "account",
                    "calendar_id",
                    "summary",
                    "start",
                    "end",
                    "description",
                    "location",
                    "attendees",
                    "timezone",
                ])?;
                Ok(Self::CreateEvent {
                    account: opt_str("account")?,
                    calendar_id: opt_str("calendar_id")?,
                    summary: req_str("summary")?,
                    start: req_str("start")?,
                    end: req_str("end")?,
                    description: opt_str("description")?,
                    location: opt_str("location")?,
                    attendees: opt_str_list("attendees")?.unwrap_or_default(),
                    timezone: opt_str("timezone")?,
                })
            }
            "gcal_update_event" => {
                reject_unknown(&[
                    "account",
                    "calendar_id",
                    "event_id",
                    "summary",
                    "start",
                    "end",
                    "description",
                    "location",
                    "attendees",
                    "timezone",
                ])?;
                Ok(Self::UpdateEvent {
                    account: opt_str("account")?,
                    calendar_id: opt_str("calendar_id")?,
                    event_id: req_str("event_id")?,
                    summary: opt_str("summary")?,
                    start: opt_str("start")?,
                    end: opt_str("end")?,
                    description: opt_str("description")?,
                    location: opt_str("location")?,
                    attendees: opt_str_list("attendees")?,
                    timezone: opt_str("timezone")?,
                })
            }
            "gcal_delete_event" => {
                reject_unknown(&["account", "calendar_id", "event_id"])?;
                Ok(Self::DeleteEvent {
                    account: opt_str("account")?,
                    calendar_id: opt_str("calendar_id")?,
                    event_id: req_str("event_id")?,
                })
            }
            other => Err(format!("Unknown Google Calendar tool `{other}`.")),
        }
    }
}

pub(crate) fn mcp_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "gcal_calendars",
            "description": "List accessible Google Calendars (id, summary, primary, timeZone, accessRole) for a granted account.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional account ID, email, or label when multiple Google Calendar accounts are granted." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gcal_events",
            "description": "List or search Google Calendar events in an RFC3339 time window (singleEvents=true, limit <= 50).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional account ID, email, or label." },
                    "calendar_id": { "type": "string", "description": "Calendar ID (defaults to the account's default calendar)." },
                    "time_min": { "type": "string", "description": "Start of time window in RFC3339 format (e.g. 2026-05-01T00:00:00Z)." },
                    "time_max": { "type": "string", "description": "End of time window in RFC3339 format (e.g. 2026-05-08T00:00:00Z)." },
                    "query": { "type": "string", "description": "Optional free-text search query." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum events to return (default 25, max 50)." }
                },
                "required": ["time_min", "time_max"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gcal_freebusy",
            "description": "Query busy time intervals across one or more Google Calendars in an RFC3339 time window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional account ID, email, or label." },
                    "calendar_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Calendar IDs to query (defaults to the account's default calendar)."
                    },
                    "time_min": { "type": "string", "description": "Window start in RFC3339 format." },
                    "time_max": { "type": "string", "description": "Window end in RFC3339 format." }
                },
                "required": ["time_min", "time_max"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gcal_create_event",
            "description": "Create a Google Calendar event (requires read_write bot grant and write-enabled account).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional account ID, email, or label." },
                    "calendar_id": { "type": "string", "description": "Calendar ID (defaults to the account's default calendar)." },
                    "summary": { "type": "string", "description": "Event title." },
                    "start": { "type": "string", "description": "Start time in RFC3339 format or YYYY-MM-DD for all-day events." },
                    "end": { "type": "string", "description": "End time in RFC3339 format or YYYY-MM-DD for all-day events." },
                    "description": { "type": "string", "description": "Optional event description." },
                    "location": { "type": "string", "description": "Optional event location." },
                    "attendees": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of attendee email addresses."
                    },
                    "timezone": { "type": "string", "description": "Optional IANA timezone (e.g. Europe/Warsaw)." }
                },
                "required": ["summary", "start", "end"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gcal_update_event",
            "description": "Patch fields on an existing Google Calendar event (requires read_write bot grant and write-enabled account).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional account ID, email, or label." },
                    "calendar_id": { "type": "string", "description": "Calendar ID (defaults to the account's default calendar)." },
                    "event_id": { "type": "string", "description": "Google Calendar event ID to update." },
                    "summary": { "type": "string", "description": "New event title." },
                    "start": { "type": "string", "description": "New start time (RFC3339 or YYYY-MM-DD)." },
                    "end": { "type": "string", "description": "New end time (RFC3339 or YYYY-MM-DD)." },
                    "description": { "type": "string", "description": "New event description." },
                    "location": { "type": "string", "description": "New event location." },
                    "attendees": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Replacement list of attendee email addresses."
                    },
                    "timezone": { "type": "string", "description": "Optional IANA timezone." }
                },
                "required": ["event_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gcal_delete_event",
            "description": "Delete a Google Calendar event by event_id (requires read_write bot grant and write-enabled account).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional account ID, email, or label." },
                    "calendar_id": { "type": "string", "description": "Calendar ID (defaults to the account's default calendar)." },
                    "event_id": { "type": "string", "description": "Google Calendar event ID to delete." }
                },
                "required": ["event_id"],
                "additionalProperties": false
            }
        }),
    ]
}

fn bot_grant_for_account(
    db: &Connection,
    account_id: &str,
    bot_name: &str,
) -> Result<String, StoreError> {
    Ok(db
        .query_row(
            "SELECT access FROM gcal_bot_grants WHERE account_id = ?1 AND bot_name = ?2 COLLATE NOCASE",
            params![account_id, bot_name],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_else(|| ACCESS_NONE.to_owned()))
}

fn resolve_authorized_account(
    db: &Connection,
    bot_name: &str,
    account_hint: Option<&str>,
    needs_write: bool,
) -> Result<AccountRow, String> {
    let mut stmt = db
        .prepare(
            "SELECT id, email, label, scopes, default_calendar_id, timezone, enabled, vault_token_key, last_sync_ms, last_error, created_ms, updated_ms
             FROM gcal_accounts ORDER BY created_ms ASC, email COLLATE NOCASE ASC",
        )
        .map_err(|_| "Could not query Google Calendar accounts.".to_owned())?;
    let accounts = stmt
        .query_map([], row_to_account)
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|_| "Could not read Google Calendar accounts.".to_owned())?;

    if let Some(hint) = account_hint.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(acc) = accounts.into_iter().find(|a| {
            a.id == hint
                || a.email.eq_ignore_ascii_case(hint)
                || (!a.label.is_empty() && a.label.eq_ignore_ascii_case(hint))
        }) else {
            return Err(format!("No Google Calendar account matches `{hint}`."));
        };
        check_account_access(db, &acc, bot_name, needs_write)?;
        return Ok(acc);
    }

    let mut permitted = Vec::new();
    let mut read_only_match = false;
    let mut scope_readonly_match = false;
    let mut disabled_match = false;
    for acc in accounts {
        let grant = bot_grant_for_account(db, &acc.id, bot_name)
            .map_err(|_| "Could not read Google Calendar grants.".to_owned())?;
        if grant == ACCESS_NONE {
            continue;
        }
        if !acc.enabled {
            disabled_match = true;
            continue;
        }
        if needs_write {
            if grant != ACCESS_READ_WRITE {
                read_only_match = true;
                continue;
            }
            if acc.scopes != SCOPE_READ_WRITE {
                scope_readonly_match = true;
                continue;
            }
        }
        permitted.push(acc);
    }

    match permitted.len() {
        1 => Ok(permitted.remove(0)),
        0 => {
            if needs_write && scope_readonly_match {
                Err("Your granted Google Calendar account is connected as read-only. Reconnect it with Read & Write access in Settings -> Integrations.".into())
            } else if needs_write && read_only_match {
                Err(format!(
                    "Bot `{bot_name}` only has read access to Google Calendar; write operations require a `read_write` grant."
                ))
            } else if disabled_match {
                Err("Google Calendar account is currently disabled in Settings.".into())
            } else {
                Err(format!(
                    "Bot `{bot_name}` does not have Google Calendar access. Ask the person to grant access in Settings -> Integrations."
                ))
            }
        }
        _ => {
            let names: Vec<String> = permitted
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
                "Multiple Google Calendar accounts are granted ({}). Specify `account`.",
                names.join(", ")
            ))
        }
    }
}

fn check_account_access(
    db: &Connection,
    account: &AccountRow,
    bot_name: &str,
    needs_write: bool,
) -> Result<(), String> {
    if !account.enabled {
        return Err(format!(
            "Google Calendar account `{}` is disabled.",
            account.email
        ));
    }
    let grant = bot_grant_for_account(db, &account.id, bot_name)
        .map_err(|_| "Could not check Google Calendar bot grants.".to_owned())?;
    if grant == ACCESS_NONE {
        return Err(format!(
            "Bot `{bot_name}` is not granted access to Google Calendar account `{}`.",
            account.email
        ));
    }
    if needs_write {
        if grant != ACCESS_READ_WRITE {
            return Err(format!(
                "Bot `{bot_name}` has `{grant}` access to `{}`; `read_write` is required for calendar writes.",
                account.email
            ));
        }
        if account.scopes != SCOPE_READ_WRITE {
            return Err(format!(
                "Google Calendar account `{}` is connected with read-only OAuth scope. Reconnect it with Read & Write access.",
                account.email
            ));
        }
    }
    Ok(())
}

/// Async entry point called from `bots::desk::answer` (outside SQLite locks).
pub(crate) async fn bot_command_async(
    w: &Workspace,
    launch_key: &str,
    command: GcalCommand,
) -> Result<String, String> {
    let bot_name = {
        let db = w
            .history
            .db()
            .map_err(|_| "The workspace could not use its saved history.".to_owned())?;
        match crate::bots::of_launch(&db, launch_key)
            .map_err(|_| "The workspace could not identify this bot.".to_owned())?
        {
            crate::bots::Who::Bot(bot) => bot.name,
            crate::bots::Who::Helper => {
                return Err(
                    "Helpers cannot access Google Calendar directly. Return what you need in your final answer."
                        .to_owned(),
                );
            }
            crate::bots::Who::Nobody => {
                return Err(
                    "This terminal does not belong to a registered bot on this server.".to_owned(),
                );
            }
        }
    };
    let api = GcalApi::production();
    execute_bot_command(&w.history, w.vault.as_ref(), &api, &bot_name, command).await
}

pub(crate) async fn execute_bot_command(
    history: &History,
    vault: Option<&Vault>,
    api: &GcalApi,
    bot_name: &str,
    command: GcalCommand,
) -> Result<String, String> {
    let account = {
        let db = history
            .db()
            .map_err(|_| "The workspace could not open its database.".to_owned())?;
        resolve_authorized_account(&db, bot_name, command.account_hint(), command.is_write())?
    };

    let vault = vault.ok_or_else(|| "SwarmHub Vault is not configured on this server.".to_owned())?;
    let creds = load_client_credentials(history, Some(vault))
        .map_err(|_| "Could not load Google OAuth client credentials.".to_owned())?
        .ok_or_else(|| "Google OAuth client credentials are not configured.".to_owned())?;

    let default_cal = if account.default_calendar_id.is_empty() {
        "primary".to_owned()
    } else {
        account.default_calendar_id.clone()
    };

    // Validate all command inputs BEFORE making any outbound HTTP call.
    let prepared = prepare_command(&command, &default_cal, &account.timezone)?;

    let mut token = api
        .access_token(history, vault, &creds, &account, false)
        .await?;
    let result = match run_prepared(api, &token, &prepared).await {
        Err(ApiCallError::Unauthorized) => {
            evict_cached_token(&account.id);
            token = api
                .access_token(history, vault, &creds, &account, true)
                .await?;
            run_prepared(api, &token, &prepared)
                .await
                .map_err(|e| match e {
                    ApiCallError::Unauthorized => {
                        "Google Calendar rejected the refreshed token. Reconnect the account."
                            .to_owned()
                    }
                    ApiCallError::Other(msg) => msg,
                })
        }
        Err(ApiCallError::Other(msg)) => Err(msg),
        Ok(value) => Ok(value),
    };

    // Update health timestamps in DB.
    if let Ok(db) = history.db() {
        let ts = now();
        match &result {
            Ok(_) => {
                let _ = db.execute(
                    "UPDATE gcal_accounts SET last_sync_ms = ?2, last_error = NULL, updated_ms = ?2 WHERE id = ?1",
                    params![account.id, ts],
                );
            }
            Err(err) => {
                let _ = db.execute(
                    "UPDATE gcal_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![account.id, err, ts],
                );
            }
        }
    }

    let output = result?;
    serde_json::to_string_pretty(&output)
        .map_err(|_| "Could not format Google Calendar response.".to_owned())
}

enum PreparedCommand {
    Calendars,
    Events {
        calendar_id: String,
        time_min: String,
        time_max: String,
        query: Option<String>,
        limit: u32,
    },
    FreeBusy {
        calendar_ids: Vec<String>,
        time_min: String,
        time_max: String,
        timezone: String,
    },
    CreateEvent {
        calendar_id: String,
        payload: Value,
    },
    UpdateEvent {
        calendar_id: String,
        event_id: String,
        payload: Value,
    },
    DeleteEvent {
        calendar_id: String,
        event_id: String,
    },
}

fn prepare_command(
    command: &GcalCommand,
    default_cal: &str,
    account_tz: &str,
) -> Result<PreparedCommand, String> {
    match command {
        GcalCommand::Calendars { .. } => Ok(PreparedCommand::Calendars),
        GcalCommand::Events {
            calendar_id,
            time_min,
            time_max,
            query,
            limit,
            ..
        } => {
            let cal = valid_calendar_id(calendar_id.as_deref().unwrap_or(default_cal))?.to_owned();
            let min_dt = parse_rfc3339(time_min, "time_min")?;
            let max_dt = parse_rfc3339(time_max, "time_max")?;
            if max_dt < min_dt {
                return Err("`time_max` must be on or after `time_min`.".into());
            }
            let capped = limit.unwrap_or(DEFAULT_EVENT_LIMIT).clamp(1, MAX_EVENT_LIMIT);
            if let Some(q) = query.as_deref()
                && (q.len() > 256 || q.chars().any(char::is_control))
            {
                return Err("Argument `query` must be at most 256 printable characters.".into());
            }
            Ok(PreparedCommand::Events {
                calendar_id: cal,
                time_min: time_min.trim().to_owned(),
                time_max: time_max.trim().to_owned(),
                query: query.clone(),
                limit: capped,
            })
        }
        GcalCommand::FreeBusy {
            calendar_ids,
            time_min,
            time_max,
            ..
        } => {
            let min_dt = parse_rfc3339(time_min, "time_min")?;
            let max_dt = parse_rfc3339(time_max, "time_max")?;
            if max_dt <= min_dt {
                return Err("`time_max` must be strictly after `time_min`.".into());
            }
            let ids = if calendar_ids.is_empty() {
                vec![valid_calendar_id(default_cal)?.to_owned()]
            } else {
                if calendar_ids.len() > MAX_FREEBUSY_CALENDARS {
                    return Err(format!(
                        "At most {MAX_FREEBUSY_CALENDARS} calendar IDs may be queried at once."
                    ));
                }
                calendar_ids
                    .iter()
                    .map(|id| valid_calendar_id(id).map(str::to_owned))
                    .collect::<Result<Vec<_>, _>>()?
            };
            Ok(PreparedCommand::FreeBusy {
                calendar_ids: ids,
                time_min: time_min.trim().to_owned(),
                time_max: time_max.trim().to_owned(),
                timezone: account_tz.to_owned(),
            })
        }
        GcalCommand::CreateEvent {
            calendar_id,
            summary,
            start,
            end,
            description,
            location,
            attendees,
            timezone,
            ..
        } => {
            let cal = valid_calendar_id(calendar_id.as_deref().unwrap_or(default_cal))?.to_owned();
            let title = summary.trim();
            if title.is_empty() || title.len() > 500 || title.chars().any(char::is_control) {
                return Err("Argument `summary` must be 1 to 500 printable characters.".into());
            }
            let start_t = parse_event_time(start, "start")?;
            let end_t = parse_event_time(end, "end")?;
            validate_event_range(&start_t, &end_t)?;
            let tz = match timezone.as_deref() {
                Some(raw) => Some(valid_timezone(raw)?),
                None => Some(account_tz),
            };
            let mut payload = json!({
                "summary": title,
                "start": event_time_json(&start_t, tz),
                "end": event_time_json(&end_t, tz),
            });
            if let Some(desc) = description.as_deref() {
                if desc.len() > 8_192 {
                    return Err("Argument `description` is limited to 8192 characters.".into());
                }
                payload["description"] = json!(desc);
            }
            if let Some(loc) = location.as_deref() {
                if loc.len() > 500 || loc.chars().any(char::is_control) {
                    return Err("Argument `location` must be at most 500 printable characters.".into());
                }
                payload["location"] = json!(loc);
            }
            if !attendees.is_empty() {
                if attendees.len() > MAX_ATTENDEES {
                    return Err(format!("At most {MAX_ATTENDEES} attendees are allowed."));
                }
                let list: Vec<Value> = attendees
                    .iter()
                    .map(|a| valid_attendee_email(a).map(|email| json!({ "email": email })))
                    .collect::<Result<Vec<_>, _>>()?;
                payload["attendees"] = json!(list);
            }
            Ok(PreparedCommand::CreateEvent {
                calendar_id: cal,
                payload,
            })
        }
        GcalCommand::UpdateEvent {
            calendar_id,
            event_id,
            summary,
            start,
            end,
            description,
            location,
            attendees,
            timezone,
            ..
        } => {
            let cal = valid_calendar_id(calendar_id.as_deref().unwrap_or(default_cal))?.to_owned();
            let ev_id = valid_event_id(event_id)?.to_owned();
            let tz = match timezone.as_deref() {
                Some(raw) => Some(valid_timezone(raw)?),
                None => None,
            };
            let mut map = serde_json::Map::new();
            if let Some(s) = summary.as_deref() {
                let title = s.trim();
                if title.is_empty() || title.len() > 500 || title.chars().any(char::is_control) {
                    return Err("Argument `summary` must be 1 to 500 printable characters.".into());
                }
                map.insert("summary".into(), json!(title));
            }
            let parsed_start = start
                .as_deref()
                .map(|s| parse_event_time(s, "start"))
                .transpose()?;
            let parsed_end = end
                .as_deref()
                .map(|e| parse_event_time(e, "end"))
                .transpose()?;
            if let (Some(s), Some(e)) = (&parsed_start, &parsed_end) {
                validate_event_range(s, e)?;
            }
            if let Some(s) = &parsed_start {
                map.insert("start".into(), event_time_json(s, tz));
            }
            if let Some(e) = &parsed_end {
                map.insert("end".into(), event_time_json(e, tz));
            }
            if let Some(desc) = description.as_deref() {
                if desc.len() > 8_192 {
                    return Err("Argument `description` is limited to 8192 characters.".into());
                }
                map.insert("description".into(), json!(desc));
            }
            if let Some(loc) = location.as_deref() {
                if loc.len() > 500 || loc.chars().any(char::is_control) {
                    return Err("Argument `location` must be at most 500 printable characters.".into());
                }
                map.insert("location".into(), json!(loc));
            }
            if let Some(att) = attendees {
                if att.len() > MAX_ATTENDEES {
                    return Err(format!("At most {MAX_ATTENDEES} attendees are allowed."));
                }
                let list: Vec<Value> = att
                    .iter()
                    .map(|a| valid_attendee_email(a).map(|email| json!({ "email": email })))
                    .collect::<Result<Vec<_>, _>>()?;
                map.insert("attendees".into(), json!(list));
            }
            if map.is_empty() {
                return Err(
                    "Specify at least one field to update (summary, start, end, description, location, or attendees)."
                        .into(),
                );
            }
            Ok(PreparedCommand::UpdateEvent {
                calendar_id: cal,
                event_id: ev_id,
                payload: Value::Object(map),
            })
        }
        GcalCommand::DeleteEvent {
            calendar_id,
            event_id,
            ..
        } => {
            let cal = valid_calendar_id(calendar_id.as_deref().unwrap_or(default_cal))?.to_owned();
            let ev_id = valid_event_id(event_id)?.to_owned();
            Ok(PreparedCommand::DeleteEvent {
                calendar_id: cal,
                event_id: ev_id,
            })
        }
    }
}

async fn run_prepared(
    api: &GcalApi,
    access_token: &str,
    prepared: &PreparedCommand,
) -> Result<Value, ApiCallError> {
    match prepared {
        PreparedCommand::Calendars => {
            let calendars = api.list_calendars(access_token).await?;
            Ok(json!({ "calendars": calendars }))
        }
        PreparedCommand::Events {
            calendar_id,
            time_min,
            time_max,
            query,
            limit,
        } => {
            let events = api
                .list_events(
                    access_token,
                    calendar_id,
                    time_min,
                    time_max,
                    query.as_deref(),
                    *limit,
                )
                .await?;
            Ok(json!({
                "calendar_id": calendar_id,
                "count": events.len(),
                "events": events,
            }))
        }
        PreparedCommand::FreeBusy {
            calendar_ids,
            time_min,
            time_max,
            timezone,
        } => {
            let fb = api
                .freebusy(access_token, calendar_ids, time_min, time_max, timezone)
                .await?;
            Ok(serde_json::to_value(fb).expect("FreeBusyOutput serializes"))
        }
        PreparedCommand::CreateEvent {
            calendar_id,
            payload,
        } => {
            let created = api.create_event(access_token, calendar_id, payload).await?;
            Ok(json!({
                "calendar_id": calendar_id,
                "event": created,
            }))
        }
        PreparedCommand::UpdateEvent {
            calendar_id,
            event_id,
            payload,
        } => {
            let updated = api
                .update_event(access_token, calendar_id, event_id, payload)
                .await?;
            Ok(json!({
                "calendar_id": calendar_id,
                "event": updated,
            }))
        }
        PreparedCommand::DeleteEvent {
            calendar_id,
            event_id,
        } => {
            api.delete_event(access_token, calendar_id, event_id).await?;
            Ok(json!({
                "deleted": true,
                "calendar_id": calendar_id,
                "event_id": event_id,
            }))
        }
    }
}

// ---------------------------------------------------------------------------
// CLI: `swarmhub-herdr gcal calendars|events|freebusy|create|update|delete`
// ---------------------------------------------------------------------------

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let raw: Vec<String> = std::env::args().skip(2).collect();
    if raw.is_empty() || matches!(raw[0].as_str(), "--help" | "-h" | "help") {
        println!("{CLI_USAGE}");
        return Ok(());
    }
    let command = parse_cli_args(&raw)?;
    let said = crate::helpers::cli::ask(
        crate::helpers::Action::Bot(crate::bots::Ask::Gcal {
            command: Box::new(command),
        }),
        Duration::from_secs(60),
    )
    .map_err(|err| err)?;
    println!("{}", said.text);
    Ok(())
}

pub(crate) fn parse_cli_args(args: &[String]) -> Result<GcalCommand, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(format!("Missing subcommand.\n{CLI_USAGE}"));
    };
    let next_val = |i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        rest.get(*i)
            .cloned()
            .ok_or_else(|| format!("Provide a value after `{flag}`."))
    };
    let split_csv = |raw: &str| -> Vec<String> {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };

    match sub.as_str() {
        "calendars" => {
            let mut account = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => account = Some(next_val(&mut i, "--account")?),
                    other => return Err(format!("Unknown flag `{other}` for `gcal calendars`.")),
                }
                i += 1;
            }
            Ok(GcalCommand::Calendars { account })
        }
        "events" => {
            let mut account = None;
            let mut calendar_id = None;
            let mut time_min = None;
            let mut time_max = None;
            let mut query = None;
            let mut limit = None;
            let mut i = 0;
            while i < rest.len() {
                let flag = rest[i].as_str();
                match flag {
                    "--account" => account = Some(next_val(&mut i, flag)?),
                    "--calendar" | "--calendar-id" => calendar_id = Some(next_val(&mut i, flag)?),
                    "--from" | "--time-min" => time_min = Some(next_val(&mut i, flag)?),
                    "--to" | "--time-max" => time_max = Some(next_val(&mut i, flag)?),
                    "--query" | "-q" => query = Some(next_val(&mut i, flag)?),
                    "--limit" => {
                        let raw = next_val(&mut i, flag)?;
                        let parsed = raw
                            .parse::<u32>()
                            .ok()
                            .filter(|n| (1..=MAX_EVENT_LIMIT).contains(n))
                            .ok_or_else(|| {
                                format!("`--limit` must be an integer from 1 to {MAX_EVENT_LIMIT}.")
                            })?;
                        limit = Some(parsed);
                    }
                    other => return Err(format!("Unknown flag `{other}` for `gcal events`.")),
                }
                i += 1;
            }
            Ok(GcalCommand::Events {
                account,
                calendar_id,
                time_min: time_min.ok_or("Missing required `--from` (RFC3339) argument.")?,
                time_max: time_max.ok_or("Missing required `--to` (RFC3339) argument.")?,
                query,
                limit,
            })
        }
        "freebusy" => {
            let mut account = None;
            let mut calendar_ids = Vec::new();
            let mut time_min = None;
            let mut time_max = None;
            let mut i = 0;
            while i < rest.len() {
                let flag = rest[i].as_str();
                match flag {
                    "--account" => account = Some(next_val(&mut i, flag)?),
                    "--calendars" | "--calendar" => {
                        let raw = next_val(&mut i, flag)?;
                        calendar_ids.extend(split_csv(&raw));
                    }
                    "--from" | "--time-min" => time_min = Some(next_val(&mut i, flag)?),
                    "--to" | "--time-max" => time_max = Some(next_val(&mut i, flag)?),
                    other => return Err(format!("Unknown flag `{other}` for `gcal freebusy`.")),
                }
                i += 1;
            }
            Ok(GcalCommand::FreeBusy {
                account,
                calendar_ids,
                time_min: time_min.ok_or("Missing required `--from` (RFC3339) argument.")?,
                time_max: time_max.ok_or("Missing required `--to` (RFC3339) argument.")?,
            })
        }
        "create" => {
            let mut account = None;
            let mut calendar_id = None;
            let mut summary = None;
            let mut start = None;
            let mut end = None;
            let mut description = None;
            let mut location = None;
            let mut attendees = Vec::new();
            let mut timezone = None;
            let mut i = 0;
            while i < rest.len() {
                let flag = rest[i].as_str();
                match flag {
                    "--account" => account = Some(next_val(&mut i, flag)?),
                    "--calendar" | "--calendar-id" => calendar_id = Some(next_val(&mut i, flag)?),
                    "--summary" | "--title" => summary = Some(next_val(&mut i, flag)?),
                    "--start" => start = Some(next_val(&mut i, flag)?),
                    "--end" => end = Some(next_val(&mut i, flag)?),
                    "--description" => description = Some(next_val(&mut i, flag)?),
                    "--location" => location = Some(next_val(&mut i, flag)?),
                    "--attendees" => {
                        let raw = next_val(&mut i, flag)?;
                        attendees.extend(split_csv(&raw));
                    }
                    "--timezone" => timezone = Some(next_val(&mut i, flag)?),
                    other => return Err(format!("Unknown flag `{other}` for `gcal create`.")),
                }
                i += 1;
            }
            Ok(GcalCommand::CreateEvent {
                account,
                calendar_id,
                summary: summary.ok_or("Missing required `--summary` argument.")?,
                start: start.ok_or("Missing required `--start` argument.")?,
                end: end.ok_or("Missing required `--end` argument.")?,
                description,
                location,
                attendees,
                timezone,
            })
        }
        "update" => {
            let mut account = None;
            let mut calendar_id = None;
            let mut event_id = None;
            let mut summary = None;
            let mut start = None;
            let mut end = None;
            let mut description = None;
            let mut location = None;
            let mut attendees = None;
            let mut timezone = None;
            let mut i = 0;
            while i < rest.len() {
                let flag = rest[i].as_str();
                match flag {
                    "--account" => account = Some(next_val(&mut i, flag)?),
                    "--calendar" | "--calendar-id" => calendar_id = Some(next_val(&mut i, flag)?),
                    "--event-id" | "--id" => event_id = Some(next_val(&mut i, flag)?),
                    "--summary" | "--title" => summary = Some(next_val(&mut i, flag)?),
                    "--start" => start = Some(next_val(&mut i, flag)?),
                    "--end" => end = Some(next_val(&mut i, flag)?),
                    "--description" => description = Some(next_val(&mut i, flag)?),
                    "--location" => location = Some(next_val(&mut i, flag)?),
                    "--attendees" => {
                        let raw = next_val(&mut i, flag)?;
                        attendees = Some(split_csv(&raw));
                    }
                    "--timezone" => timezone = Some(next_val(&mut i, flag)?),
                    other => return Err(format!("Unknown flag `{other}` for `gcal update`.")),
                }
                i += 1;
            }
            Ok(GcalCommand::UpdateEvent {
                account,
                calendar_id,
                event_id: event_id.ok_or("Missing required `--event-id` argument.")?,
                summary,
                start,
                end,
                description,
                location,
                attendees,
                timezone,
            })
        }
        "delete" => {
            let mut account = None;
            let mut calendar_id = None;
            let mut event_id = None;
            let mut i = 0;
            while i < rest.len() {
                let flag = rest[i].as_str();
                match flag {
                    "--account" => account = Some(next_val(&mut i, flag)?),
                    "--calendar" | "--calendar-id" => calendar_id = Some(next_val(&mut i, flag)?),
                    "--event-id" | "--id" => event_id = Some(next_val(&mut i, flag)?),
                    other => return Err(format!("Unknown flag `{other}` for `gcal delete`.")),
                }
                i += 1;
            }
            Ok(GcalCommand::DeleteEvent {
                account,
                calendar_id,
                event_id: event_id.ok_or("Missing required `--event-id` argument.")?,
            })
        }
        other => Err(format!("Unknown `gcal` subcommand `{other}`.\n{CLI_USAGE}")),
    }
}

/// Lists all connected Google Calendar accounts and their per-bot grants (optionally filtered to one bot name).
pub(crate) fn list_rights(
    db: &Connection,
    bot_filter: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id, email, label, scopes, default_calendar_id, timezone, enabled
         FROM gcal_accounts
         ORDER BY created_ms ASC, email COLLATE NOCASE",
    )?;
    let accounts: Vec<(String, String, String, String, String, String, bool)> = stmt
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
    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access FROM gcal_bot_grants
         WHERE account_id = ?1
         ORDER BY bot_name COLLATE NOCASE",
    )?;
    let mut out = Vec::with_capacity(accounts.len());
    for (id, email, label, scopes, default_calendar_id, timezone, enabled) in accounts {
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
            "default_calendar_id": default_calendar_id,
            "timezone": timezone,
            "enabled": enabled,
            "grants": grants,
        }));
    }
    Ok(out)
}

/// Sets or revokes (`"none"`) a bot's Google Calendar grant on the target account(s) inside an open transaction.
pub(crate) fn set_bot_grant(
    db: &Connection,
    bot_name: &str,
    access: &str,
    account: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<Result<Vec<Value>, String>> {
    let canonical_bot = match valid_bot_name(bot_name) {
        Ok(name) => name,
        Err(Failure::Input(msg)) => return Ok(Err(msg.to_owned())),
        Err(_) => return Ok(Err("Bot name is invalid.".into())),
    };
    let normalized = access.trim().to_ascii_lowercase();
    let level = match valid_access(&normalized) {
        Ok(level) => level,
        Err(Failure::Input(msg)) => return Ok(Err(msg.to_owned())),
        Err(_) => return Ok(Err("Invalid Google Calendar grant access tier.".into())),
    };
    let mut stmt = db.prepare(
        "SELECT id, email, label FROM gcal_accounts ORDER BY created_ms ASC, email COLLATE NOCASE",
    )?;
    let accounts: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if accounts.is_empty() {
        return Ok(Err("No Google Calendar accounts are connected.".into()));
    }
    let targets: Vec<(String, String, String)> = match account.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if accounts.len() == 1 {
                accounts
            } else {
                let emails: Vec<&str> = accounts.iter().map(|(_, email, _)| email.as_str()).collect();
                return Ok(Err(format!(
                    "Multiple Google Calendar accounts are connected ({}). Specify --account EMAIL_OR_ID or --account all.",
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
                return Ok(Err(format!("No Google Calendar account matches \"{req}\".")));
            }
            if matched.len() > 1 {
                return Ok(Err(format!(
                    "Multiple Google Calendar accounts match \"{req}\". Use an exact account id."
                )));
            }
            matched
        }
    };
    let mut updated = Vec::with_capacity(targets.len());
    for (account_id, email, label) in targets {
        let previous: String = db
            .query_row(
                "SELECT access FROM gcal_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)
                 ORDER BY updated_ms DESC LIMIT 1",
                params![account_id, canonical_bot],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_else(|| ACCESS_NONE.into());
        if level == ACCESS_NONE {
            db.execute(
                "DELETE FROM gcal_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![account_id, canonical_bot],
            )?;
        } else {
            db.execute(
                "INSERT INTO gcal_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                    bot_name = excluded.bot_name,
                    access = excluded.access,
                    updated_ms = excluded.updated_ms",
                params![account_id, canonical_bot, level, now_ms],
            )?;
        }
        db.execute(
            "UPDATE gcal_accounts SET updated_ms = ?2 WHERE id = ?1",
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
    use crate::gcal_oauth::{SCOPE_READONLY, vault_token_key};
    use axum::{
        Json as AxumJson, Router as AxumRouter,
        extract::Query as AxumQuery,
        http::StatusCode as AxumStatus,
        routing::{get as axum_get, patch as axum_patch, post as axum_post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn seed_account(
        history: &History,
        vault: &Vault,
        id: &str,
        email: &str,
        scopes: &str,
        enabled: bool,
    ) {
        let key = vault_token_key(id);
        let bundle = TokenBundle {
            issuer: Default::default(),
            refresh_token: "1//test-refresh".into(),
            access_token: Some("ya29.valid-access".into()),
            expires_at_ms: Some(now() + 3_600_000),
            scopes: scopes.into(),
        };
        write_token_bundle(vault, history, &key, &bundle).unwrap();
        let ts = now();
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO gcal_accounts
                    (id, email, label, scopes, default_calendar_id, timezone, enabled, vault_token_key, last_sync_ms, last_error, created_ms, updated_ms)
                 VALUES (?1, ?2, 'Work', ?3, 'primary', 'UTC', ?4, ?5, ?6, NULL, ?6, ?6)",
                params![id, email, scopes, i64::from(enabled), key, ts],
            )
            .unwrap();
    }

    fn seed_grant(history: &History, account_id: &str, bot_name: &str, access: &str) {
        history
            .db()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO gcal_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![account_id, bot_name, access, now()],
            )
            .unwrap();
    }

    fn seed_oauth_creds(history: &History, vault: &Vault) {
        vault
            .put_connector(history, "google_oauth_client_id", "test-cid".into())
            .unwrap();
        vault
            .put_connector(history, "google_oauth_client_secret", "test-csec".into())
            .unwrap();
    }

    async fn spawn_mock_gcal() -> (String, Arc<AtomicUsize>) {
        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let hits = refresh_hits.clone();
        let app = AxumRouter::new()
            .route(
                "/token",
                axum_post(move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        AxumJson(json!({
                            "access_token": "ya29.refreshed-token",
                            "scope": gcal_oauth::oauth_scope_string(true),
                            "expires_in": 3600
                        }))
                    }
                }),
            )
            .route(
                "/calendar/v3/calendars/{cal_id}",
                axum_get(|Path(cal_id): Path<String>| async move {
                    AxumJson(json!({
                        "id": cal_id,
                        "summary": "Primary Calendar",
                        "timeZone": "Europe/Warsaw"
                    }))
                }),
            )
            .route(
                "/calendar/v3/users/me/calendarList",
                axum_get(|| async {
                    AxumJson(json!({
                        "items": [
                            {
                                "id": "primary",
                                "summary": "Work",
                                "primary": true,
                                "timeZone": "Europe/Warsaw",
                                "accessRole": "owner"
                            },
                            {
                                "id": "team@group.calendar.google.com",
                                "summary": "Team",
                                "primary": false,
                                "timeZone": "UTC",
                                "accessRole": "writer"
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/calendar/v3/calendars/{cal_id}/events",
                axum_get(|AxumQuery(params): AxumQuery<HashMap<String, String>>| async move {
                    assert_eq!(params.get("singleEvents").map(String::as_str), Some("true"));
                    let q = params.get("q").cloned().unwrap_or_default();
                    AxumJson(json!({
                        "items": [{
                            "id": "evt-1",
                            "summary": if q.is_empty() { "Standup".to_owned() } else { format!("Match: {q}") },
                            "start": { "dateTime": "2026-05-01T09:00:00Z" },
                            "end": { "dateTime": "2026-05-01T09:30:00Z" },
                            "status": "confirmed",
                            "htmlLink": "https://calendar.google.com/event?eid=evt-1"
                        }]
                    }))
                })
                .post(|AxumJson(body): AxumJson<Value>| async move {
                    AxumJson(json!({
                        "id": "evt-created-42",
                        "summary": body["summary"],
                        "start": body["start"],
                        "end": body["end"],
                        "location": body.get("location").cloned().unwrap_or(Value::Null),
                        "status": "confirmed",
                        "htmlLink": "https://calendar.google.com/event?eid=evt-created-42"
                    }))
                }),
            )
            .route(
                "/calendar/v3/calendars/{cal_id}/events/{event_id}",
                axum_patch(|Path((_cal, event_id)): Path<(String, String)>, AxumJson(body): AxumJson<Value>| async move {
                    AxumJson(json!({
                        "id": event_id,
                        "summary": body.get("summary").and_then(Value::as_str).unwrap_or("Updated"),
                        "start": { "dateTime": "2026-05-01T10:00:00Z" },
                        "end": { "dateTime": "2026-05-01T11:00:00Z" },
                        "status": "confirmed",
                        "htmlLink": format!("https://calendar.google.com/event?eid={event_id}")
                    }))
                })
                .delete(|| async { AxumStatus::NO_CONTENT }),
            )
            .route(
                "/calendar/v3/freeBusy",
                axum_post(|AxumJson(body): AxumJson<Value>| async move {
                    let mut cals = serde_json::Map::new();
                    for item in body["items"].as_array().unwrap() {
                        let id = item["id"].as_str().unwrap().to_owned();
                        cals.insert(
                            id,
                            json!({
                                "busy": [{
                                    "start": "2026-05-01T09:00:00Z",
                                    "end": "2026-05-01T10:00:00Z"
                                }]
                            }),
                        );
                    }
                    AxumJson(json!({
                        "timeMin": body["timeMin"],
                        "timeMax": body["timeMax"],
                        "calendars": cals
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), refresh_hits)
    }

    #[test]
    fn migration_creates_gcal_tables_and_enforces_access_check_constraint() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let version: usize = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, crate::history::latest_version());
        assert!(version >= 135);

        let ts = now();
        db.execute(
            "INSERT INTO gcal_accounts (id, email, label, scopes, default_calendar_id, timezone, enabled, vault_token_key, created_ms, updated_ms)
             VALUES ('acc1', 'a@example.com', 'Work', 'readonly', 'primary', 'UTC', 1, 'gcal token acc1', ?1, ?1)",
            [ts],
        )
        .unwrap();
        // Invalid access value must be rejected by CHECK constraint.
        let bad = db.execute(
            "INSERT INTO gcal_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('acc1', 'Chief', 'admin', ?1)",
            [ts],
        );
        assert!(bad.is_err());
        // Valid access values succeed.
        db.execute(
            "INSERT INTO gcal_bot_grants (account_id, bot_name, access, updated_ms) VALUES ('acc1', 'Chief', 'read_write', ?1)",
            [ts],
        )
        .unwrap();
    }

    #[test]
    fn rfc3339_and_event_time_validation_rejects_bad_inputs() {
        assert!(parse_rfc3339("2026-05-01T09:00:00Z", "time_min").is_ok());
        assert!(parse_rfc3339("2026-05-01T09:00:00+02:00", "time_min").is_ok());
        assert!(parse_rfc3339("2026-05-01", "time_min").is_err());
        assert!(parse_rfc3339("not-a-date", "time_min").is_err());

        // Inverted window fails.
        let cmd = GcalCommand::Events {
            account: None,
            calendar_id: None,
            time_min: "2026-05-02T00:00:00Z".into(),
            time_max: "2026-05-01T00:00:00Z".into(),
            query: None,
            limit: None,
        };
        assert!(prepare_command(&cmd, "primary", "UTC").is_err());

        // Event end <= start fails; mismatched date vs datetime fails.
        let bad_create = GcalCommand::CreateEvent {
            account: None,
            calendar_id: None,
            summary: "Test".into(),
            start: "2026-05-01T10:00:00Z".into(),
            end: "2026-05-01T10:00:00Z".into(),
            description: None,
            location: None,
            attendees: vec![],
            timezone: None,
        };
        assert!(prepare_command(&bad_create, "primary", "UTC").is_err());

        let mixed = GcalCommand::CreateEvent {
            account: None,
            calendar_id: None,
            summary: "Test".into(),
            start: "2026-05-01".into(),
            end: "2026-05-02T00:00:00Z".into(),
            description: None,
            location: None,
            attendees: vec![],
            timezone: None,
        };
        assert!(prepare_command(&mixed, "primary", "UTC").is_err());

        // Empty update patch fails.
        let empty_patch = GcalCommand::UpdateEvent {
            account: None,
            calendar_id: None,
            event_id: "evt-1".into(),
            summary: None,
            start: None,
            end: None,
            description: None,
            location: None,
            attendees: None,
            timezone: None,
        };
        assert!(prepare_command(&empty_patch, "primary", "UTC").is_err());
    }

    #[tokio::test]
    async fn mock_calendar_api_executes_all_six_tools_and_test_endpoint() {
        let (base_url, refresh_hits) = spawn_mock_gcal().await;
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_oauth_creds(&history, &vault);
        seed_account(&history, &vault, "acc-rw", "boss@example.com", SCOPE_READ_WRITE, true);
        seed_grant(&history, "acc-rw", "Chief", ACCESS_READ_WRITE);
        let api = GcalApi::for_test(&base_url);

        // 1. calendars
        let out = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "Chief",
            GcalCommand::Calendars { account: None },
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["calendars"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["calendars"][0]["primary"], true);

        // 2. events
        let out = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "Chief",
            GcalCommand::Events {
                account: None,
                calendar_id: None,
                time_min: "2026-05-01T00:00:00Z".into(),
                time_max: "2026-05-02T00:00:00Z".into(),
                query: Some("Sprint".into()),
                limit: Some(10),
            },
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["count"], 1);
        assert_eq!(parsed["events"][0]["summary"], "Match: Sprint");

        // 3. freebusy
        let out = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "Chief",
            GcalCommand::FreeBusy {
                account: None,
                calendar_ids: vec!["primary".into(), "team@group.calendar.google.com".into()],
                time_min: "2026-05-01T08:00:00Z".into(),
                time_max: "2026-05-01T18:00:00Z".into(),
            },
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["calendars"]["primary"]["busy"].as_array().unwrap().len(), 1);
        assert_eq!(
            parsed["calendars"]["team@group.calendar.google.com"]["busy"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // 4. create_event
        let out = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "Chief",
            GcalCommand::CreateEvent {
                account: None,
                calendar_id: None,
                summary: "Design Review".into(),
                start: "2026-05-01T14:00:00Z".into(),
                end: "2026-05-01T15:00:00Z".into(),
                description: Some("Discuss API".into()),
                location: Some("Room B".into()),
                attendees: vec!["dev@example.com".into()],
                timezone: Some("UTC".into()),
            },
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["event"]["id"], "evt-created-42");
        assert!(parsed["event"]["htmlLink"].as_str().unwrap().contains("evt-created-42"));

        // 5. update_event
        let out = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "Chief",
            GcalCommand::UpdateEvent {
                account: None,
                calendar_id: None,
                event_id: "evt-created-42".into(),
                summary: Some("Updated Review".into()),
                start: None,
                end: None,
                description: None,
                location: None,
                attendees: None,
                timezone: None,
            },
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["event"]["summary"], "Updated Review");

        // 6. delete_event
        let out = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "Chief",
            GcalCommand::DeleteEvent {
                account: None,
                calendar_id: None,
                event_id: "evt-created-42".into(),
            },
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["deleted"], true);

        // 7. test endpoint forces token refresh + checks calendar metadata + updates timezone.
        let test_res = test_account_connection(&history, Some(&vault), &api, "acc-rw")
            .await
            .unwrap();
        assert_eq!(test_res["ok"], true);
        assert_eq!(test_res["timezone"], "Europe/Warsaw");
        assert_eq!(test_res["account"]["timezone"], "Europe/Warsaw");
        assert!(refresh_hits.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn strict_per_bot_grant_enforcement_denies_unauthorized_reads_and_writes() {
        let (base_url, _) = spawn_mock_gcal().await;
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_oauth_creds(&history, &vault);
        seed_account(&history, &vault, "acc-rw", "rw@example.com", SCOPE_READ_WRITE, true);
        seed_account(&history, &vault, "acc-ro", "ro@example.com", SCOPE_READONLY, true);
        seed_account(&history, &vault, "acc-off", "off@example.com", SCOPE_READ_WRITE, false);

        seed_grant(&history, "acc-rw", "Reader", ACCESS_READ);
        seed_grant(&history, "acc-rw", "Denied", ACCESS_NONE);
        seed_grant(&history, "acc-ro", "WriterOnReadOnlyAcct", ACCESS_READ_WRITE);
        seed_grant(&history, "acc-off", "DisabledUser", ACCESS_READ_WRITE);

        let api = GcalApi::for_test(&base_url);

        // 1. Bot with 'none' grant is denied even read.
        let err = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "Denied",
            GcalCommand::Calendars { account: Some("acc-rw".into()) },
        )
        .await
        .unwrap_err();
        assert!(err.contains("not granted"));

        // 2. Unlisted bot is denied.
        let err = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "Stranger",
            GcalCommand::Calendars { account: None },
        )
        .await
        .unwrap_err();
        assert!(err.contains("does not have Google Calendar access"));

        // 3. Bot with 'read' grant can read calendars, but CANNOT create/update/delete.
        assert!(
            execute_bot_command(
                &history,
                Some(&vault),
                &api,
                "Reader",
                GcalCommand::Calendars { account: None },
            )
            .await
            .is_ok()
        );
        for write_cmd in [
            GcalCommand::CreateEvent {
                account: None,
                calendar_id: None,
                summary: "Nope".into(),
                start: "2026-05-01T10:00:00Z".into(),
                end: "2026-05-01T11:00:00Z".into(),
                description: None,
                location: None,
                attendees: vec![],
                timezone: None,
            },
            GcalCommand::UpdateEvent {
                account: None,
                calendar_id: None,
                event_id: "evt-1".into(),
                summary: Some("Nope".into()),
                start: None,
                end: None,
                description: None,
                location: None,
                attendees: None,
                timezone: None,
            },
            GcalCommand::DeleteEvent {
                account: None,
                calendar_id: None,
                event_id: "evt-1".into(),
            },
        ] {
            let err = execute_bot_command(&history, Some(&vault), &api, "Reader", write_cmd)
                .await
                .unwrap_err();
            assert!(err.contains("read_write"), "unexpected error: {err}");
        }

        // 4. Bot with 'read_write' grant on a readonly-scoped account CANNOT write.
        let err = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "WriterOnReadOnlyAcct",
            GcalCommand::DeleteEvent {
                account: Some("acc-ro".into()),
                calendar_id: None,
                event_id: "evt-1".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("read-only"));

        // 5. Disabled account denies even granted bots.
        let err = execute_bot_command(
            &history,
            Some(&vault),
            &api,
            "DisabledUser",
            GcalCommand::Calendars { account: Some("acc-off".into()) },
        )
        .await
        .unwrap_err();
        assert!(err.contains("disabled"));
    }

    #[test]
    fn disconnect_removes_vault_token_account_and_cascades_grants() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_account(&history, &vault, "acc-del", "del@example.com", SCOPE_READ_WRITE, true);
        seed_grant(&history, "acc-del", "Chief", ACCESS_READ_WRITE);
        seed_grant(&history, "acc-del", "Research", ACCESS_READ);
        let key = vault_token_key("acc-del");
        assert!(vault.lookup(&history, &key).unwrap().is_some());

        assert!(delete_account_and_cleanup(&history, Some(&vault), "acc-del").unwrap());
        assert!(!delete_account_and_cleanup(&history, Some(&vault), "acc-del").unwrap());
        assert!(vault.lookup(&history, &key).unwrap().is_none());

        let db = history.db().unwrap();
        let acc_count: i64 = db
            .query_row("SELECT count(*) FROM gcal_accounts WHERE id='acc-del'", [], |r| r.get(0))
            .unwrap();
        let grant_count: i64 = db
            .query_row("SELECT count(*) FROM gcal_bot_grants WHERE account_id='acc-del'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(acc_count, 0);
        assert_eq!(grant_count, 0);
    }

    #[test]
    fn cli_and_mcp_parsers_produce_matching_commands() {
        let cli_ev = parse_cli_args(&[
            "events".into(),
            "--from".into(),
            "2026-05-01T00:00:00Z".into(),
            "--to".into(),
            "2026-05-02T00:00:00Z".into(),
            "--query".into(),
            "demo".into(),
            "--limit".into(),
            "15".into(),
        ])
        .unwrap();
        let mcp_ev = GcalCommand::parse_mcp(
            "gcal_events",
            &json!({
                "time_min": "2026-05-01T00:00:00Z",
                "time_max": "2026-05-02T00:00:00Z",
                "query": "demo",
                "limit": 15
            }),
        )
        .unwrap();
        assert_eq!(cli_ev, mcp_ev);
        assert!(GcalCommand::parse_mcp("gcal_events", &json!({
            "time_min": "2026-05-01T00:00:00Z",
            "time_max": "2026-05-02T00:00:00Z",
            "limit": 99
        })).is_err());
    }

    #[tokio::test]
    async fn operator_http_routes_enforce_auth_never_leak_tokens_and_allow_oauth_callback() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_oauth_creds(&history, &vault);
        seed_account(&history, &vault, "acc-http", "op@example.com", SCOPE_READ_WRITE, true);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "c".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: Some(vault.clone()),
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");

        // Unauthenticated GET /api/integrations/gcal/accounts must fail with 401.
        let unauth = client
            .get(format!("{base}/api/integrations/gcal/accounts"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Unauthenticated GET to both the unified /api/integrations/google/oauth/callback
        // and legacy /api/integrations/gcal/oauth/callback are allowed through middleware (browser redirect).
        for callback_path in [
            "/api/integrations/google/oauth/callback",
            "/api/integrations/gcal/oauth/callback",
        ] {
            let cb = client
                .get(format!("{base}{callback_path}?state=invalid&code=abc"))
                .send()
                .await
                .unwrap();
            assert_eq!(cb.status(), StatusCode::OK, "path {callback_path}");
            assert_eq!(
                cb.headers().get("referrer-policy").and_then(|v| v.to_str().ok()),
                Some("no-referrer"),
                "path {callback_path}"
            );
        }

        // Authenticated GET /api/integrations/gcal/accounts returns metadata and NEVER leaks tokens or vault keys.
        let resp = client
            .get(format!("{base}/api/integrations/gcal/accounts"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body_text = resp.text().await.unwrap();
        assert!(!body_text.contains("test-refresh"));
        assert!(!body_text.contains("valid-access"));
        assert!(!body_text.contains("vault_token_key"));
        let listed: Value = serde_json::from_str(&body_text).unwrap();
        assert_eq!(listed["oauth_configured"], true);
        assert_eq!(
            listed["redirect_uri"],
            format!("{base}/api/integrations/google/oauth/callback")
        );
        assert_eq!(listed["accounts"][0]["email"], "op@example.com");

        // Toggle, patch, put grants, and delete all work with operator auth + Origin.
        let toggle = client
            .post(format!("{base}/api/integrations/gcal/accounts/acc-http/toggle"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"enabled": false}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(toggle.status(), StatusCode::OK);
        let toggled: Value = serde_json::from_slice(&toggle.bytes().await.unwrap()).unwrap();
        assert_eq!(toggled["enabled"], false);

        let patched = client
            .patch(format!("{base}/api/integrations/gcal/accounts/acc-http"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"label": "Personal", "default_calendar_id": "primary", "timezone": "America/New_York"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(patched.status(), StatusCode::OK);
        let patched_json: Value = serde_json::from_slice(&patched.bytes().await.unwrap()).unwrap();
        assert_eq!(patched_json["label"], "Personal");
        assert_eq!(patched_json["timezone"], "America/New_York");

        let granted = client
            .put(format!("{base}/api/integrations/gcal/accounts/acc-http/grants"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"grants": {"Chief": "read_write", "Research": "read"}}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(granted.status(), StatusCode::OK);
        let granted_json: Value = serde_json::from_slice(&granted.bytes().await.unwrap()).unwrap();
        assert_eq!(granted_json["grants"]["Chief"], "read_write");
        assert_eq!(granted_json["grants"]["Research"], "read");

        let del = client
            .delete(format!("{base}/api/integrations/gcal/accounts/acc-http"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .send()
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        assert!(vault.lookup(&history, &vault_token_key("acc-http")).unwrap().is_none());

        server.abort();
    }

    #[tokio::test]
    async fn refresh_access_token_propagates_vault_write_error_on_refresh_rotation() {
        let app = axum::Router::new().route(
            "/token",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "access_token": "ya29.new-access",
                    "refresh_token": "1//rotated-refresh",
                    "scope": gcal_oauth::oauth_scope_string(false),
                    "expires_in": 3600
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_oauth_creds(&history, &vault);
        seed_account(&history, &vault, "acc-rot", "rot@example.com", SCOPE_READONLY, true);

        // Fail any Vault update to simulate a Vault write error during refresh-token rotation.
        history
            .db()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER block_vault_secret_update
                 BEFORE UPDATE ON vault_secrets
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated vault write failure');
                 END;",
            )
            .unwrap();

        let creds = load_client_credentials(&history, Some(&vault)).unwrap().unwrap();
        let account = load_account_row(&history.db().unwrap(), "acc-rot").unwrap().unwrap();
        let api = GcalApi::for_test(&format!("http://{addr}"));
        let err = api
            .refresh_access_token(&history, &vault, &creds, &account)
            .await
            .unwrap_err();
        assert!(err.contains("rotated"), "unexpected error: {err}");
        assert!(read_cached_token("acc-rot", now()).is_none());

        // Preserve the rotated secret without caching a partial access token.
        history.db().unwrap().execute_batch("DROP TRIGGER block_vault_secret_update").unwrap();
        let mut elevated = account;
        elevated.scopes = SCOPE_READ_WRITE.to_owned();
        let err = api.refresh_access_token(&history, &vault, &creds, &elevated).await.unwrap_err();
        assert!(err.contains("permissions"));
        let saved = read_token_bundle(&vault, &history, &elevated.vault_token_key).unwrap().unwrap();
        assert_eq!(saved.refresh_token, "1//rotated-refresh");
        assert!(saved.access_token.is_none());
        assert!(read_cached_token("acc-rot", now()).is_none());

        server.abort();
    }

    #[tokio::test]
    async fn put_grants_treats_bot_name_case_insensitively_without_duplicates() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        seed_account(&history, &vault, "acc-case", "case@example.com", SCOPE_READ_WRITE, true);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "d".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history: history.clone(),
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: Some(vault),
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");

        let first = client
            .put(format!("{base}/api/integrations/gcal/accounts/acc-case/grants"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"grants": {"Comms": "read"}}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);

        let second = client
            .put(format!("{base}/api/integrations/gcal/accounts/acc-case/grants"))
            .bearer_auth(&token)
            .header("Origin", &base)
            .header("Content-Type", "application/json")
            .body(json!({"grants": {"comms": "read_write"}}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        let second_json: Value = serde_json::from_slice(&second.bytes().await.unwrap()).unwrap();
        assert_eq!(second_json["grants"]["comms"], "read_write");
        assert!(second_json["grants"].get("Comms").is_none());

        let count: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM gcal_bot_grants WHERE account_id = 'acc-case'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        server.abort();
    }

    #[test]
    fn calendar_and_event_id_validators_reject_dot_segments() {
        for bad in [".", "..", " . ", " .. "] {
            assert!(
                valid_calendar_id(bad).is_err(),
                "expected valid_calendar_id({bad:?}) to fail"
            );
            assert!(
                valid_event_id(bad).is_err(),
                "expected valid_event_id({bad:?}) to fail"
            );
        }
        assert_eq!(valid_calendar_id("primary").unwrap(), "primary");
        assert_eq!(
            valid_calendar_id("team.cal@group.calendar.google.com").unwrap(),
            "team.cal@group.calendar.google.com"
        );
        assert_eq!(valid_event_id("evt_123.abc").unwrap(), "evt_123.abc");
    }

    #[test]
    fn set_bot_grant_rejects_ambiguous_account_match() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Shop"]);
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO gcal_accounts(id,email,label,scopes,default_calendar_id,timezone,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('one@example.com','two@example.com','Cal 1','calendar','primary','UTC',1,'kc1',100,100),
                   ('gc2','one@example.com','Cal 2','calendar','primary','UTC',1,'kc2',200,200)",
            [],
        )
        .unwrap();
        let err = set_bot_grant(&db, "Shop", "read", Some("one@example.com"), 300)
            .unwrap()
            .unwrap_err();
        assert!(err.contains("Multiple Google Calendar accounts match"), "{err}");
        assert!(err.contains("exact account id"), "{err}");
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM gcal_bot_grants", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}

#[cfg(test)]
#[tokio::test]
async fn google_oauth_broker_gcal_exchange_and_refresh() {
    use crate::google_oauth_broker::{Credentials, fixture::*};
    let temp = tempfile::tempdir().unwrap();
    let history = History::open_at(&temp.path().join("workspace")).unwrap();
    let vault = Vault::fixture();
    let base = mock(gcal_oauth::oauth_scope_string(true).into()).await;
    let creds = Credentials::Broker(base.clone());
    let store = gcal_oauth::PendingStore::default();
    let endpoints = gcal_oauth::OAuthEndpoints {
        userinfo_url: Url::parse(&format!("{base}/profile")).unwrap(),
        calendar_api_base: Url::parse(&base).unwrap(),
        ..Default::default()
    };
    let url = store.begin(&creds, REDIRECT, "Calendar".into(), true, &endpoints.auth_url).unwrap();
    let (state, code) = params(&base, url);
    let api = GcalApi::for_test(&base);
    gcal_oauth::complete_oauth_flow(
        &history, &vault, &store, &api.http, &endpoints, &creds, &state, &code,
    ).await.unwrap();
    let id: String = history.db().unwrap().query_row("SELECT id FROM gcal_accounts", [], |r| r.get(0)).unwrap();
    let account = load_account_row(&history.db().unwrap(), &id).unwrap().unwrap();
    assert_eq!(api.refresh_access_token(&history, &vault, &creds, &account).await.unwrap(), "fresh");
}
