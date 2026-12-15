//! Google Calendar OAuth2 PKCE + Vault token storage (`gcal_integration`).
//!
//! Mirrors `drive_oauth.rs`:
//! - PKCE (S256) + 32-byte random CSRF `state` with 10-minute TTL and single-use consumption.
//! - Reuses Google OAuth client credentials from env, Vault, or `SWARMHUB_DRIVE_CREDENTIALS_FILE`.
//! - Stores per-account refresh/access tokens ONLY in SwarmHub Vault under reserved `gcal token <id>`
//!   keys that bots can never request, fill, or inspect (`vault::workload::reserved_name`).

use crate::{
    ApiError, Workspace,
    core::Failure,
    history::{History, StoreError, now},
    vault::Vault,
};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderName, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use ring::{
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

pub(crate) const SCOPE_READONLY: &str = "readonly";
pub(crate) const SCOPE_READ_WRITE: &str = "read_write";

pub(crate) const GOOGLE_SCOPE_CALENDAR_READONLY: &str =
    "https://www.googleapis.com/auth/calendar.readonly";
pub(crate) const GOOGLE_SCOPE_CALENDAR_EVENTS: &str =
    "https://www.googleapis.com/auth/calendar.events";
pub(crate) const GOOGLE_SCOPE_USERINFO_EMAIL: &str =
    "https://www.googleapis.com/auth/userinfo.email";

pub(crate) const CALLBACK_PATH: &str = "/api/integrations/google/oauth/callback";
pub(crate) const LEGACY_CALLBACK_PATH: &str = "/api/integrations/gcal/oauth/callback";
pub(crate) const START_PATH: &str = "/api/integrations/gcal/oauth/start";

const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub(crate) const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
pub(crate) const GOOGLE_CALENDAR_API_BASE: &str = "https://www.googleapis.com/calendar/v3";

const MAX_PENDING_ATTEMPTS: usize = 32;
const PENDING_TTL: Duration = Duration::from_secs(600);
const MAX_HTTP_BODY_BYTES: usize = 65_536;

const VAULT_CREDENTIAL_PAIRS: &[(&str, &str)] = &[
    ("google_oauth_client_id", "google_oauth_client_secret"),
    ("gcal oauth client_id", "gcal oauth client_secret"),
    ("Google OAuth Client ID", "Google OAuth Client Secret"),
];

const DRIVE_CREDS_ENV: &str = "SWARMHUB_DRIVE_CREDENTIALS_FILE";
const GCAL_REDIRECT_ENV: &str = "SWARMHUB_GCAL_REDIRECT_URI";

static PENDING: LazyLock<PendingStore> = LazyLock::new(PendingStore::default);

static PROD_HTTP: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .build()
        .expect("fixed Google OAuth HTTP client")
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
    pub source: &'static str,
}

