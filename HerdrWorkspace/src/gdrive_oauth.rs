//! OAuth2 PKCE flow and Vault-backed token storage for the native Google Drive integration.
//!
//! Mirrors `drive_oauth.rs` (PKCE S256 + CSRF state token + Vault-only secret storage) while
//! supporting multiple connected Google accounts with per-account scopes (`readonly` or
//! `read_write`) and optional default root folder.

use crate::{
    ApiError, Workspace,
    core::Failure,
    history::{History, StoreError, now},
    vault::Vault,
};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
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
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

pub(crate) const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub(crate) const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub(crate) const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
pub(crate) const CALLBACK_PATH: &str = "/api/integrations/google/oauth/callback";
pub(crate) const LEGACY_CALLBACK_PATH: &str = "/api/integrations/gdrive/oauth/callback";

pub(crate) const SCOPE_READONLY: &str =
    "https://www.googleapis.com/auth/drive.readonly https://www.googleapis.com/auth/userinfo.email";
pub(crate) const SCOPE_READ_WRITE: &str =
    "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/userinfo.email";

pub(crate) const VAULT_OAUTH_CLIENT_JSON: &str = "google oauth client";
pub(crate) const VAULT_CLIENT_ID: &str = "google_oauth_client_id";
pub(crate) const VAULT_CLIENT_SECRET: &str = "google_oauth_client_secret";

const FLOW_TTL: Duration = Duration::from_secs(600);
const MAX_PENDING_FLOWS: usize = 32;

pub(crate) use crate::google_oauth_broker::Credentials as OAuthClientCredentials;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct VaultTokenPayload {
    #[serde(flatten)]
    pub issuer: crate::google_oauth_broker::Issuer,
    pub(crate) refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingFlow {
    issuer: crate::google_oauth_broker::Issuer,
    pub(crate) state: String,
    pub(crate) verifier: String,
    pub(crate) label: String,
    pub(crate) write: bool,
    pub(crate) root_folder_id: Option<String>,
    pub(crate) redirect_uri: String,
    pub(crate) until: Instant,
}

#[derive(Default)]
pub(crate) struct FlowStore {
    pending: Mutex<Vec<PendingFlow>>,
}

static FLOWS: OnceLock<FlowStore> = OnceLock::new();

pub(crate) fn global_flows() -> &'static FlowStore {
    FLOWS.get_or_init(FlowStore::default)
}

pub(crate) fn redirect_uri_for_port(port: u16) -> String {
    format!("http://127.0.0.1:{port}{CALLBACK_PATH}")
}

pub(crate) fn vault_token_key(account_id: &str) -> String {
    format!("gdrive token {account_id}")
}

pub(crate) fn valid_credential(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 2048
        && value.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) fn valid_drive_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

pub(crate) fn valid_label(label: &str) -> bool {
    label.len() <= 80 && !label.chars().any(char::is_control)
}

pub(crate) fn scopes_label(write: bool) -> &'static str {
    if write { "read_write" } else { "readonly" }
}

pub(crate) fn oauth_scope_string(write: bool) -> &'static str {
    if write { SCOPE_READ_WRITE } else { SCOPE_READONLY }
}

/// Parses a Google OAuth client JSON string in Google Cloud Console (`installed` or `web`)
/// format or flat `{"client_id": ..., "client_secret": ...}` format.
pub(crate) fn parse_oauth_client_json(raw: &str) -> Option<OAuthClientCredentials> {
    let val: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let obj = val
        .get("installed")
        .or_else(|| val.get("web"))
        .unwrap_or(&val)
        .as_object()?;
    let id = obj.get("client_id")?.as_str()?.trim().to_owned();
    let secret = obj.get("client_secret")?.as_str()?.trim().to_owned();
    if valid_credential(&id) && valid_credential(&secret) {
        Some(OAuthClientCredentials::Custom {
            source: "vault",
            client_id: id,
            client_secret: secret,
        })
    } else {
        None
    }
}