#[derive(Clone, Debug)]
pub(crate) struct OAuthEndpoints {
    pub auth_url: Url,
    pub token_url: Url,
    pub userinfo_url: Url,
    pub calendar_api_base: Url,
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            auth_url: Url::parse(GOOGLE_AUTH_URL).expect("fixed auth URL"),
            token_url: Url::parse(GOOGLE_TOKEN_URL).expect("fixed token URL"),
            userinfo_url: Url::parse(GOOGLE_USERINFO_URL).expect("fixed userinfo URL"),
            calendar_api_base: Url::parse(GOOGLE_CALENDAR_API_BASE)
                .expect("fixed calendar API base"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TokenBundle {
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub scopes: String,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingAttempt {
    pub state: String,
    pub verifier: String,
    pub label: String,
    pub write: bool,
    pub redirect_uri: String,
    pub until: Instant,
}

#[derive(Default)]
pub(crate) struct PendingStore {
    attempts: Mutex<Vec<PendingAttempt>>,
}

impl PendingStore {
    pub(crate) fn begin(
        &self,
        client_id: &str,
        redirect_uri: &str,
        label: String,
        write: bool,
        auth_url: &Url,
    ) -> Result<Url, ApiError> {
        let mut state_bytes = [0u8; 32];
        let mut verifier_bytes = [0u8; 32];
        let random = SystemRandom::new();
        random.fill(&mut state_bytes).map_err(|_| StoreError)?;
        random.fill(&mut verifier_bytes).map_err(|_| StoreError)?;
        let state = URL_SAFE_NO_PAD.encode(state_bytes);
        let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()).as_ref());

        let now_instant = Instant::now();
        let mut guard = self.attempts.lock().map_err(|_| StoreError)?;
        guard.retain(|entry| entry.until > now_instant);
        while guard.len() >= MAX_PENDING_ATTEMPTS {
            guard.remove(0);
        }
        guard.push(PendingAttempt {
            state: state.clone(),
            verifier,
            label,
            write,
            redirect_uri: redirect_uri.to_owned(),
            until: now_instant + PENDING_TTL,
        });
        drop(guard);

        let scope = oauth_scope_string(write);
        let mut url = auth_url.clone();
        url.query_pairs_mut()
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent")
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("scope", scope);
        Ok(url)
    }

    pub(crate) fn take(&self, candidate_state: &str) -> Result<Option<PendingAttempt>, ApiError> {
        if candidate_state.is_empty() {
            return Ok(None);
        }
        let now_instant = Instant::now();
        let mut guard = self.attempts.lock().map_err(|_| StoreError)?;
        guard.retain(|entry| entry.until > now_instant);
        let pos = guard
            .iter()
            .position(|entry| crate::token_matches(candidate_state, &entry.state));
        Ok(pos.map(|idx| guard.remove(idx)))
    }
}

pub(crate) fn oauth_scope_string(write: bool) -> &'static str {
    if write {
        // Space-separated OAuth2 scopes for read+write calendar access + email identity.
        const WRITE_SCOPES: &str = "https://www.googleapis.com/auth/calendar.events https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/userinfo.email";
        WRITE_SCOPES
    } else {
        const READ_SCOPES: &str = "https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/userinfo.email";
        READ_SCOPES
    }
}

pub(crate) fn vault_token_key(account_id: &str) -> String {
    format!("gcal token {account_id}")
}

pub(crate) fn redirect_uri(port: u16) -> String {
    if let Ok(raw) = env::var(GCAL_REDIRECT_ENV) {
        let trimmed = raw.trim();
        if let Ok(parsed) = Url::parse(trimmed)
            && matches!(parsed.scheme(), "http" | "https")
        {
            return trimmed.to_owned();
        }
    }
    format!("http://127.0.0.1:{port}{CALLBACK_PATH}")
}

pub(crate) fn valid_credential(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && value.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) fn sanitize_label(raw: Option<&str>) -> Result<String, Failure> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.len() > 80 || trimmed.chars().any(char::is_control) {
        return Err(Failure::Input(
            "Use up to 80 printable characters for the Google Calendar label.",
        ));
    }
    Ok(trimmed.to_owned())
}

fn load_env_pair(id_var: &str, secret_var: &str) -> Option<ClientCredentials> {
    let id = env::var(id_var).ok()?;
    let secret = env::var(secret_var).ok()?;
    let id = id.trim().to_owned();
    let secret = secret.trim().to_owned();
    if valid_credential(&id) && valid_credential(&secret) {
        Some(ClientCredentials {
            client_id: id,
            client_secret: secret,
            source: "env",
        })
    } else {
        None
    }
}

#[derive(Deserialize)]
struct OAuthClientJsonFields {
    client_id: String,
    client_secret: String,
}

#[derive(Deserialize)]
struct GoogleOAuthClientJson {
    #[serde(default)]
    installed: Option<OAuthClientJsonFields>,
    #[serde(default)]
    web: Option<OAuthClientJsonFields>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
}

fn parse_google_oauth_client_json(raw: &str, source: &'static str) -> Option<ClientCredentials> {
    let parsed: GoogleOAuthClientJson = serde_json::from_str(raw.trim()).ok()?;
    let (id, secret) = if let Some(installed) = parsed.installed {
        (installed.client_id, installed.client_secret)
    } else if let Some(web) = parsed.web {
        (web.client_id, web.client_secret)
    } else {
        (parsed.client_id?, parsed.client_secret?)
    };
    let id = id.trim().to_owned();
    let secret = secret.trim().to_owned();
    if valid_credential(&id) && valid_credential(&secret) {
        Some(ClientCredentials {
            client_id: id,
            client_secret: secret,
            source,
        })
    } else {
        None
    }
}

fn load_drive_credentials_file() -> Option<ClientCredentials> {
    let path = env::var_os(DRIVE_CREDS_ENV)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return None;
    }
    let mut data = Vec::new();
    file.take(16_385).read_to_end(&mut data).ok()?;
    if data.len() > 16_384 {
        return None;
    }
    let text = std::str::from_utf8(&data).ok()?;
    parse_google_oauth_client_json(text, "drive_file")
}

/// Resolves Google OAuth client credentials from env, Vault, or `SWARMHUB_DRIVE_CREDENTIALS_FILE`.
pub(crate) fn load_client_credentials(
    history: &History,
    vault: Option<&Vault>,
) -> Result<Option<ClientCredentials>, ApiError> {
    if let Some(creds) = load_env_pair("SWARMHUB_GCAL_CLIENT_ID", "SWARMHUB_GCAL_CLIENT_SECRET") {
        return Ok(Some(creds));
    }
    if let Some(creds) = load_env_pair(
        "SWARMHUB_GOOGLE_OAUTH_CLIENT_ID",
        "SWARMHUB_GOOGLE_OAUTH_CLIENT_SECRET",
    ) {
        return Ok(Some(creds));
    }
    if let Some(creds) = load_env_pair("SWARMHUB_GOOGLE_CLIENT_ID", "SWARMHUB_GOOGLE_CLIENT_SECRET")
    {
        return Ok(Some(creds));
    }
    if let Some(vault) = vault {
        if let Some(raw) = vault.lookup(history, "google oauth client")?
            && let Some(creds) = parse_google_oauth_client_json(&raw, "vault")
        {
            return Ok(Some(creds));
        }
        for &(id_key, secret_key) in VAULT_CREDENTIAL_PAIRS {
            if let (Some(id), Some(secret)) = (
                vault.lookup(history, id_key)?,
                vault.lookup(history, secret_key)?,
            ) {
                let id = id.trim().to_owned();
                let secret = secret.trim().to_owned();
                if valid_credential(&id) && valid_credential(&secret) {
                    return Ok(Some(ClientCredentials {
                        client_id: id,
                        client_secret: secret,
                        source: "vault",
                    }));
                }
            }
        }
    }
    if let Some(creds) = load_drive_credentials_file() {
        return Ok(Some(creds));
    }
    Ok(None)
}

pub(crate) fn read_token_bundle(
    vault: &Vault,
    history: &History,
    key: &str,
) -> Result<Option<TokenBundle>, ApiError> {
    let Some(raw) = vault.lookup(history, key)? else {
        return Ok(None);
    };
    serde_json::from_str::<TokenBundle>(&raw)
        .map(Some)
        .map_err(|_| ApiError::ConnectedFiles("Stored Google Calendar credentials are unreadable."))
}

pub(crate) fn write_token_bundle(
    vault: &Vault,
    history: &History,
    key: &str,
    bundle: &TokenBundle,
) -> Result<(), ApiError> {
    let serialized = serde_json::to_string(bundle)
        .map_err(|_| ApiError::ConnectedFiles("Could not encode Google Calendar credentials."))?;
    vault.put_connector(history, key, serialized)
}

#[derive(Deserialize)]
struct StartQuery {
    label: Option<String>,
    write: Option<String>,
}