/// Resolves Google OAuth2 client credentials from environment variables, Vault secrets, or
/// `SWARMHUB_DRIVE_CREDENTIALS_FILE` (matching `drive_files.rs`).
pub(crate) fn resolve_credentials(
    history: &History,
    vault: Option<&Vault>,
) -> Result<Option<OAuthClientCredentials>, ApiError> {
    for (id_env, secret_env) in [
        ("SWARMHUB_GOOGLE_OAUTH_CLIENT_ID", "SWARMHUB_GOOGLE_OAUTH_CLIENT_SECRET"),
        ("SWARMHUB_GDRIVE_CLIENT_ID", "SWARMHUB_GDRIVE_CLIENT_SECRET"),
    ] {
        if let (Ok(id), Ok(secret)) = (env::var(id_env), env::var(secret_env)) {
            let id = id.trim().to_owned();
            let secret = secret.trim().to_owned();
            if valid_credential(&id) && valid_credential(&secret) {
                return Ok(Some(OAuthClientCredentials::Custom {
                    source: "env",
                    client_id: id,
                    client_secret: secret,
                }));
            }
        }
    }

    if let Some(vault) = vault {
        if let Some(raw) = vault.lookup(history, VAULT_OAUTH_CLIENT_JSON)? {
            return parse_oauth_client_json(&raw).map(Some)
                .ok_or_else(|| Failure::Input("Invalid Google OAuth client in Vault.").into());
        }
        for (id_key, secret_key) in [
            (VAULT_CLIENT_ID, VAULT_CLIENT_SECRET),
            ("gdrive_oauth_client_id", "gdrive_oauth_client_secret"),
            ("gdrive oauth client_id", "gdrive oauth client_secret"),
        ] {
            let id = vault.lookup(history, id_key)?;
            let secret = vault.lookup(history, secret_key)?;
            if let (Some(id), Some(secret)) = (id, secret) {
                let id = id.trim().to_owned();
                let secret = secret.trim().to_owned();
                if valid_credential(&id) && valid_credential(&secret) {
                    return Ok(Some(OAuthClientCredentials::Custom {
                        source: "vault",
                        client_id: id,
                        client_secret: secret,
                    }));
                }
            }
        }
    }

    crate::gmail_oauth::load_credentials_file(&[
        "SWARMHUB_GDRIVE_CREDENTIALS_FILE", "SWARMHUB_DRIVE_CREDENTIALS_FILE", "SWARMHUB_GOOGLE_CREDENTIALS_FILE",
    ])
}

impl FlowStore {
    pub(crate) fn begin(
        &self,
        creds: &OAuthClientCredentials,
        redirect_uri: String,
        label: String,
        write: bool,
        root_folder_id: Option<String>,
    ) -> Result<Url, ApiError> {
        self.begin_with_hint(creds, redirect_uri, label, write, root_folder_id, None)
    }

    pub(crate) fn begin_with_hint(
        &self,
        creds: &OAuthClientCredentials,
        redirect_uri: String,
        label: String,
        write: bool,
        root_folder_id: Option<String>,
        login_hint: Option<&str>,
    ) -> Result<Url, ApiError> {
        let mut state_bytes = [0u8; 32];
        let mut verifier_bytes = [0u8; 32];
        let random = SystemRandom::new();
        random.fill(&mut state_bytes).map_err(|_| StoreError)?;
        random.fill(&mut verifier_bytes).map_err(|_| StoreError)?;
        let state = URL_SAFE_NO_PAD.encode(state_bytes);
        let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()).as_ref());

        let url = creds.authorize_with_hint(
            AUTH_URL,
            &redirect_uri,
            &state,
            &challenge,
            oauth_scope_string(write),
            login_hint,
        )?;

        let mut pending = self.pending.lock().map_err(|_| StoreError)?;
        let now_instant = Instant::now();
        pending.retain(|flow| flow.until > now_instant);
        if pending.len() >= MAX_PENDING_FLOWS {
            pending.remove(0);
        }
        pending.push(PendingFlow {
            issuer: creds.issuer(),
            state,
            verifier,
            label,
            write,
            root_folder_id,
            redirect_uri,
            until: now_instant + FLOW_TTL,
        });
        Ok(url)
    }

    pub(crate) fn take_if(
        &self,
        candidate_state: &str,
        allow: impl FnOnce(&PendingFlow) -> bool,
    ) -> Result<crate::PendingTake<PendingFlow>, ApiError> {
        let mut pending = self.pending.lock().map_err(|_| StoreError)?;
        let now_instant = Instant::now();
        pending.retain(|flow| flow.until > now_instant);
        let Some(index) = pending
            .iter()
            .position(|flow| crate::token_matches(candidate_state, &flow.state))
        else {
            return Ok(crate::PendingTake::NotFound);
        };
        if !allow(&pending[index]) {
            return Ok(crate::PendingTake::Rejected);
        }
        Ok(crate::PendingTake::Taken(pending.remove(index)))
    }

    #[cfg(test)]
    pub(crate) fn take(&self, candidate_state: &str) -> Result<Option<PendingFlow>, ApiError> {
        match self.take_if(candidate_state, |_| true)? {
            crate::PendingTake::Taken(flow) => Ok(Some(flow)),
            crate::PendingTake::Rejected | crate::PendingTake::NotFound => Ok(None),
        }
    }
}