#[derive(Deserialize)]
struct CallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct TokenExchangeResponse {
    scope: Option<String>,
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct UserInfoResponse {
    email: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrimaryCalendarResponse {
    #[serde(default)]
    time_zone: Option<String>,
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(START_PATH, get(start_oauth))
        .route(LEGACY_CALLBACK_PATH, get(callback_oauth))
}

pub(crate) fn take_pending(state: &str) -> Result<Option<PendingAttempt>, ApiError> {
    PENDING.take(state)
}

fn parse_write_flag(raw: Option<&str>) -> Result<bool, Failure> {
    match raw.map(str::trim) {
        None | Some("") | Some("0") | Some("false") | Some("FALSE") | Some("False") => Ok(false),
        Some("1") | Some("true") | Some("TRUE") | Some("True") => Ok(true),
        Some(_) => Err(Failure::Input("Parameter `write` must be 0 or 1.")),
    }
}

async fn start_oauth(
    State(w): State<Workspace>,
    Query(query): Query<StartQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let vault = w.vault.as_ref().ok_or(ApiError::Conflict(
        "Configure the SwarmHub Vault before connecting Google Calendar.",
    ))?;
    // Verify Vault is unlocked before starting browser consent.
    let _ = vault.lookup(&w.history, "gcal probe")?;
    let creds = load_client_credentials(&w.history, Some(vault))?.ok_or(Failure::Input(
        "Google OAuth client credentials are not configured. Save \"google oauth client\" (or google_oauth_client_id and google_oauth_client_secret) in Settings -> Vault (or set SWARMHUB_GOOGLE_CLIENT_ID / SWARMHUB_GOOGLE_CLIENT_SECRET).",
    ))?;
    let label = sanitize_label(query.label.as_deref())?;
    let write = parse_write_flag(query.write.as_deref())?;
    let redirect = redirect_uri(w.port);
    let endpoints = OAuthEndpoints::default();
    let url = PENDING.begin(
        &creds.client_id,
        &redirect,
        label,
        write,
        &endpoints.auth_url,
    )?;
    Ok(Json(serde_json::json!({
        "url": url.as_str(),
        "scopes": if write { SCOPE_READ_WRITE } else { SCOPE_READONLY },
        "redirect_uri": redirect,
    })))
}

fn render_callback_response(outcome: Result<String, String>) -> Response {
    let (status, html) = match outcome {
        Ok(email) => (
            StatusCode::OK,
            format!(
                "<!doctype html><meta charset=utf-8><title>Google Calendar connected</title>\
                 <style>body{{font-family:-apple-system,BlinkMacSystemFont,sans-serif;max-width:520px;margin:64px auto;padding:0 20px;color:#1d1d1f}}h1{{font-size:22px}}p{{color:#515154;line-height:1.5}}</style>\
                 <h1>Google Calendar connected</h1>\
                 <p>Connected <strong>{}</strong> to SwarmHub. You may close this tab and return to Settings.</p>",
                escape_html(&email)
            ),
        ),
        Err(reason) => (
            StatusCode::OK,
            format!(
                "<!doctype html><meta charset=utf-8><title>Google Calendar setup incomplete</title>\
                 <style>body{{font-family:-apple-system,BlinkMacSystemFont,sans-serif;max-width:520px;margin:64px auto;padding:0 20px;color:#1d1d1f}}h1{{font-size:22px}}p{{color:#515154;line-height:1.5}}</style>\
                 <h1>Google Calendar setup incomplete</h1>\
                 <p>{}</p><p>Close this tab, return to SwarmHub, and try again.</p>",
                escape_html(&reason)
            ),
        ),
    };
    let mut response = (status, Html(html)).into_response();
    response.headers_mut().insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    response
}

pub(crate) async fn finish_oauth_callback(
    w: Workspace,
    attempt: PendingAttempt,
    code: Option<&str>,
    error: Option<&str>,
) -> Response {
    let outcome = complete_attempt_from_workspace(&w, attempt, code, error).await;
    render_callback_response(outcome)
}

async fn callback_oauth(
    State(w): State<Workspace>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    if let Some(error) = query.error.as_deref().filter(|e| !e.trim().is_empty()) {
        return render_callback_response(Err(format!(
            "Google declined the connection ({}).",
            sanitize_error_token(error)
        )));
    }
    let Some(state) = query.state.as_deref().filter(|s| !s.is_empty()) else {
        return render_callback_response(Err("Missing OAuth state parameter.".to_owned()));
    };
    let attempt = match take_pending(state) {
        Ok(Some(attempt)) => attempt,
        Ok(None) => {
            return render_callback_response(Err(
                "The OAuth session expired or is invalid. Start connecting again.".to_owned(),
            ));
        }
        Err(_) => {
            return render_callback_response(Err("OAuth state storage unavailable.".to_owned()));
        }
    };
    finish_oauth_callback(w, attempt, query.code.as_deref(), query.error.as_deref()).await
}

async fn complete_attempt_from_workspace(
    w: &Workspace,
    attempt: PendingAttempt,
    code: Option<&str>,
    error: Option<&str>,
) -> Result<String, String> {
    if let Some(error) = error.filter(|e| !e.trim().is_empty()) {
        return Err(format!("Google declined the connection ({}).", sanitize_error_token(error)));
    }
    let code = code
        .filter(|c| valid_credential(c))
        .ok_or_else(|| "Missing or invalid authorization code.".to_owned())?;
    let vault = w
        .vault
        .as_ref()
        .ok_or_else(|| "SwarmHub Vault is not configured on this server.".to_owned())?;
    let creds = load_client_credentials(&w.history, Some(vault))
        .map_err(|_| "Could not read Google OAuth client credentials.".to_owned())?
        .ok_or_else(|| "Google OAuth client credentials are not configured.".to_owned())?;
    let endpoints = OAuthEndpoints::default();
    exchange_attempt(&w.history, vault, &PROD_HTTP, &endpoints, &creds, attempt, code).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn complete_oauth_flow(
    history: &History,
    vault: &Vault,
    pending: &PendingStore,
    http: &Client,
    endpoints: &OAuthEndpoints,
    creds: &ClientCredentials,
    state: &str,
    code: &str,
) -> Result<String, String> {
    let attempt = pending
        .take(state)
        .map_err(|_| "OAuth state storage unavailable.".to_owned())?
        .ok_or_else(|| "The OAuth session expired or is invalid. Start connecting again.".to_owned())?;
    exchange_attempt(history, vault, http, endpoints, creds, attempt, code).await
}

#[allow(clippy::too_many_arguments)]
async fn exchange_attempt(
    history: &History,
    vault: &Vault,
    http: &Client,
    endpoints: &OAuthEndpoints,
    creds: &ClientCredentials,
    attempt: PendingAttempt,
    code: &str,
) -> Result<String, String> {

    let form = [
        ("client_id", creds.client_id.as_str()),
        ("client_secret", creds.client_secret.as_str()),
        ("redirect_uri", attempt.redirect_uri.as_str()),
        ("code_verifier", attempt.verifier.as_str()),
        ("code", code),
        ("grant_type", "authorization_code"),
    ];
    let token_resp = http
        .post(endpoints.token_url.clone())
        .form(&form)
        .send()
        .await
        .map_err(|_| "Could not reach Google OAuth token endpoint.".to_owned())?;
    if !token_resp.status().is_success() {
        return Err("Google rejected the authorization code.".to_owned());
    }
    let token_body = bounded_bytes(token_resp, MAX_HTTP_BODY_BYTES)
        .await
        .map_err(|_| "Google OAuth returned an oversized or unreadable response.".to_owned())?;
    let exchanged: TokenExchangeResponse = serde_json::from_slice(&token_body)
        .map_err(|_| "Google OAuth returned an invalid token payload.".to_owned())?;
    crate::google_scopes::Grant::Calendar { write: attempt.write }.validate(exchanged.scope.as_deref())?;
    if !valid_credential(&exchanged.access_token) {
        return Err("Google OAuth returned an invalid access token.".to_owned());
    }

    // Resolve the Google account email.
    let user_resp = http
        .get(endpoints.userinfo_url.clone())
        .bearer_auth(&exchanged.access_token)
        .send()
        .await
        .map_err(|_| "Could not reach Google userinfo endpoint.".to_owned())?;
    if !user_resp.status().is_success() {
        return Err("Could not verify Google account email.".to_owned());
    }
    let user_body = bounded_bytes(user_resp, MAX_HTTP_BODY_BYTES)
        .await
        .map_err(|_| "Google userinfo response was unreadable.".to_owned())?;
    let userinfo: UserInfoResponse = serde_json::from_slice(&user_body)
        .map_err(|_| "Google userinfo response did not include an email address.".to_owned())?;
    let email = userinfo.email.trim().to_ascii_lowercase();
    if email.is_empty() || !email.contains('@') || email.len() > 254 || email.chars().any(char::is_control) {
        return Err("Google returned an invalid email address.".to_owned());
    }

    // Best-effort fetch of primary calendar timezone.
    let mut primary_tz = "UTC".to_owned();
    let mut primary_url = endpoints.calendar_api_base.clone();
    {
        let mut segments = primary_url
            .path_segments_mut()
            .map_err(|_| "Invalid Calendar API base URL.".to_owned())?;
        segments.pop_if_empty();
        segments.push("calendars");
        segments.push("primary");
    }
    if let Ok(cal_resp) = http
        .get(primary_url)
        .bearer_auth(&exchanged.access_token)
        .send()
        .await
        && cal_resp.status().is_success()
        && let Ok(cal_body) = bounded_bytes(cal_resp, MAX_HTTP_BODY_BYTES).await
        && let Ok(primary) = serde_json::from_slice::<PrimaryCalendarResponse>(&cal_body)
        && let Some(tz) = primary.time_zone.as_deref()
        && tz.parse::<chrono_tz::Tz>().is_ok()
    {
        primary_tz = tz.to_owned();
    }

    let scopes = if attempt.write {
        SCOPE_READ_WRITE
    } else {
        SCOPE_READONLY
    };
    let timestamp = now();
    let expires_at_ms = exchanged
        .expires_in
        .map(|secs| timestamp.saturating_add((secs as i64).saturating_mul(1000)));

    // Check if an account with this email already exists so re-auth preserves its id & grants.
    let existing: Option<(String, String)> = {
        let db = history
            .db()
            .map_err(|_| "Could not open SwarmHub workspace database.".to_owned())?;
        db.query_row(
            "SELECT id, vault_token_key FROM gcal_accounts WHERE lower(email) = lower(?1)",
            [&email],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| "Could not query Google Calendar accounts.".to_owned())?
    };

    let (account_id, token_key) = match existing {
        Some(pair) => pair,
        None => {
            let id = random_hex_id()
                .map_err(|_| "Could not generate an account identifier.".to_owned())?;
            let key = vault_token_key(&id);
            (id, key)
        }
    };

    let refresh_token = match exchanged
        .refresh_token
        .filter(|tok| valid_credential(tok))
    {
        Some(tok) => tok,
        None => read_token_bundle(vault, history, &token_key)
            .ok()
            .flatten()
            .map(|b| b.refresh_token)
            .filter(|tok| valid_credential(tok))
            .ok_or_else(|| {
                "Google did not return a refresh token. Revoke previous SwarmHub access in your Google Account and reconnect.".to_owned()
            })?,
    };

    let bundle = TokenBundle {
        refresh_token,
        access_token: Some(exchanged.access_token),
        expires_at_ms,
        scopes: scopes.to_owned(),
    };

    // Save tokens to Vault BEFORE recording/updating the DB row so we never have a dangling account without tokens.
    write_token_bundle(vault, history, &token_key, &bundle)
        .map_err(|_| "Could not save Google Calendar tokens in Vault.".to_owned())?;

    {
        let mut db = history
            .db()
            .map_err(|_| "Could not open SwarmHub workspace database.".to_owned())?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "Could not start database transaction.".to_owned())?;
        let label_arg = attempt.label.trim().to_owned();
        let updated = tx
            .execute(
                "UPDATE gcal_accounts
                    SET label = CASE WHEN ?2 != '' THEN ?2 ELSE label END,
                        scopes = ?3,
                        timezone = ?4,
                        enabled = 1,
                        vault_token_key = ?5,
                        last_sync_ms = ?6,
                        last_error = NULL,
                        updated_ms = ?6
                  WHERE id = ?1",
                params![account_id, label_arg, scopes, primary_tz, token_key, timestamp],
            )
            .map_err(|_| "Could not update Google Calendar account.".to_owned())?;
        if updated == 0 {
            tx.execute(
                "INSERT INTO gcal_accounts
                    (id, email, label, scopes, default_calendar_id, timezone, enabled, vault_token_key, last_sync_ms, last_error, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, 'primary', ?5, 1, ?6, ?7, NULL, ?7, ?7)",
                params![
                    account_id,
                    email,
                    label_arg,
                    scopes,
                    primary_tz,
                    token_key,
                    timestamp
                ],
            )
            .map_err(|_| "Could not save Google Calendar account.".to_owned())?;
        }
        tx.commit()
            .map_err(|_| "Could not commit Google Calendar account.".to_owned())?;
    }

    crate::gcal_integration::evict_cached_token(&account_id);
    Ok(email)
}

pub(crate) async fn bounded_bytes(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "read failed")? {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err("response too large");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub(crate) fn random_hex_id() -> Result<String, StoreError> {
    let mut raw = [0u8; 16];
    SystemRandom::new().fill(&mut raw).map_err(|_| StoreError)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

fn sanitize_error_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' '))
        .take(64)
        .collect()
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json as AxumJson, Router as AxumRouter, routing::{get as axum_get, post as axum_post}};

    #[test]
    fn oauth_url_includes_pkce_state_and_exact_scopes() {
        let store = PendingStore::default();
        let auth_url = Url::parse(GOOGLE_AUTH_URL).unwrap();

        let ro_url = store
            .begin("cid-123", "http://127.0.0.1:8787/api/integrations/google/oauth/callback", "Work".into(), false, &auth_url)
            .unwrap();
        let pairs: std::collections::HashMap<_, _> = ro_url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("client_id").map(String::as_str), Some("cid-123"));
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(pairs.get("access_type").map(String::as_str), Some("offline"));
        assert_eq!(pairs.get("prompt").map(String::as_str), Some("consent"));
        assert_eq!(pairs.get("code_challenge_method").map(String::as_str), Some("S256"));
        let ro_scope = pairs.get("scope").unwrap();
        assert!(ro_scope.contains(GOOGLE_SCOPE_CALENDAR_READONLY));
        assert!(ro_scope.contains(GOOGLE_SCOPE_USERINFO_EMAIL));
        assert!(!ro_scope.contains(GOOGLE_SCOPE_CALENDAR_EVENTS));

        let state = pairs.get("state").unwrap().clone();
        let challenge = pairs.get("code_challenge").unwrap().clone();
        let taken = store.take(&state).unwrap().expect("pending attempt");
        let expected_challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, taken.verifier.as_bytes()).as_ref());
        assert_eq!(challenge, expected_challenge);
        assert_eq!(taken.label, "Work");
        assert!(!taken.write);
        // Single-use: cannot replay the same state.
        assert!(store.take(&state).unwrap().is_none());

        // Write scope includes calendar.events + calendar.readonly + userinfo.email.
        let rw_url = store
            .begin("cid-123", "http://127.0.0.1:8787/api/integrations/google/oauth/callback", "".into(), true, &auth_url)
            .unwrap();
        let rw_pairs: std::collections::HashMap<_, _> = rw_url.query_pairs().into_owned().collect();
        let rw_scope = rw_pairs.get("scope").unwrap();
        assert!(rw_scope.contains(GOOGLE_SCOPE_CALENDAR_EVENTS));
        assert!(rw_scope.contains(GOOGLE_SCOPE_CALENDAR_READONLY));
        assert!(rw_scope.contains(GOOGLE_SCOPE_USERINFO_EMAIL));
    }

    #[test]
    fn expired_or_unknown_oauth_state_is_rejected() {
        let store = PendingStore::default();
        let auth_url = Url::parse(GOOGLE_AUTH_URL).unwrap();
        let url = store
            .begin("cid", "http://127.0.0.1:8787/api/integrations/google/oauth/callback", "".into(), false, &auth_url)
            .unwrap();
        let state = url.query_pairs().find(|(k, _)| k == "state").unwrap().1.into_owned();
        assert!(store.take("wrong-state").unwrap().is_none());
        store.attempts.lock().unwrap()[0].until = Instant::now() - Duration::from_secs(1);
        assert!(store.take(&state).unwrap().is_none());
    }

    #[test]
    fn vault_keys_for_gcal_are_reserved_from_bots() {
        assert!(crate::vault::workload::reserved_name(&vault_token_key("0123456789abcdef")));
        assert!(crate::vault::workload::reserved_name("gcal oauth client_secret"));
        assert!(crate::vault::workload::reserved_name("google_oauth_client_secret"));
        assert!(crate::vault::workload::reserved_name("GOOGLE_OAUTH_CLIENT_ID"));
        assert!(crate::vault::workload::reserved_name("Google OAuth Client ID"));
        assert!(crate::vault::workload::reserved_name("Google OAuth Client Secret"));
        assert!(crate::vault::workload::reserved_name("google oauth client"));
    }

    #[test]
    fn credentials_load_from_vault_when_env_unset() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault.put_connector(&history, "google_oauth_client_id", "vault-cid".into()).unwrap();
        vault.put_connector(&history, "google_oauth_client_secret", "vault-csec".into()).unwrap();
        let loaded = load_client_credentials(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(loaded.client_id, "vault-cid");
        assert_eq!(loaded.client_secret, "vault-csec");
        assert_eq!(loaded.source, "vault");

        // Shared "google oauth client" JSON is preferred over legacy pairs (installed, web, flat).
        vault
            .put_connector(
                &history,
                "google oauth client",
                serde_json::json!({
                    "installed": {
                        "client_id": "shared-installed-cid",
                        "client_secret": "shared-installed-csec"
                    }
                })
                .to_string(),
            )
            .unwrap();
        let loaded = load_client_credentials(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(loaded.client_id, "shared-installed-cid");
        assert_eq!(loaded.client_secret, "shared-installed-csec");
        assert_eq!(loaded.source, "vault");

        vault
            .put_connector(
                &history,
                "google oauth client",
                serde_json::json!({
                    "web": {
                        "client_id": "shared-web-cid",
                        "client_secret": "shared-web-csec"
                    }
                })
                .to_string(),
            )
            .unwrap();
        let loaded = load_client_credentials(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(loaded.client_id, "shared-web-cid");
        assert_eq!(loaded.client_secret, "shared-web-csec");

        vault
            .put_connector(
                &history,
                "google oauth client",
                serde_json::json!({
                    "client_id": "shared-flat-cid",
                    "client_secret": "shared-flat-csec"
                })
                .to_string(),
            )
            .unwrap();
        let loaded = load_client_credentials(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(loaded.client_id, "shared-flat-cid");
        assert_eq!(loaded.client_secret, "shared-flat-csec");
    }

    #[tokio::test]
    async fn complete_oauth_flow_persists_account_and_vault_tokens_and_upserts_on_reauth() {
        let app = AxumRouter::new()
            .route(
                "/token",
                axum_post(|| async {
                    AxumJson(serde_json::json!({
                        "scope": oauth_scope_string(true),
                        "access_token": "ya29.mock-access-token",
                        "refresh_token": "1//mock-refresh-token",
                        "expires_in": 3600
                    }))
                }),
            )
            .route(
                "/userinfo",
                axum_get(|| async {
                    AxumJson(serde_json::json!({"email": "Alice@Example.com"}))
                }),
            )
            .route(
                "/calendar/v3/calendars/primary",
                axum_get(|| async {
                    AxumJson(serde_json::json!({
                        "id": "alice@example.com",
                        "summary": "Alice",
                        "timeZone": "Europe/Warsaw"
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        let pending = PendingStore::default();
        let http = Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");
        let endpoints = OAuthEndpoints {
            auth_url: Url::parse(GOOGLE_AUTH_URL).unwrap(),
            token_url: Url::parse(&format!("{base}/token")).unwrap(),
            userinfo_url: Url::parse(&format!("{base}/userinfo")).unwrap(),
            calendar_api_base: Url::parse(&format!("{base}/calendar/v3")).unwrap(),
        };
        let creds = ClientCredentials {
            client_id: "cid".into(),
            client_secret: "csec".into(),
            source: "vault",
        };

        // 1. Initial readonly connect.
        let url1 = pending
            .begin(&creds.client_id, "http://127.0.0.1:8787/api/integrations/google/oauth/callback", "Work".into(), false, &endpoints.auth_url)
            .unwrap();
        let state1 = url1.query_pairs().find(|(k, _)| k == "state").unwrap().1.into_owned();
        let email = complete_oauth_flow(&history, &vault, &pending, &http, &endpoints, &creds, &state1, "auth-code-1")
            .await
            .unwrap();
        assert_eq!(email, "alice@example.com");

        let (id1, scopes1, tz1, label1, key1): (String, String, String, String, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id, scopes, timezone, label, vault_token_key FROM gcal_accounts WHERE email='alice@example.com'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(scopes1, SCOPE_READONLY);
        assert_eq!(tz1, "Europe/Warsaw");
        assert_eq!(label1, "Work");
        let bundle = read_token_bundle(&vault, &history, &key1).unwrap().unwrap();
        assert_eq!(bundle.refresh_token, "1//mock-refresh-token");
        assert_eq!(bundle.access_token.as_deref(), Some("ya29.mock-access-token"));

        // 2. Re-connect with write scope: preserves account ID & label if empty, upgrades scopes.
        let url2 = pending
            .begin(&creds.client_id, "http://127.0.0.1:8787/api/integrations/google/oauth/callback", "".into(), true, &endpoints.auth_url)
            .unwrap();
        let state2 = url2.query_pairs().find(|(k, _)| k == "state").unwrap().1.into_owned();
        complete_oauth_flow(&history, &vault, &pending, &http, &endpoints, &creds, &state2, "auth-code-2")
            .await
            .unwrap();

        let (id2, scopes2, label2): (String, String, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id, scopes, label FROM gcal_accounts WHERE email='alice@example.com'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(id2, id1);
        assert_eq!(scopes2, SCOPE_READ_WRITE);
        assert_eq!(label2, "Work");
    }
}