pub(crate) fn parse_vault_token(raw: &str) -> Option<VaultTokenPayload> {
    if let Ok(payload) = serde_json::from_str::<VaultTokenPayload>(raw) {
        if valid_credential(&payload.refresh_token) {
            return Some(payload);
        }
    }
    if valid_credential(raw) {
        return Some(VaultTokenPayload {
            issuer: Default::default(),
            refresh_token: raw.to_owned(),
            access_token: None,
            expires_at_ms: None,
        });
    }
    None
}

pub(crate) fn store_vault_token(
    vault: &Vault,
    history: &History,
    vault_key: &str,
    payload: &VaultTokenPayload,
) -> Result<(), ApiError> {
    let encoded = serde_json::to_string(payload).map_err(|_| StoreError)?;
    vault.put_connector(history, vault_key, encoded)
}

pub(crate) fn load_vault_token(
    vault: &Vault,
    history: &History,
    vault_key: &str,
) -> Result<Option<VaultTokenPayload>, ApiError> {
    let Some(raw) = vault.lookup(history, vault_key)? else {
        return Ok(None);
    };
    Ok(parse_vault_token(&raw))
}

pub(crate) async fn bounded_response_bytes(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<(Vec<u8>, bool), String> {
    let mut out = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Google Drive returned an incomplete response.".to_owned())?
    {
        if out.len() + chunk.len() > limit {
            let take = limit.saturating_sub(out.len());
            out.extend_from_slice(&chunk[..take]);
            truncated = true;
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Ok((out, truncated))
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

pub(crate) fn http_client(https_only: bool) -> Result<Client, ApiError> {
    Client::builder()
        .https_only(https_only)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|_| ApiError::ConnectedFiles("Could not initialize Google Drive HTTP client."))
}

pub(crate) async fn complete_exchange(
    history: &History,
    vault: &Vault,
    creds: &OAuthClientCredentials,
    flow: PendingFlow,
    code: &str,
    client: &Client,
    token_url: &Url,
    userinfo_url: &Url,
) -> Result<(String, String), String> {
    if !valid_credential(code) {
        return Err("Google returned an invalid authorization code.".into());
    }
    let resp = creds.exchange(client, token_url.as_str(), &flow.issuer,
        &flow.redirect_uri, code, &flow.verifier)?
        .send()
        .await
        .map_err(|_| "Could not reach Google OAuth token endpoint.".to_owned())?;
    if !resp.status().is_success() {
        return Err(format!(
            "Google rejected the OAuth token exchange (HTTP {}).",
            resp.status().as_u16()
        ));
    }
    let (body, truncated) = bounded_response_bytes(resp, 32 * 1024).await?;
    if truncated {
        return Err("Google OAuth token response was unexpectedly large.".into());
    }
    let token: TokenExchangeResponse = serde_json::from_slice(&body)
        .map_err(|_| "Could not decode Google OAuth token response.".to_owned())?;
    crate::google_scopes::Grant::Drive { write: flow.write }.validate(token.scope.as_deref())?;
    if !valid_credential(&token.access_token) {
        return Err("Google returned an invalid access token.".into());
    }

    let info_resp = client
        .get(userinfo_url.clone())
        .bearer_auth(&token.access_token)
        .send()
        .await
        .map_err(|_| "Could not fetch Google account email.".to_owned())?;
    if !info_resp.status().is_success() {
        return Err(format!(
            "Could not read Google account profile (HTTP {}).",
            info_resp.status().as_u16()
        ));
    }
    let (info_body, info_truncated) = bounded_response_bytes(info_resp, 16 * 1024).await?;
    if info_truncated {
        return Err("Google userinfo response was unexpectedly large.".into());
    }
    let info: UserInfoResponse = serde_json::from_slice(&info_body)
        .map_err(|_| "Could not decode Google account email.".to_owned())?;
    let email = info.email.trim().to_ascii_lowercase();
    if email.is_empty() || email.len() > 254 || !email.contains('@') {
        return Err("Google did not return a valid account email.".into());
    }

    let ts = now();
    let scopes = scopes_label(flow.write);
    let expires_at_ms = token
        .expires_in
        .map(|secs| ts + (secs.saturating_sub(60).min(3600) as i64) * 1000);

    // Check whether an account with this email already exists so we preserve its ID and grants.
    let existing: Option<(String, String)> = {
        let db = history
            .db()
            .map_err(|_| "Could not open workspace database.".to_owned())?;
        db.query_row(
            "SELECT id, vault_token_key FROM gdrive_accounts WHERE lower(email) = lower(?1)",
            [&email],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| "Could not query existing Google Drive accounts.".to_owned())?
    };

    let (account_id, token_key, is_existing) = match existing {
        Some((id, key)) => (id, key, true),
        None => {
            let mut raw = [0u8; 16];
            SystemRandom::new()
                .fill(&mut raw)
                .map_err(|_| "Could not generate account ID.".to_owned())?;
            let id = hex_lower(&raw);
            let key = vault_token_key(&id);
            (id, key, false)
        }
    };

    let refresh_token = match token.refresh_token.filter(|t| valid_credential(t)) {
        Some(rt) => rt,
        None if is_existing => load_vault_token(vault, history, &token_key)
            .map_err(|_| "Could not read existing Google Drive token from Vault.".to_owned())?
            .filter(|b| b.issuer == creds.issuer())
            .map(|existing_tok| existing_tok.refresh_token)
            .ok_or_else(|| {
                "Google did not return a refresh token. Revoke app access in your Google Account and reconnect."
                    .to_owned()
            })?,
        None => {
            return Err(
                "Google did not return a refresh token. Ensure consent prompt was approved."
                    .into(),
            );
        }
    };

    let payload = VaultTokenPayload {
        issuer: creds.issuer(),
        refresh_token,
        access_token: Some(token.access_token),
        expires_at_ms,
    };
    store_vault_token(vault, history, &token_key, &payload)
        .map_err(|_| "Could not store Google Drive token in Vault.".to_owned())?;

    {
        let mut db = history
            .db()
            .map_err(|_| "Could not open workspace database.".to_owned())?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "Could not begin workspace database transaction.".to_owned())?;
        if is_existing {
            if flow.label.is_empty() {
                tx.execute(
                    "UPDATE gdrive_accounts
                     SET scopes = ?2, root_folder_id = COALESCE(?3, root_folder_id), enabled = 1,
                         last_sync_ms = ?4, last_error = NULL, updated_ms = ?4
                     WHERE id = ?1",
                    params![account_id, scopes, flow.root_folder_id, ts],
                )
                .map_err(|_| "Could not update Google Drive account.".to_owned())?;
            } else {
                tx.execute(
                    "UPDATE gdrive_accounts
                     SET label = ?2, scopes = ?3, root_folder_id = COALESCE(?4, root_folder_id), enabled = 1,
                         last_sync_ms = ?5, last_error = NULL, updated_ms = ?5
                     WHERE id = ?1",
                    params![account_id, flow.label, scopes, flow.root_folder_id, ts],
                )
                .map_err(|_| "Could not update Google Drive account.".to_owned())?;
            }
        } else {
            tx.execute(
                "INSERT INTO gdrive_accounts
                 (id, email, label, scopes, root_folder_id, enabled, vault_token_key, last_sync_ms, last_error, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, NULL, ?7, ?7)",
                params![
                    account_id,
                    email,
                    flow.label,
                    scopes,
                    flow.root_folder_id,
                    token_key,
                    ts
                ],
            )
            .map_err(|_| "Could not save Google Drive account.".to_owned())?;
        }
        tx.commit()
            .map_err(|_| "Could not commit Google Drive account.".to_owned())?;
    }

    crate::gdrive_integration::evict_cached_token(&account_id);
    Ok((account_id, email))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn html_escape(input: &str) -> String {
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

#[derive(Deserialize)]
struct StartQuery {
    callback_port: Option<std::num::NonZeroU16>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    write: Option<String>,
    #[serde(default)]
    root_folder_id: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    login_hint: Option<String>,
}

#[derive(Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/integrations/gdrive/oauth/start", get(oauth_start))
        .route(LEGACY_CALLBACK_PATH, get(oauth_callback))
}

fn parse_write_flag(raw: Option<&str>) -> Result<bool, ApiError> {
    match raw.map(str::trim) {
        None | Some("") | Some("0") | Some("false") => Ok(false),
        Some("1") | Some("true") => Ok(true),
        _ => Err(Failure::Input("Query parameter `write` must be 0 or 1.").into()),
    }
}

async fn oauth_start(
    State(w): State<Workspace>,
    Query(query): Query<StartQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let vault = w.vault.as_ref().ok_or(ApiError::Conflict(
        "Configure the SwarmHub Vault before connecting Google Drive.",
    ))?;
    // Verify Vault is unlocked before redirecting user to Google consent.
    let creds = resolve_credentials(&w.history, Some(vault))?.ok_or(Failure::Input(
        "Google OAuth client credentials are not configured. Save `google oauth client` (Google Cloud Console OAuth JSON) in Vault (or `google_oauth_client_id` / `google_oauth_client_secret`, or set SWARMHUB_GOOGLE_OAUTH_CLIENT_ID / SWARMHUB_GOOGLE_OAUTH_CLIENT_SECRET).",
    ))?;

    let existing_account: Option<(String, String)> = match query.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(account_id) => w.history.db()?.query_row(
            "SELECT email, scopes FROM gdrive_accounts WHERE id = ?1",
            [account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(StoreError::from)?,
        None => None,
    };

    let label = query.label.unwrap_or_default().trim().to_owned();
    if !valid_label(&label) {
        return Err(Failure::Input("Account label must be at most 80 characters with no control characters.").into());
    }
    let write = match query.write.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => parse_write_flag(Some(raw))?,
        None => existing_account.as_ref().is_some_and(|(_, scopes)| scopes == "read_write"),
    };
    let root_folder_id = match query.root_folder_id.map(|s| s.trim().to_owned()) {
        None => None,
        Some(s) if s.is_empty() => None,
        Some(s) if valid_drive_id(&s) => Some(s),
        Some(_) => {
            return Err(Failure::Input("`root_folder_id` must be a valid Google Drive folder ID.").into());
        }
    };
    let login_hint = query
        .login_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| existing_account.as_ref().map(|(email, _)| email.as_str()));

    let port = query.callback_port.map_or(w.port, |port| port.get());
    let redirect_uri = redirect_uri_for_port(port);
    let url = global_flows().begin_with_hint(
        &creds,
        redirect_uri.clone(),
        label,
        write,
        root_folder_id,
        login_hint,
    )?;

    Ok(Json(serde_json::json!({
        "url": url.as_str(),
        "redirect_uri": redirect_uri,
        "scopes": scopes_label(write),
    })))
}

#[cfg(test)]
pub(crate) fn take_pending(state: &str) -> Result<Option<PendingFlow>, ApiError> {
    global_flows().take(state)
}

pub(crate) fn take_pending_if(
    state: &str,
    allow: impl FnOnce(&PendingFlow) -> bool,
) -> Result<crate::PendingTake<PendingFlow>, ApiError> {
    global_flows().take_if(state, allow)
}

pub(crate) async fn finish_oauth_callback(
    w: Workspace,
    flow: PendingFlow,
    code: Option<&str>,
    error: Option<&str>,
) -> Response {
    let outcome: Result<String, String> = async {
        if let Some(err) = error.filter(|e| !e.trim().is_empty()) {
            return Err(format!("Google authorization was not completed: {err}."));
        }
        let code = code
            .filter(|c| !c.is_empty())
            .ok_or_else(|| "Missing OAuth authorization code.".to_owned())?;
        let vault = w
            .vault
            .as_ref()
            .ok_or_else(|| "SwarmHub Vault is not configured.".to_owned())?;
        let creds = resolve_credentials(&w.history, Some(vault))
            .map_err(|_| "Could not read Google OAuth client credentials from Vault.".to_owned())?
            .ok_or_else(|| "Google OAuth client credentials are not configured.".to_owned())?;
        let client = http_client(true)
            .map_err(|_| "Could not initialize HTTP client.".to_owned())?;
        let token_url = Url::parse(TOKEN_URL).expect("fixed token URL");
        let userinfo_url = Url::parse(USERINFO_URL).expect("fixed userinfo URL");
        let (_id, email) = complete_exchange(
            &w.history,
            vault,
            &creds,
            flow,
            code,
            &client,
            &token_url,
            &userinfo_url,
        )
        .await?;
        Ok(email)
    }
    .await;

    render_callback_response(outcome)
}

async fn oauth_callback(
    State(w): State<Workspace>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    if let Some(err) = query.error.as_deref().filter(|e| !e.trim().is_empty()) {
        return render_callback_response(Err(format!(
            "Google authorization was not completed: {err}."
        )));
    }
    let Some(state) = query.state.as_deref().filter(|s| !s.is_empty()) else {
        return render_callback_response(Err("Missing OAuth state parameter.".to_owned()));
    };
    let flow = match take_pending_if(state, |flow| {
        crate::callback_host_matches_redirect(&headers, w.port, &flow.redirect_uri)
    }) {
        Ok(crate::PendingTake::Taken(flow)) => flow,
        Ok(crate::PendingTake::Rejected) => return StatusCode::FORBIDDEN.into_response(),
        Ok(crate::PendingTake::NotFound) => {
            return render_callback_response(Err(
                "This Google Drive sign-in link has expired or was already used. Start again from SwarmHub."
                    .to_owned(),
            ));
        }
        Err(_) => {
            return render_callback_response(Err("Could not validate OAuth state.".to_owned()));
        }
    };
    finish_oauth_callback(w, flow, query.code.as_deref(), query.error.as_deref()).await
}

fn render_callback_response(outcome: Result<String, String>) -> Response {
    let (status, html) = match outcome {
        Ok(email) => (
            StatusCode::OK,
            format!(
                "<!doctype html><meta charset=utf-8><title>Google Drive connected</title>\
                 <style>body{{font-family:-apple-system,BlinkMacSystemFont,sans-serif;max-width:520px;margin:64px auto;padding:0 20px;color:#1d1d1f}}h1{{font-size:22px}}p{{color:#515154;line-height:1.5}}</style>\
                 <h1>Google Drive connected</h1>\
                 <p>Connected <strong>{}</strong> to SwarmHub. You can close this tab and return to SwarmHub Integrations.</p>",
                html_escape(&email)
            ),
        ),
        Err(message) => (
            StatusCode::OK,
            format!(
                "<!doctype html><meta charset=utf-8><title>Google Drive connection incomplete</title>\
                 <style>body{{font-family:-apple-system,BlinkMacSystemFont,sans-serif;max-width:520px;margin:64px auto;padding:0 20px;color:#1d1d1f}}h1{{font-size:22px}}p{{color:#515154;line-height:1.5}}</style>\
                 <h1>Google Drive connection incomplete</h1>\
                 <p>{}</p><p>Return to SwarmHub and try connecting again.</p>",
                html_escape(&message)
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Form, routing::post};
    use std::collections::HashMap;

    #[test]
    fn pkce_url_and_state_validation_enforce_scopes_expiry_and_single_use() {
        let store = FlowStore::default();

        // Readonly flow
        let ro_url = store
            .begin(
                &OAuthClientCredentials::fixture("client-123"),
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback".into(),
                "Work".into(),
                false,
                Some("folder_abc".into()),
            )
            .unwrap();
        let params: HashMap<String, String> = ro_url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(params.get("client_id").map(String::as_str), Some("client-123"));
        assert_eq!(params.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(params.get("access_type").map(String::as_str), Some("offline"));
        assert_eq!(params.get("code_challenge_method").map(String::as_str), Some("S256"));
        assert_eq!(params.get("scope").map(String::as_str), Some(SCOPE_READONLY));
        let state = params.get("state").unwrap().clone();
        let challenge = params.get("code_challenge").unwrap().clone();

        // Wrong state rejected
        assert!(store.take("wrong-state").unwrap().is_none());

        // Valid state consumed once, verifier matches S256 challenge
        let flow = store.take(&state).unwrap().expect("expected pending flow");
        let recomputed =
            URL_SAFE_NO_PAD.encode(digest(&SHA256, flow.verifier.as_bytes()).as_ref());
        assert_eq!(recomputed, challenge);
        assert_eq!(flow.label, "Work");
        assert!(!flow.write);
        assert_eq!(flow.root_folder_id.as_deref(), Some("folder_abc"));

        // Replay rejected
        assert!(store.take(&state).unwrap().is_none());

        // Write flow + expiry
        let rw_url = store
            .begin(
                &OAuthClientCredentials::fixture("client-123"),
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback".into(),
                "".into(),
                true,
                None,
            )
            .unwrap();
        let rw_params: HashMap<String, String> = rw_url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(rw_params.get("scope").map(String::as_str), Some(SCOPE_READ_WRITE));
        let rw_state = rw_params.get("state").unwrap().clone();

        // Expire it manually
        store.pending.lock().unwrap()[0].until = Instant::now() - Duration::from_secs(1);
        assert!(store.take(&rw_state).unwrap().is_none());
    }

    #[tokio::test]
    async fn oauth_exchange_stores_tokens_only_in_vault_and_upserts_account() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        let mock_app = Router::new()
            .route(
                "/token",
                post(|Form(form): Form<HashMap<String, String>>| async move {
                    assert_eq!(form.get("grant_type").map(String::as_str), Some("authorization_code"));
                    if form.get("code").is_some_and(|code| code == "partial") {
                        return Json(serde_json::json!({
                            "access_token": "partial",
                            "refresh_token": "cannot-use",
                            "scope": SCOPE_READONLY
                        }));
                    }
                    assert_eq!(form.get("code").map(String::as_str), Some("auth-code-1"));
                    assert!(form.get("code_verifier").is_some_and(|v| !v.is_empty()));
                    Json(serde_json::json!({
                        "scope": format!("{SCOPE_READ_WRITE} {SCOPE_READONLY}"),
                        "access_token": "ya29.mock-access",
                        "refresh_token": "1//mock-refresh",
                        "expires_in": 3600
                    }))
                }),
            )
            .route(
                "/userinfo",
                get(|| async {
                    Json(serde_json::json!({
                        "email": "Alice@Example.com"
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let store = FlowStore::default();
        let url = store
            .begin(
                &OAuthClientCredentials::fixture("cid"),
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback".into(),
                "Work Drive".into(),
                true,
                Some("root123".into()),
            )
            .unwrap();
        let state = url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let flow = store.take(&state).unwrap().unwrap();
        let creds = OAuthClientCredentials::Custom {
            source: "vault",
            client_id: "cid".into(),
            client_secret: "csecret".into(),
        };
        let client = http_client(false).unwrap();
        let token_url = Url::parse(&format!("http://{addr}/token")).unwrap();
        let userinfo_url = Url::parse(&format!("http://{addr}/userinfo")).unwrap();

        let err = complete_exchange(
            &history, &vault, &creds, flow.clone(), "partial", &client, &token_url, &userinfo_url,
        ).await.unwrap_err();
        assert!(err.contains("permissions"));
        let count: i64 = history.db().unwrap()
            .query_row("SELECT COUNT(*) FROM gdrive_accounts", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);

        let (account_id, email) = complete_exchange(
            &history,
            &vault,
            &creds,
            flow.clone(),
            "auth-code-1",
            &client,
            &token_url,
            &userinfo_url,
        )
        .await
        .unwrap();

        assert_eq!(email, "alice@example.com");
        // Verify token is in Vault under a bot-reserved key and NOT in gdrive_accounts plaintext.
        let token_key = vault_token_key(&account_id);
        assert!(crate::vault::workload::reserved_name(&token_key));
        let stored = load_vault_token(&vault, &history, &token_key)
            .unwrap()
            .unwrap();
        assert_eq!(stored.refresh_token, "1//mock-refresh");
        assert_eq!(stored.access_token.as_deref(), Some("ya29.mock-access"));

        let db = history.db().unwrap();
        let (db_email, db_label, db_scopes, db_root): (String, String, String, Option<String>) = db
            .query_row(
                "SELECT email, label, scopes, root_folder_id FROM gdrive_accounts WHERE id = ?1",
                [&account_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(db_email, "alice@example.com");
        assert_eq!(db_label, "Work Drive");
        assert_eq!(db_scopes, "read_write");
        assert_eq!(db_root.as_deref(), Some("root123"));

        // The default Connect flow supplies neither label nor folder. Keep the
        // existing settings and bot grant, but do not inherit write access.
        db.execute("UPDATE gdrive_accounts SET last_error = 'expired' WHERE id = ?1", [&account_id]).unwrap();
        db.execute(
            "INSERT INTO gdrive_bot_grants (account_id, bot_name, access, updated_ms)
             VALUES (?1, 'Reader', 'read', 1)",
            [&account_id],
        ).unwrap();
        drop(db);
        let mut repair = flow;
        repair.write = false;
        repair.label.clear();
        repair.root_folder_id = None;
        let (repaired_id, _) = complete_exchange(
            &history, &vault, &creds, repair, "auth-code-1", &client, &token_url, &userinfo_url,
        ).await.unwrap();
        assert_eq!(repaired_id, account_id);
        let repaired: bool = history.db().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM gdrive_accounts a
             JOIN gdrive_bot_grants g ON g.account_id = a.id
             WHERE a.id = ?1 AND a.last_error IS NULL AND a.scopes = 'readonly'
               AND a.root_folder_id = 'root123' AND a.label = 'Work Drive'
               AND g.bot_name = 'Reader' AND g.access = 'read')",
            [&account_id], |row| row.get(0),
        ).unwrap();
        assert!(repaired);

        server.abort();
    }

    #[test]
    fn vault_oauth_keys_are_reserved_from_bots() {
        for key in [
            "gdrive_oauth_client_id",
            "gdrive_oauth_client_secret",
            "GDRIVE_OAUTH_CLIENT_ID",
            "google oauth client",
            "GOOGLE OAUTH client",
            "google_oauth_client_id",
            "google_oauth_client_secret",
            "gdrive oauth client_id",
            "gdrive token acc_123",
        ] {
            assert!(
                crate::vault::workload::reserved_name(key),
                "expected `{key}` to be reserved from bot access"
            );
        }
        assert!(!crate::vault::workload::reserved_name("my_api_key"));
    }

    #[test]
    fn resolve_credentials_prefers_shared_google_oauth_client_json() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        // Fallback pair works when shared JSON is absent.
        vault
            .put_connector(&history, "gdrive_oauth_client_id", "fallback-id".into())
            .unwrap();
        vault
            .put_connector(&history, "gdrive_oauth_client_secret", "fallback-secret".into())
            .unwrap();
        let creds = resolve_credentials(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(creds.id(), "fallback-id");
        assert_eq!(creds.secret(), "fallback-secret");

        // Shared "google oauth client" takes precedence (installed format).
        vault
            .put_connector(
                &history,
                VAULT_OAUTH_CLIENT_JSON,
                r#"{"installed":{"client_id":"installed-id","client_secret":"installed-secret","redirect_uris":["http://localhost"]}}"#.into(),
            )
            .unwrap();
        let creds = resolve_credentials(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(creds.id(), "installed-id");
        assert_eq!(creds.secret(), "installed-secret");

        // Also supports web format and flat format.
        vault
            .put_connector(
                &history,
                VAULT_OAUTH_CLIENT_JSON,
                r#"{"web":{"client_id":"web-id","client_secret":"web-secret"}}"#.into(),
            )
            .unwrap();
        let creds = resolve_credentials(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(creds.id(), "web-id");
        assert_eq!(creds.secret(), "web-secret");

        vault
            .put_connector(
                &history,
                VAULT_OAUTH_CLIENT_JSON,
                r#"{"client_id":"flat-id","client_secret":"flat-secret"}"#.into(),
            )
            .unwrap();
        let creds = resolve_credentials(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(creds.id(), "flat-id");
        assert_eq!(creds.secret(), "flat-secret");
    }
}
