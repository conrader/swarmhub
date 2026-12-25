//! Native Gmail OAuth2 PKCE + Vault credential management.
//!
//! Mirrors `drive_oauth.rs`: uses 32-byte CSPRNG `state` + S256 PKCE `code_verifier`, stores
//! OAuth client credentials and per-account refresh/access tokens exclusively in SwarmHub Vault
//! under reserved `gmail ...` names (never readable by bots).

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
    response::{IntoResponse, Redirect, Response},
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
    collections::HashMap,
    env,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

pub(crate) const OAUTH_CLIENT_VAULT_KEY: &str = "google oauth client";
const OAUTH_CLIENT_VAULT_ALIAS: &str = "gmail oauth client";
const CREDENTIALS_FILE_ENV: &str = "SWARMHUB_GMAIL_CREDENTIALS_FILE";
pub(crate) const CALLBACK_PATH: &str = "/api/integrations/google/oauth/callback";
pub(crate) const LEGACY_CALLBACK_PATH: &str = "/api/integrations/gmail/oauth/callback";
pub(crate) const CONNECTED_PATH: &str = "/gmail/oauth/connected";
pub(crate) const INCOMPLETE_PATH: &str = "/gmail/oauth/incomplete";
pub(crate) const SCOPE_READONLY: &str = "readonly";
pub(crate) const SCOPE_READ_SEND: &str = "read_send";
pub(crate) const SCOPE_READ_SEND_COMPOSE: &str = "read_send_compose";

const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
const GMAIL_PROFILE_URL: &str = "https://gmail.googleapis.com/gmail/v1/users/me/profile";

const SCOPE_GMAIL_READONLY: &str = "https://www.googleapis.com/auth/gmail.readonly";
const SCOPE_GMAIL_SEND: &str = "https://www.googleapis.com/auth/gmail.send";
const SCOPE_GMAIL_COMPOSE: &str = "https://www.googleapis.com/auth/gmail.compose";
const SCOPE_USERINFO_EMAIL: &str = "https://www.googleapis.com/auth/userinfo.email";

const PENDING_TTL: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 32;
const TOKEN_REFRESH_SKEW_MS: i64 = 60_000;
const VAULT_BUNDLE_LIMIT: usize = 3800;

pub(crate) use crate::google_oauth_broker::Credentials as ClientConfig;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TokenBundle {
    #[serde(flatten)]
    pub issuer: crate::google_oauth_broker::Issuer,
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default)]
    pub expires_at_ms: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct OAuthEndpoints {
    pub auth_url: String,
    pub token_url: String,
    pub profile_url: String,
    pub userinfo_url: String,
    pub https_only: bool,
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            auth_url: GOOGLE_AUTH_URL.to_owned(),
            token_url: GOOGLE_TOKEN_URL.to_owned(),
            profile_url: GMAIL_PROFILE_URL.to_owned(),
            userinfo_url: GOOGLE_USERINFO_URL.to_owned(),
            https_only: true,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PendingAuth {
    issuer: crate::google_oauth_broker::Issuer,
    pub workspace_path: PathBuf,
    pub state: String,
    pub verifier: String,
    pub label: String,
    pub send: bool,
    pub redirect_uri: String,
    pub until: Instant,
}

#[derive(Default)]
pub(crate) struct PendingStore {
    entries: Mutex<HashMap<String, PendingAuth>>,
}

impl PendingStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn begin(
        &self,
        workspace_path: &Path,
        config: &ClientConfig,
        redirect_uri: &str,
        label: &str,
        send: bool,
        auth_base: &str,
    ) -> Result<(Url, String), ApiError> {
        self.begin_with_hint(workspace_path, config, redirect_uri, label, send, auth_base, None)
    }

    pub(crate) fn begin_with_hint(
        &self,
        workspace_path: &Path,
        config: &ClientConfig,
        redirect_uri: &str,
        label: &str,
        send: bool,
        auth_base: &str,
        login_hint: Option<&str>,
    ) -> Result<(Url, String), ApiError> {
        let label = sanitize_label(label)?;
        let state = random_token_32()?;
        let verifier = random_token_32()?;
        let challenge = pkce_challenge(&verifier);

        let mut map = self.entries.lock().map_err(|_| StoreError)?;
        let now_instant = Instant::now();
        map.retain(|_, item| item.until > now_instant);
        if map.len() >= MAX_PENDING {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, item)| item.until)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(
            state.clone(),
            PendingAuth {
                issuer: config.issuer(),
                workspace_path: workspace_path.to_path_buf(),
                state: state.clone(),
                verifier,
                label,
                send,
                redirect_uri: redirect_uri.to_owned(),
                until: now_instant + PENDING_TTL,
            },
        );
        drop(map);

        let url = config.authorize_with_hint(
            auth_base,
            redirect_uri,
            &state,
            &challenge,
            &scope_string(send),
            login_hint,
        )?;
        Ok((url, state))
    }

    pub(crate) fn take_if(
        &self,
        workspace_path: &Path,
        candidate_state: &str,
        allow: impl FnOnce(&PendingAuth) -> bool,
    ) -> Result<crate::PendingTake<PendingAuth>, ApiError> {
        if candidate_state.is_empty() || candidate_state.len() > 256 {
            return Ok(crate::PendingTake::NotFound);
        }
        let mut map = self.entries.lock().map_err(|_| StoreError)?;
        let now_instant = Instant::now();
        map.retain(|_, item| item.until > now_instant);
        let Some(matched_key) = map
            .iter()
            .find(|(_, item)| {
                item.workspace_path == workspace_path
                    && crate::token_matches(candidate_state, &item.state)
            })
            .map(|(k, _)| k.clone())
        else {
            return Ok(crate::PendingTake::NotFound);
        };
        if !allow(&map[&matched_key]) {
            return Ok(crate::PendingTake::Rejected);
        }
        Ok(match map.remove(&matched_key) {
            Some(item) => crate::PendingTake::Taken(item),
            None => crate::PendingTake::NotFound,
        })
    }

    #[cfg(test)]
    pub(crate) fn expire(&self, state: &str) {
        self.entries.lock().unwrap().get_mut(state).unwrap().until =
            Instant::now() - Duration::from_secs(1);
    }

    pub(crate) fn take(&self, workspace_path: &Path, candidate_state: &str) -> Result<Option<PendingAuth>, ApiError> {
        match self.take_if(workspace_path, candidate_state, |_| true)? {
            crate::PendingTake::Taken(item) => Ok(Some(item)),
            crate::PendingTake::Rejected | crate::PendingTake::NotFound => Ok(None),
        }
    }
}

pub(crate) fn global_pending() -> &'static PendingStore {
    static PENDING: OnceLock<PendingStore> = OnceLock::new();
    PENDING.get_or_init(PendingStore::new)
}

pub(crate) fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()).as_ref())
}

fn random_token_32() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| StoreError)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn random_hex_16() -> Result<String, ApiError> {
    let mut bytes = [0u8; 16];
    SystemRandom::new().fill(&mut bytes).map_err(|_| StoreError)?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

pub(crate) fn scope_string(send: bool) -> String {
    scope_string_for(send, send)
}

pub(crate) fn scope_string_for(send: bool, compose: bool) -> String {
    let mut parts = vec![SCOPE_GMAIL_READONLY, SCOPE_USERINFO_EMAIL];
    if send {
        parts.push(SCOPE_GMAIL_SEND);
    }
    if compose {
        parts.push(SCOPE_GMAIL_COMPOSE);
    }
    parts.join(" ")
}

pub(crate) fn scopes_allow_send(scopes: &str) -> bool {
    scopes == SCOPE_READ_SEND
        || scopes == SCOPE_READ_SEND_COMPOSE
        || scopes.split(|c: char| c.is_whitespace() || c == ',').any(|part| {
            part == "send"
                || part == SCOPE_READ_SEND
                || part == SCOPE_READ_SEND_COMPOSE
                || part == SCOPE_GMAIL_SEND
        })
}

pub(crate) fn scopes_allow_draft(scopes: &str) -> bool {
    scopes == SCOPE_READ_SEND_COMPOSE
        || scopes.split(|c: char| c.is_whitespace() || c == ',').any(|part| {
            part == "compose" || part == SCOPE_READ_SEND_COMPOSE || part == SCOPE_GMAIL_COMPOSE
        })
}

pub(crate) fn sanitize_label(label: &str) -> Result<String, ApiError> {
    let trimmed = label.trim();
    if trimmed.len() > 80 || trimmed.chars().any(crate::email_drafts::control) {
        return Err(Failure::Input("Use a plain label up to 80 bytes without control characters.").into());
    }
    Ok(trimmed.to_owned())
}

fn valid_credential(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[derive(Deserialize)]
struct RawClientInner {
    client_id: String,
    client_secret: String,
}

#[derive(Deserialize)]
struct RawClientDoc {
    client_id: Option<String>,
    client_secret: Option<String>,
    installed: Option<RawClientInner>,
    web: Option<RawClientInner>,
}

pub(crate) fn parse_client_config(raw: &str) -> Result<ClientConfig, ApiError> {
    let doc: RawClientDoc = serde_json::from_str(raw.trim()).map_err(|_| {
        Failure::Input(
            "Invalid Google OAuth client credentials JSON. Store {\"client_id\":\"...\",\"client_secret\":\"...\"} (or Google Cloud Console OAuth JSON) in Vault under \"google oauth client\".",
        )
    })?;
    let (client_id, client_secret) = if let (Some(id), Some(secret)) = (doc.client_id, doc.client_secret) {
        (id, secret)
    } else if let Some(inner) = doc.installed.or(doc.web) {
        (inner.client_id, inner.client_secret)
    } else {
        return Err(Failure::Input(
            "Gmail OAuth client credentials must contain client_id and client_secret.",
        )
        .into());
    };
    let client_id = client_id.trim().to_owned();
    let client_secret = client_secret.trim().to_owned();
    if !valid_credential(&client_id) || !valid_credential(&client_secret) {
        return Err(Failure::Input(
            "Google OAuth client_id and client_secret must be non-empty strings without whitespace.",
        )
        .into());
    }
    Ok(ClientConfig::Custom {
        source: "vault",
        client_id,
        client_secret,
    })
}

pub(crate) fn load_client_config(
    history: &History,
    vault: Option<&Vault>,
) -> Result<Option<ClientConfig>, ApiError> {
    if let Some(vault) = vault {
        for key in [OAUTH_CLIENT_VAULT_KEY, OAUTH_CLIENT_VAULT_ALIAS] {
            if let Some(raw) = vault.lookup(history, key)? {
                return parse_client_config(&raw).map(Some);
            }
        }
    }
    load_credentials_file(&[CREDENTIALS_FILE_ENV, "SWARMHUB_GOOGLE_CREDENTIALS_FILE"])
}

pub(crate) fn load_credentials_file(names: &[&str]) -> Result<Option<ClientConfig>, ApiError> {
    for name in names {
        let Some(path) = env::var_os(name).filter(|p| !p.is_empty()) else { continue };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| Failure::Input("Could not open the Google OAuth credentials file."))?;
        let meta = file.metadata().map_err(|_| StoreError)?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
            return Err(Failure::Input(
                "Use an owner-only regular file (0600) for Google OAuth credentials.",
            )
            .into());
        }
        let mut data = String::new();
        file.take(16_385)
            .read_to_string(&mut data)
            .map_err(|_| Failure::Input("Google OAuth credentials file must be valid UTF-8."))?;
        if data.len() > 16_384 {
            return Err(Failure::Input("Google OAuth credentials file is too large.").into());
        }
        let mut creds = parse_client_config(&data)?;
        if let ClientConfig::Custom { source, .. } = &mut creds {
            *source = "file";
        }
        return Ok(Some(creds));
    }
    crate::google_oauth_broker::fallback()
}

pub(crate) fn http_client(https_only: bool) -> Result<Client, ApiError> {
    Client::builder()
        .https_only(https_only)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| StoreError.into())
}

pub(crate) fn save_token_bundle(
    vault: &Vault,
    history: &History,
    vault_token_key: &str,
    bundle: &TokenBundle,
) -> Result<(), ApiError> {
    let mut encoded = serde_json::to_string(bundle).map_err(|_| StoreError)?;
    if encoded.len() > VAULT_BUNDLE_LIMIT {
        let minimal = TokenBundle {
            issuer: bundle.issuer.clone(),
            refresh_token: bundle.refresh_token.clone(),
            access_token: None,
            expires_at_ms: 0,
        };
        encoded = serde_json::to_string(&minimal).map_err(|_| StoreError)?;
    }
    vault.put_connector(history, vault_token_key, encoded)
}

pub(crate) fn load_token_bundle(
    vault: &Vault,
    history: &History,
    vault_token_key: &str,
) -> Result<Option<TokenBundle>, ApiError> {
    let Some(raw) = vault.lookup(history, vault_token_key)? else {
        return Ok(None);
    };
    if let Ok(bundle) = serde_json::from_str::<TokenBundle>(&raw) {
        if !bundle.refresh_token.is_empty() {
            return Ok(Some(bundle));
        }
    }
    // Backwards-compatible fallback if a bare refresh token string was stored.
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !trimmed.starts_with('{') {
        return Ok(Some(TokenBundle {
            issuer: Default::default(),
            refresh_token: trimmed.to_owned(),
            access_token: None,
            expires_at_ms: 0,
        }));
    }
    Err(ApiError::ConnectedFiles(
        "Stored Gmail token in Vault is malformed. Reconnect the Gmail account.",
    ))
}

#[derive(Deserialize)]
struct TokenResponse {
    scope: Option<String>,
    access_token: String,
    #[serde(default)]
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfileEmail {
    email_address: String,
    #[serde(default)]
    history_id: Option<String>,
}

#[derive(Deserialize)]
struct UserInfoEmail {
    email: String,
}

pub(crate) async fn refresh_access_token(
    history: &History,
    vault: &Vault,
    endpoints: &OAuthEndpoints,
    vault_token_key: &str,
    force_refresh: bool,
) -> Result<String, ApiError> {
    let config = load_client_config(history, Some(vault))?.ok_or(ApiError::Conflict(
        "Gmail OAuth client credentials are not configured in Vault.",
    ))?;
    let mut bundle = load_token_bundle(vault, history, vault_token_key)?.ok_or(
        ApiError::ConnectedFiles("Gmail credentials for this account were removed from Vault. Reconnect Gmail."),
    )?;
    let now_ms = now();
    if !force_refresh
        && let Some(token) = &bundle.access_token
        && !token.is_empty()
        && bundle.expires_at_ms > now_ms + TOKEN_REFRESH_SKEW_MS
    {
        return Ok(token.clone());
    }
    let scopes: String = history.db()?.query_row(
        "SELECT scopes FROM gmail_accounts WHERE vault_token_key = ?1",
        [vault_token_key],
        |row| row.get(0),
    ).map_err(StoreError::from)?;
    let client = http_client(endpoints.https_only)?;
    let response = config.refresh(&client, &endpoints.token_url, &bundle.issuer, &bundle.refresh_token)
        .map_err(ApiError::ConnectedFiles)?
        .send()
        .await
        .map_err(|_| ApiError::ConnectedFiles("Could not reach Google OAuth to refresh the Gmail token."))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|_| ApiError::ConnectedFiles("Google OAuth returned an unreadable token response."))?;
    if !status.is_success() {
        return Err(ApiError::ConnectedFiles(
            "Gmail token refresh failed. Open Integrations and click Reconnect on this account.",
        ));
    }
    let refreshed: TokenResponse = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::ConnectedFiles("Google OAuth returned an invalid token payload."))?;
    if refreshed.access_token.is_empty() {
        return Err(ApiError::ConnectedFiles(
            "Google OAuth returned an empty access token.",
        ));
    }
    let consent = crate::google_scopes::Grant::Gmail {
        send: scopes_allow_send(&scopes),
        compose: scopes_allow_draft(&scopes),
    }
    .validate(refreshed.scope.as_deref());
    let rotation = refreshed.refresh_token.filter(|v| v != &bundle.refresh_token);
    let rotated = rotation.is_some();
    if let Some(new_refresh) = rotation {
        if new_refresh.trim().is_empty() {
            return Err(ApiError::ConnectedFiles("Google returned an invalid Gmail refresh token."));
        }
        bundle.refresh_token = new_refresh;
    }
    bundle.issuer = config.issuer();
    let ttl_secs = refreshed.expires_in.clamp(60, 86_400);
    bundle.access_token = consent.is_ok().then(|| refreshed.access_token.clone());
    bundle.expires_at_ms = now() + (ttl_secs as i64) * 1000;
    if save_token_bundle(vault, history, vault_token_key, &bundle).is_err() && rotated {
        // Vault may reject the full bundle even below our local size limit.
        bundle.access_token = None;
        bundle.expires_at_ms = 0;
        save_token_bundle(vault, history, vault_token_key, &bundle).map_err(|_| {
            ApiError::ConnectedFiles("Could not save rotated Gmail refresh token to Vault. Reconnect Gmail.")
        })?;
    }
    consent.map_err(ApiError::ConnectedFiles)?;
    Ok(refreshed.access_token)
}

#[derive(Debug)]
pub(crate) struct ConnectedAccount {
    pub id: String,
    pub email: String,
    pub scopes: String,
}

#[cfg(test)]
pub(crate) fn take_pending(workspace_path: &Path, state: &str) -> Result<Option<PendingAuth>, ApiError> {
    global_pending().take(workspace_path, state)
}

pub(crate) fn take_pending_if(
    workspace_path: &Path,
    state: &str,
    allow: impl FnOnce(&PendingAuth) -> bool,
) -> Result<crate::PendingTake<PendingAuth>, ApiError> {
    global_pending().take_if(workspace_path, state, allow)
}

pub(crate) async fn complete_callback_with_endpoints(
    history: &History,
    vault: &Vault,
    pending_store: &PendingStore,
    endpoints: &OAuthEndpoints,
    state: &str,
    code: &str,
) -> Result<ConnectedAccount, ApiError> {
    let pending = pending_store
        .take(history.file(), state)?
        .ok_or(ApiError::Conflict("Invalid or expired Gmail OAuth state. Start connecting again."))?;
    complete_pending_with_endpoints(history, vault, pending, endpoints, code).await
}

pub(crate) async fn complete_pending_with_endpoints(
    history: &History,
    vault: &Vault,
    pending: PendingAuth,
    endpoints: &OAuthEndpoints,
    code: &str,
) -> Result<ConnectedAccount, ApiError> {
    let config = load_client_config(history, Some(vault))?.ok_or(ApiError::Conflict(
        "Gmail OAuth client credentials are not configured in Vault.",
    ))?;
    let client = http_client(endpoints.https_only)?;

    // 1. Exchange authorization code with PKCE code_verifier.
    let token_res = config.exchange(&client, &endpoints.token_url, &pending.issuer,
        &pending.redirect_uri, code, &pending.verifier).map_err(ApiError::ConnectedFiles)?
        .send()
        .await
        .map_err(|_| ApiError::ConnectedFiles("Could not reach Google OAuth to complete sign-in."))?;
    if !token_res.status().is_success() {
        return Err(ApiError::ConnectedFiles("Google OAuth rejected the authorization code."));
    }
    let token_bytes = token_res
        .bytes()
        .await
        .map_err(|_| ApiError::ConnectedFiles("Google OAuth returned an unreadable response."))?;
    let grant: TokenResponse = serde_json::from_slice(&token_bytes)
        .map_err(|_| ApiError::ConnectedFiles("Google OAuth returned an invalid token payload."))?;
    if grant.access_token.is_empty() {
        return Err(ApiError::ConnectedFiles("Google OAuth returned no access token."));
    }

    crate::google_scopes::Grant::Gmail {
        send: pending.send,
        compose: pending.send,
    }
    .validate(grant.scope.as_deref())
    .map_err(ApiError::ConnectedFiles)?;

    // 2. Discover account email & initial historyId via Gmail profile (fallback: userinfo).
    let (email, history_id) = fetch_account_identity(&client, endpoints, &grant.access_token).await?;
    let email = email.trim().to_ascii_lowercase();
    if !crate::email_drafts::mailbox(&email) {
        return Err(ApiError::ConnectedFiles("Google returned an invalid Gmail address."));
    }

    let granted_scopes = grant.scope.as_deref().unwrap_or_default();
    let scopes = if pending.send
        && scopes_allow_send(granted_scopes)
        && scopes_allow_draft(granted_scopes)
    {
        SCOPE_READ_SEND_COMPOSE.to_owned()
    } else if pending.send && scopes_allow_send(granted_scopes) {
        SCOPE_READ_SEND.to_owned()
    } else {
        SCOPE_READONLY.to_owned()
    };

    // 3. Resolve account identity & refresh token, and persist Vault bundle BEFORE committing SQLite.
    let ts = now();
    let existing: Option<(String, String)> = {
        let db = history.db()?;
        db.query_row(
            "SELECT id, vault_token_key FROM gmail_accounts WHERE lower(email) = lower(?1)",
            [&email],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?
    };
    let (account_id, vault_token_key, previous_bundle, is_new_account) = match existing {
        Some((id, token_key)) => {
            let prev = load_token_bundle(vault, history, &token_key).ok().flatten();
            (id, token_key, prev, false)
        }
        None => {
            let id = random_hex_16()?;
            let token_key = format!("gmail token {id}");
            (id, token_key, None, true)
        }
    };

    let refresh_token = grant
        .refresh_token
        .filter(|v| !v.is_empty())
        .or_else(|| previous_bundle.as_ref().filter(|b| b.issuer == config.issuer()).map(|b| b.refresh_token.clone()))
        .ok_or(ApiError::ConnectedFiles(
            "Google did not return a refresh token. Revoke SwarmHub in Google Account permissions and connect again.",
        ))?;

    let ttl_secs = grant.expires_in.clamp(60, 86_400);
    let bundle = TokenBundle {
        issuer: config.issuer(),
        refresh_token,
        access_token: Some(grant.access_token),
        expires_at_ms: ts + (ttl_secs as i64) * 1000,
    };
    save_token_bundle(vault, history, &vault_token_key, &bundle)?;

    // 4. Commit gmail_accounts row; roll back Vault entry if SQLite fails so they never drift.
    let db_result: Result<(), ApiError> = (|| {
        let mut db = history.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let current: Option<(String, String, String)> = tx
            .query_row(
                "SELECT id, vault_token_key, label FROM gmail_accounts WHERE lower(email) = lower(?1)",
                [&email],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(StoreError::from)?;

        if let Some((id, _current_token_key, old_label)) = current {
            let next_label = if pending.label.is_empty() {
                old_label
            } else {
                pending.label.clone()
            };
            tx.execute(
                "UPDATE gmail_accounts
                 SET email=?2, label=?3, scopes=?4, enabled=1, vault_token_key=?5,
                     last_history_id=COALESCE(?6, last_history_id), last_sync_ms=?7,
                     last_error=NULL, updated_ms=?7
                 WHERE id=?1",
                params![
                    id,
                    email,
                    next_label,
                    scopes,
                    vault_token_key,
                    history_id,
                    ts
                ],
            )
            .map_err(StoreError::from)?;
        } else {
            tx.execute(
                "INSERT INTO gmail_accounts
                 (id, email, label, scopes, enabled, vault_token_key, last_history_id, last_sync_ms, last_error, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, NULL, ?7, ?7)",
                params![
                    account_id,
                    email,
                    pending.label,
                    scopes,
                    vault_token_key,
                    history_id,
                    ts
                ],
            )
            .map_err(StoreError::from)?;
        }
        tx.commit().map_err(StoreError::from)?;
        Ok(())
    })();

    if let Err(err) = db_result {
        if let Some(prev) = previous_bundle {
            let _ = save_token_bundle(vault, history, &vault_token_key, &prev);
        } else if is_new_account {
            let _ = vault.remove_connector(history, &vault_token_key);
        }
        return Err(err);
    }

    Ok(ConnectedAccount {
        id: account_id,
        email,
        scopes,
    })
}

async fn fetch_account_identity(
    client: &Client,
    endpoints: &OAuthEndpoints,
    access_token: &str,
) -> Result<(String, Option<String>), ApiError> {
    if let Ok(res) = client
        .get(&endpoints.profile_url)
        .bearer_auth(access_token)
        .send()
        .await
    {
        if res.status().is_success() {
            if let Ok(bytes) = res.bytes().await {
                if let Ok(profile) = serde_json::from_slice::<ProfileEmail>(&bytes) {
                    if !profile.email_address.is_empty() {
                        return Ok((profile.email_address, profile.history_id));
                    }
                }
            }
        }
    }
    let res = client
        .get(&endpoints.userinfo_url)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|_| ApiError::ConnectedFiles("Could not fetch Gmail account profile from Google."))?;
    if !res.status().is_success() {
        return Err(ApiError::ConnectedFiles(
            "Google did not return the Gmail profile. Ensure the Gmail API is enabled for your OAuth client.",
        ));
    }
    let bytes = res
        .bytes()
        .await
        .map_err(|_| ApiError::ConnectedFiles("Google returned an unreadable profile response."))?;
    let info: UserInfoEmail = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::ConnectedFiles("Google returned an invalid userinfo payload."))?;
    Ok((info.email, None))
}

#[derive(Deserialize)]
struct StartQuery {
    callback_port: Option<std::num::NonZeroU16>,
    #[serde(default)]
    label: String,
    #[serde(default)]
    send: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    login_hint: Option<String>,
}

#[derive(Deserialize)]
struct CallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

fn parse_send_flag(raw: Option<&str>) -> Result<bool, ApiError> {
    match raw.map(str::trim) {
        None | Some("") | Some("0") | Some("false") => Ok(false),
        Some("1") | Some("true") => Ok(true),
        Some(_) => Err(Failure::Input("Query parameter `send` must be 0 or 1.").into()),
    }
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/integrations/gmail/oauth/start", get(oauth_start))
        .route(LEGACY_CALLBACK_PATH, get(oauth_callback))
        .route(CONNECTED_PATH, get(connected))
        .route(INCOMPLETE_PATH, get(incomplete))
}

async fn oauth_start(
    State(w): State<Workspace>,
    Query(query): Query<StartQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let vault = w.vault.as_ref().ok_or(ApiError::Conflict(
        "Configure a SwarmHub Vault key before connecting Gmail.",
    ))?;
    // Verify the vault is unlocked before sending the user through consent.
    let config = load_client_config(&w.history, Some(vault))?.ok_or(ApiError::Conflict(
        "Google OAuth client credentials are not configured. Save {\"client_id\":\"...\",\"client_secret\":\"...\"} in Vault under \"google oauth client\".",
    ))?;
    let existing_account: Option<(String, String)> = match query.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(account_id) => w.history.db()?.query_row(
            "SELECT email, scopes FROM gmail_accounts WHERE id = ?1",
            [account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(StoreError::from)?,
        None => None,
    };
    let send = match query.send.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => parse_send_flag(Some(raw))?,
        None => existing_account
            .as_ref()
            .is_some_and(|(_, scopes)| scopes_allow_send(scopes) || scopes_allow_draft(scopes)),
    };
    let login_hint = query
        .login_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| existing_account.as_ref().map(|(email, _)| email.as_str()));
    let port = query.callback_port.map_or(w.port, |port| port.get());
    let redirect_uri = crate::gdrive_oauth::redirect_uri_for_port(port);
    let (url, _state) = global_pending().begin_with_hint(
        w.history.file(),
        &config,
        &redirect_uri,
        &query.label,
        send,
        GOOGLE_AUTH_URL,
        login_hint,
    )?;
    Ok(Json(serde_json::json!({
        "url": url.as_str(),
        "redirect_uri": redirect_uri,
        "scopes": if send { SCOPE_READ_SEND_COMPOSE } else { SCOPE_READONLY },
    })))
}

fn sanitize_error_token(raw: &str) -> String {
    if !raw.is_empty()
        && raw.len() <= 64
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        raw.to_owned()
    } else {
        String::new()
    }
}

fn format_oauth_error(raw: &str) -> String {
    let token = sanitize_error_token(raw);
    if token.is_empty() {
        "Google authorization was not completed.".to_owned()
    } else {
        format!("Google authorization was not completed ({token}).")
    }
}

fn safe_callback_error(err: &ApiError) -> &'static str {
    match err {
        ApiError::ConnectedFiles(msg)
        | ApiError::Conflict(msg)
        | ApiError::PayloadTooLarge(msg)
        | ApiError::TooMany(msg)
        | ApiError::Core(Failure::Input(msg)) => msg,
        ApiError::Storage(_) => "Could not save Gmail account in SwarmHub storage.",
        _ => "Could not complete Gmail sign-in.",
    }
}

fn render_callback_error(reason: &str) -> Response {
    crate::integration_page::incomplete(
        crate::integration_page::Service::Gmail,
        "Gmail setup incomplete",
        reason,
        "Close this tab, return to Integrations in SwarmHub and choose Reconnect to try again.",
    )
}

fn redirect_connected() -> Response {
    let mut response = Redirect::to(CONNECTED_PATH).into_response();
    response.headers_mut().insert(
        HeaderName::from_static("cache-control"),
        HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    response
}

pub(crate) async fn finish_oauth_callback(
    w: Workspace,
    pending: PendingAuth,
    code: Option<&str>,
    error: Option<&str>,
) -> Response {
    finish_oauth_callback_with_endpoints(w, pending, &OAuthEndpoints::default(), code, error).await
}

/// Completes a flow already taken from the pending store, for the JSON hand-over from the iPhone app.
pub(crate) async fn complete_handover(
    w: &Workspace,
    pending: PendingAuth,
    endpoints: &OAuthEndpoints,
    code: &str,
) -> Result<ConnectedAccount, String> {
    let vault = w
        .vault
        .as_ref()
        .ok_or_else(|| "SwarmHub Vault is not configured on this server.".to_owned())?;
    complete_pending_with_endpoints(&w.history, vault, pending, endpoints, code)
        .await
        .map_err(|err| safe_callback_error(&err).to_owned())
}

async fn finish_oauth_callback_with_endpoints(
    w: Workspace,
    pending: PendingAuth,
    endpoints: &OAuthEndpoints,
    code: Option<&str>,
    error: Option<&str>,
) -> Response {
    if let Some(err) = error.map(str::trim).filter(|e| !e.is_empty()) {
        let reason = format_oauth_error(err);
        eprintln!("gmail oauth callback failed: {reason}");
        return render_callback_error(&reason);
    }
    let Some(code) = code.filter(|c| !c.is_empty()) else {
        let reason = "Missing OAuth authorization code.";
        eprintln!("gmail oauth callback failed: {reason}");
        return render_callback_error(reason);
    };
    let Some(vault) = w.vault.as_ref() else {
        let reason = "SwarmHub Vault is not configured on this server.";
        eprintln!("gmail oauth callback failed: {reason}");
        return render_callback_error(reason);
    };
    match complete_pending_with_endpoints(&w.history, vault, pending, endpoints, code).await {
        Ok(_) => redirect_connected(),
        Err(err) => {
            let reason = safe_callback_error(&err);
            eprintln!("gmail oauth callback failed: {reason}");
            render_callback_error(reason)
        }
    }
}

async fn oauth_callback(
    State(w): State<Workspace>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(state) = query
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        let reason = "Missing OAuth state parameter.";
        eprintln!("gmail oauth callback failed: {reason}");
        return render_callback_error(reason);
    };
    let pending = match take_pending_if(w.history.file(), state, |pending| {
        crate::callback_host_matches_redirect(&headers, w.port, &pending.redirect_uri)
    }) {
        Ok(crate::PendingTake::Taken(pending)) => pending,
        Ok(crate::PendingTake::Rejected) => return StatusCode::FORBIDDEN.into_response(),
        Ok(crate::PendingTake::NotFound) => {
            let reason = "This Gmail sign-in link has expired or was already used. Start again from SwarmHub.";
            eprintln!("gmail oauth callback failed: {reason}");
            return render_callback_error(reason);
        }
        Err(_) => {
            let reason = "Could not validate OAuth state.";
            eprintln!("gmail oauth callback failed: {reason}");
            return render_callback_error(reason);
        }
    };
    finish_oauth_callback(w, pending, query.code.as_deref(), query.error.as_deref()).await
}

async fn connected() -> Response {
    crate::integration_page::connected(
        crate::integration_page::Service::Gmail,
        "Gmail connected",
        None,
        "You can close this tab. In SwarmHub, open Integrations to choose which bots can use it.",
    )
}

async fn incomplete() -> Response {
    crate::integration_page::incomplete(
        crate::integration_page::Service::Gmail,
        "Gmail setup incomplete",
        "The sign-in did not finish.",
        "Close this tab, return to Integrations in SwarmHub and try again.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Form, routing::post};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn parse_client_config_accepts_flat_and_google_console_shapes() {
        let flat = parse_client_config(r#"{"client_id":"cid-1.apps.googleusercontent.com","client_secret":"sec-1"}"#).unwrap();
        assert_eq!(flat.id(), "cid-1.apps.googleusercontent.com");
        assert_eq!(flat.secret(), "sec-1");

        let installed = parse_client_config(
            r#"{"installed":{"client_id":"cid-2","client_secret":"sec-2","redirect_uris":["http://localhost"]}}"#,
        )
        .unwrap();
        assert_eq!(installed.id(), "cid-2");
        assert_eq!(installed.secret(), "sec-2");

        let web = parse_client_config(
            r#"{"web":{"client_id":"cid-3","client_secret":"sec-3"}}"#,
        )
        .unwrap();
        assert_eq!(web.id(), "cid-3");
        assert_eq!(web.secret(), "sec-3");

        assert!(parse_client_config(r#"{"client_id":"bad space","client_secret":"sec"}"#).is_err());
        assert!(parse_client_config(r#"{"client_id":""}"#).is_err());
    }

    #[test]
    fn pkce_url_and_state_validation_enforces_expiry_and_single_use() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace.sqlite");
        let other_workspace = temp.path().join("other.sqlite");
        let store = PendingStore::new();
        let config = ClientConfig::Custom {
            source: "vault",
            client_id: "test-client-id".into(),
            client_secret: "test-secret".into(),
        };

        // Readonly scopes
        let (url_ro, state_ro) = store
            .begin(
                &workspace,
                &config,
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
                "Work",
                false,
                GOOGLE_AUTH_URL,
            )
            .unwrap();
        let params: HashMap<String, String> = url_ro
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(params["client_id"], "test-client-id");
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["access_type"], "offline");
        assert_eq!(params["prompt"], "consent");
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["state"], state_ro);
        assert!(params["scope"].contains(SCOPE_GMAIL_READONLY));
        assert!(params["scope"].contains(SCOPE_USERINFO_EMAIL));
        assert!(!params["scope"].contains(SCOPE_GMAIL_SEND));

        // Cross-workspace state cannot be redeemed.
        assert!(store.take(&other_workspace, &state_ro).unwrap().is_none());

        // Single-use take verifies PKCE challenge matches verifier.
        let taken = store.take(&workspace, &state_ro).unwrap().unwrap();
        assert_eq!(pkce_challenge(&taken.verifier), params["code_challenge"]);
        assert_eq!(taken.label, "Work");
        assert!(!taken.send);
        // Second redemption (replay) fails.
        assert!(store.take(&workspace, &state_ro).unwrap().is_none());

        // Send scope enabled + expiry enforcement.
        let (url_send, state_send) = store
            .begin(
                &workspace,
                &config,
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
                "Alerts",
                true,
                GOOGLE_AUTH_URL,
            )
            .unwrap();
        let send_scope = url_send
            .query_pairs()
            .find(|(k, _)| k == "scope")
            .unwrap()
            .1
            .into_owned();
        assert!(send_scope.contains(SCOPE_GMAIL_SEND));

        // Force expiration and confirm take rejects it.
        store
            .entries
            .lock()
            .unwrap()
            .get_mut(&state_send)
            .unwrap()
            .until = Instant::now() - Duration::from_secs(1);
        assert!(store.take(&workspace, &state_send).unwrap().is_none());
    }

    #[test]
    fn gmail_broker_allows_send_and_requests_read_send_scopes() {
        let store = PendingStore::new();
        let config = ClientConfig::Broker("https://broker.example".into());
        let (url, state) = store
            .begin(
                Path::new("workspace"),
                &config,
                crate::google_oauth_broker::fixture::REDIRECT,
                "Ops",
                true,
                GOOGLE_AUTH_URL,
            )
            .unwrap();
        assert_eq!(
            url.as_str().split('?').next().unwrap(),
            "https://broker.example/v1/google/oauth/start"
        );
        let params: HashMap<String, String> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(params["state"], state);
        assert!(params["scope"].contains(SCOPE_GMAIL_READONLY));
        assert!(params["scope"].contains(SCOPE_GMAIL_SEND));
        assert!(params["scope"].contains(SCOPE_GMAIL_COMPOSE));
        assert!(params["scope"].contains(SCOPE_USERINFO_EMAIL));
        let taken = store.take(Path::new("workspace"), &state).unwrap().unwrap();
        assert!(taken.send);
        assert_eq!(taken.label, "Ops");
    }

    #[tokio::test]
    async fn gmail_reconnect_only_reuses_refresh_token_for_same_custom_client() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        let store = PendingStore::new();
        let app = Router::new()
            .route("/token", post(|Form(form): Form<HashMap<String, String>>| async move {
                assert_eq!(form["grant_type"], "authorization_code");
                Json(json!({
                    "access_token": "access",
                    "refresh_token": (form["code"] == "first").then_some("original"),
                    "expires_in": 3600
                }))
            }))
            .route("/profile", get(|| async { Json(json!({"emailAddress":"alice@example.org"})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoints = OAuthEndpoints {
            https_only: false,
            token_url: format!("{base}/token"),
            profile_url: format!("{base}/profile"),
            ..Default::default()
        };
        let select = |id: &str| {
            vault.put_connector(&history, OAUTH_CLIENT_VAULT_KEY,
                json!({"client_id":id,"client_secret":"secret"}).to_string()).unwrap();
            load_client_config(&history, Some(&vault)).unwrap().unwrap()
        };
        let begin = |config: &ClientConfig| {
            store.begin(history.file(), config, crate::google_oauth_broker::fixture::REDIRECT,
                "", false, GOOGLE_AUTH_URL).unwrap().1
        };
        let original = select("original-client");
        let account = complete_callback_with_endpoints(
            &history, &vault, &store, &endpoints, &begin(&original), "first",
        ).await.unwrap();
        let key = format!("gmail token {}", account.id);
        complete_callback_with_endpoints(
            &history, &vault, &store, &endpoints, &begin(&original), "reconnect",
        ).await.unwrap();
        let before = load_token_bundle(&vault, &history, &key).unwrap().unwrap();
        assert_eq!(before.issuer, original.issuer());
        assert_eq!(before.refresh_token, "original");

        let pending = begin(&original);
        let changed = select("changed-client");
        assert!(matches!(
            complete_callback_with_endpoints(&history, &vault, &store, &endpoints, &pending, "stale").await,
            Err(ApiError::ConnectedFiles(msg)) if msg.contains("configuration changed")
        ));
        assert!(matches!(
            refresh_access_token(&history, &vault, &endpoints, &key, true).await,
            Err(ApiError::ConnectedFiles(msg)) if msg.contains("configuration changed")
        ));
        assert!(matches!(
            complete_callback_with_endpoints(&history, &vault, &store, &endpoints, &begin(&changed), "reconnect").await,
            Err(ApiError::ConnectedFiles(msg)) if msg.contains("did not return a refresh token")
        ));
        assert_eq!(load_token_bundle(&vault, &history, &key).unwrap().unwrap(), before);
        server.abort();
    }

    #[tokio::test]
    async fn oauth_callback_exchanges_code_stores_vault_token_and_refreshes() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault
            .put_connector(
                &history,
                OAUTH_CLIENT_VAULT_KEY,
                r#"{"client_id":"cid","client_secret":"csec"}"#.into(),
            )
            .unwrap();

        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let refresh_counter = refresh_calls.clone();
        let mock_app = Router::new()
            .route(
                "/token",
                post(move |Form(form): Form<HashMap<String, String>>| {
                    let refresh_counter = refresh_counter.clone();
                    async move {
                        match form.get("grant_type").map(String::as_str) {
                            Some("authorization_code") => {
                                assert_eq!(form.get("code").map(String::as_str), Some("auth-code-123"));
                                assert!(form.get("code_verifier").is_some_and(|v| !v.is_empty()));
                                Json(json!({
                                    "scope": scope_string(true),
                                    "access_token": "initial-access-token",
                                    "expires_in": 3600,
                                    "refresh_token": "refresh-secret-xyz"
                                }))
                            }
                            Some("refresh_token") => {
                                let count = refresh_counter.fetch_add(1, Ordering::Relaxed);
                                assert_eq!(
                                    form.get("refresh_token").map(String::as_str),
                                    Some(if count == 3 { "rotated" } else { "refresh-secret-xyz" })
                                );
                                Json(json!({
                                    "scope": scope_string(count != 3),
                                    "access_token": "refreshed-access-token",
                                    "refresh_token": match count { 0 => "refresh-secret-xyz", 3 => "next", _ => "rotated" },
                                    "expires_in": 3600
                                }))
                            }
                            other => panic!("unexpected grant_type: {other:?}"),
                        }
                    }
                }),
            )
            .route(
                "/profile",
                get(|| async {
                    Json(json!({
                        "emailAddress": "Alice@Example.com",
                        "historyId": "998877"
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let endpoints = OAuthEndpoints {
            auth_url: format!("http://{addr}/auth"),
            token_url: format!("http://{addr}/token"),
            profile_url: format!("http://{addr}/profile"),
            userinfo_url: format!("http://{addr}/userinfo"),
            https_only: false,
        };
        let store = PendingStore::new();
        let config = load_client_config(&history, Some(&vault)).unwrap().unwrap();
        let (_, state) = store
            .begin(
                history.file(),
                &config,
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
                "Work",
                true,
                &endpoints.auth_url,
            )
            .unwrap();

        let connected = complete_callback_with_endpoints(
            &history,
            &vault,
            &store,
            &endpoints,
            &state,
            "auth-code-123",
        )
        .await
        .unwrap();
        assert_eq!(connected.email, "alice@example.com");
        assert_eq!(connected.scopes, SCOPE_READ_SEND_COMPOSE);

        // Verify token is stored in Vault and DB has vault_token_key only (not raw token).
        let (token_key, label, history_id): (String, String, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT vault_token_key, label, last_history_id FROM gmail_accounts WHERE id=?1",
                [&connected.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(token_key.starts_with("gmail token "));
        assert_eq!(label, "Work");
        assert_eq!(history_id.as_deref(), Some("998877"));
        assert!(crate::vault::workload::reserved_name(&token_key));
        assert!(crate::vault::workload::reserved_name(OAUTH_CLIENT_VAULT_KEY));
        assert!(crate::vault::workload::reserved_name(OAUTH_CLIENT_VAULT_ALIAS));

        // Cached access token returned without hitting /token again.
        let cached = refresh_access_token(&history, &vault, &endpoints, &token_key, false)
            .await
            .unwrap();
        assert_eq!(cached, "initial-access-token");
        assert_eq!(refresh_calls.load(Ordering::Relaxed), 0);

        // Forced refresh hits /token and updates cached token in Vault.
        let fresh = refresh_access_token(&history, &vault, &endpoints, &token_key, true)
            .await
            .unwrap();
        assert_eq!(fresh, "refreshed-access-token");
        assert_eq!(refresh_calls.load(Ordering::Relaxed), 1);
        history.db().unwrap().execute_batch(
            "CREATE TRIGGER deny_rotation BEFORE UPDATE ON vault_secrets BEGIN SELECT RAISE(ABORT, 'blocked'); END;"
        ).unwrap();
        assert!(matches!(
            refresh_access_token(&history, &vault, &endpoints, &token_key, true).await,
            Err(ApiError::ConnectedFiles(msg)) if msg.contains("rotated Gmail")
        ));

        // Simulate a Vault limit below the local preflight threshold. Only the
        // refresh-only payload fits, but the live caller still gets its access token.
        history.db().unwrap().execute_batch(
            "DROP TRIGGER deny_rotation;
             CREATE TRIGGER limit_bundle BEFORE UPDATE ON vault_secrets
             WHEN length(NEW.ciphertext) > 90 BEGIN SELECT RAISE(ABORT, 'too large'); END;"
        ).unwrap();
        let fresh = refresh_access_token(&history, &vault, &endpoints, &token_key, true).await.unwrap();
        assert_eq!(fresh, "refreshed-access-token");
        let saved = load_token_bundle(&vault, &history, &token_key).unwrap().unwrap();
        assert_eq!(saved.refresh_token, "rotated");
        assert_eq!(saved.access_token, None);
        assert_eq!(saved.expires_at_ms, 0);

        history.db().unwrap().execute_batch("DROP TRIGGER limit_bundle").unwrap();
        assert!(matches!(
            refresh_access_token(&history, &vault, &endpoints, &token_key, true).await,
            Err(ApiError::ConnectedFiles(msg)) if msg.contains("permissions")
        ));
        let saved = load_token_bundle(&vault, &history, &token_key).unwrap().unwrap();
        assert_eq!(saved.refresh_token, "next");
        assert!(saved.access_token.is_none());

        server.abort();
    }

    #[test]
    fn shared_google_oauth_vault_key_preferred_with_gmail_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        vault
            .put_connector(
                &history,
                OAUTH_CLIENT_VAULT_ALIAS,
                r#"{"client_id":"legacy-id","client_secret":"legacy-secret"}"#.into(),
            )
            .unwrap();
        let loaded = load_client_config(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(loaded.id(), "legacy-id");

        vault
            .put_connector(
                &history,
                OAUTH_CLIENT_VAULT_KEY,
                r#"{"client_id":"shared-id","client_secret":"shared-secret"}"#.into(),
            )
            .unwrap();
        let loaded = load_client_config(&history, Some(&vault)).unwrap().unwrap();
        assert_eq!(loaded.id(), "shared-id");
    }

    #[tokio::test]
    async fn oauth_callback_missing_refresh_token_or_failed_vault_save_leaves_no_db_row() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault
            .put_connector(
                &history,
                OAUTH_CLIENT_VAULT_KEY,
                r#"{"client_id":"cid","client_secret":"csec"}"#.into(),
            )
            .unwrap();

        let mock_app = Router::new()
            .route(
                "/token",
                post(|Form(form): Form<HashMap<String, String>>| async move {
                    match form.get("code").map(String::as_str) {
                        Some("partial") => Json(json!({
                            "access_token": "partial",
                            "refresh_token": "cannot-use",
                            "scope": scope_string(false)
                        })),
                        Some("no-refresh") => Json(json!({
                            "access_token": "acc-only",
                            "expires_in": 3600
                        })),
                        Some("oversized-refresh") => Json(json!({
                            "access_token": "acc-only",
                            "expires_in": 3600,
                            "refresh_token": "r".repeat(5000)
                        })),
                        other => panic!("unexpected code: {other:?}"),
                    }
                }),
            )
            .route(
                "/profile",
                get(|| async {
                    Json(json!({
                        "emailAddress": "broken@example.com",
                        "historyId": "12345"
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let endpoints = OAuthEndpoints {
            auth_url: format!("http://{addr}/auth"),
            token_url: format!("http://{addr}/token"),
            profile_url: format!("http://{addr}/profile"),
            userinfo_url: format!("http://{addr}/userinfo"),
            https_only: false,
        };
        let store = PendingStore::new();
        let config = load_client_config(&history, Some(&vault)).unwrap().unwrap();

        let (_, state) = store.begin(
            history.file(), &config, "http://127.0.0.1:8787/callback", "Work", true, &endpoints.auth_url,
        ).unwrap();
        assert!(matches!(
            complete_callback_with_endpoints(&history, &vault, &store, &endpoints, &state, "partial").await,
            Err(ApiError::ConnectedFiles(msg)) if msg.contains("permissions")
        ));

        // 1. Missing refresh_token -> error and zero DB rows.
        let (_, state1) = store
            .begin(
                history.file(),
                &config,
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
                "Work",
                false,
                &endpoints.auth_url,
            )
            .unwrap();
        assert!(complete_callback_with_endpoints(
            &history,
            &vault,
            &store,
            &endpoints,
            &state1,
            "no-refresh",
        )
        .await
        .is_err());

        // 2. Vault save failure (oversized refresh_token rejected by Vault) -> error and zero DB rows.
        let (_, state2) = store
            .begin(
                history.file(),
                &config,
                "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
                "Work",
                false,
                &endpoints.auth_url,
            )
            .unwrap();
        assert!(complete_callback_with_endpoints(
            &history,
            &vault,
            &store,
            &endpoints,
            &state2,
            "oversized-refresh",
        )
        .await
        .is_err());

        let count: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM gmail_accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        server.abort();
    }

    #[tokio::test]
    async fn render_callback_error_sets_security_headers_and_escapes_html() {
        let response = render_callback_error(r#"Bad <script>alert("x")</script> & 'err'"#);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            response
                .headers()
                .get("referrer-policy")
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("Gmail setup incomplete"));
        assert!(html.contains("Bad &lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp; &#39;err&#39;"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("local callback URI"));
    }

    #[tokio::test]
    async fn finish_oauth_callback_renders_exact_safe_error_and_redirects_on_success() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault
            .put_connector(
                &history,
                OAUTH_CLIENT_VAULT_KEY,
                r#"{"client_id":"cid","client_secret":"csec"}"#.into(),
            )
            .unwrap();

        let mock_app = Router::new()
            .route(
                "/token",
                post(|Form(form): Form<HashMap<String, String>>| async move {
                    if form.get("code").map(String::as_str) == Some("bad-secret-code-999") {
                        return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"})))
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "scope": scope_string(false),
                            "access_token": "acc-ok",
                            "refresh_token": "ref-ok",
                            "expires_in": 3600
                        })),
                    )
                        .into_response()
                }),
            )
            .route(
                "/profile",
                get(|| async { Json(json!({"emailAddress": "alice@example.com"})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let endpoints = OAuthEndpoints {
            auth_url: format!("http://{addr}/auth"),
            token_url: format!("http://{addr}/token"),
            profile_url: format!("http://{addr}/profile"),
            userinfo_url: format!("http://{addr}/userinfo"),
            https_only: false,
        };
        let store = PendingStore::new();
        let config = load_client_config(&history, Some(&vault)).unwrap().unwrap();
        let make_pending = || {
            let (_, state) = store
                .begin(
                    history.file(),
                    &config,
                    "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
                    "Work",
                    false,
                    &endpoints.auth_url,
                )
                .unwrap();
            store.take(history.file(), &state).unwrap().unwrap()
        };

        // 1. OAuth error query param is strictly validated and rendered directly with security headers.
        let mut w = crate::steer_turn_tests::test_workspace(temp.path().join("core.sock"), history.clone());
        w.vault = Some(vault.clone());
        let res = finish_oauth_callback_with_endpoints(
            w.clone(),
            make_pending(),
            &endpoints,
            None,
            Some("access_denied"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
        assert_eq!(res.headers().get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));
        let html = String::from_utf8(axum::body::to_bytes(res.into_body(), 16 * 1024).await.unwrap().to_vec()).unwrap();
        assert!(html.contains("Google authorization was not completed (access_denied)."));

        let res = finish_oauth_callback_with_endpoints(
            w.clone(),
            make_pending(),
            &endpoints,
            None,
            Some("access_denied<script>"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let html = String::from_utf8(axum::body::to_bytes(res.into_body(), 16 * 1024).await.unwrap().to_vec()).unwrap();
        assert!(html.contains("Google authorization was not completed."));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("script"));

        // 2. Token exchange error surfaces exact safe ApiError reason without leaking code.
        let res = finish_oauth_callback_with_endpoints(
            w.clone(),
            make_pending(),
            &endpoints,
            Some("bad-secret-code-999"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
        assert_eq!(res.headers().get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));
        let html = String::from_utf8(axum::body::to_bytes(res.into_body(), 16 * 1024).await.unwrap().to_vec()).unwrap();
        assert!(html.contains("Google OAuth rejected the authorization code."));
        assert!(!html.contains("bad-secret-code-999"));
        assert!(!html.contains("local callback URI"));

        // 3. Missing Vault surfaces clear error.
        let mut no_vault = w.clone();
        no_vault.vault = None;
        let res = finish_oauth_callback_with_endpoints(
            no_vault,
            make_pending(),
            &endpoints,
            Some("good-code"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let html = String::from_utf8(axum::body::to_bytes(res.into_body(), 16 * 1024).await.unwrap().to_vec()).unwrap();
        assert!(html.contains("SwarmHub Vault is not configured"));

        // 4. Successful exchange redirects to /gmail/oauth/connected with no-store & no-referrer.
        let res = finish_oauth_callback_with_endpoints(
            w,
            make_pending(),
            &endpoints,
            Some("good-code"),
            None,
        )
        .await;
        assert!(res.status().is_redirection());
        assert_eq!(res.headers().get("location").and_then(|v| v.to_str().ok()), Some("/gmail/oauth/connected"));
        assert_eq!(res.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
        assert_eq!(res.headers().get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));

        server.abort();
    }

    #[test]
    fn sanitize_error_token_enforces_rfc6749_token_charset() {
        assert_eq!(sanitize_error_token("access_denied"), "access_denied");
        assert_eq!(sanitize_error_token("invalid-scope_2"), "invalid-scope_2");
        assert_eq!(sanitize_error_token(""), "");
        assert_eq!(sanitize_error_token("Session expired visit evil"), "");
        assert_eq!(sanitize_error_token(" access_denied"), "");
        assert_eq!(sanitize_error_token("access_denied<script>"), "");
        assert_eq!(sanitize_error_token(&"a".repeat(65)), "");
        assert_eq!(sanitize_error_token(&"a".repeat(64)), "a".repeat(64));
    }

    #[tokio::test]
    async fn oauth_callback_validates_state_before_error_and_rejects_spoofed_error_tokens() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault
            .put_connector(
                &history,
                OAUTH_CLIENT_VAULT_KEY,
                r#"{"client_id":"cid","client_secret":"csec"}"#.into(),
            )
            .unwrap();
        let config = load_client_config(&history, Some(&vault)).unwrap().unwrap();

        let mut w = crate::steer_turn_tests::test_workspace(temp.path().join("core.sock"), history.clone());
        w.vault = Some(vault);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = routes().with_state(w);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let base = format!("http://{addr}{LEGACY_CALLBACK_PATH}");

        // (i) Valid state + RFC 6749 error consumes pending state (replay fails) AND shows `access_denied`.
        let (_, state_denied) = global_pending()
            .begin(
                history.file(),
                &config,
                "http://127.0.0.1:8787/api/integrations/gmail/oauth/callback",
                "Work",
                false,
                GOOGLE_AUTH_URL,
            )
            .unwrap();
        let res = client
            .get(format!("{base}?state={state_denied}&error=access_denied"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
        assert_eq!(res.headers().get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));
        let html = res.text().await.unwrap();
        assert!(html.contains("Google authorization was not completed (access_denied)."));
        assert!(take_pending(history.file(), &state_denied).unwrap().is_none());

        // Replaying the consumed state returns the expired/used error without reflecting `access_denied`.
        let replay = client
            .get(format!("{base}?state={state_denied}&error=access_denied"))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay_html = replay.text().await.unwrap();
        assert!(replay_html.contains("expired or was already used"));
        assert!(!replay_html.contains("access_denied"));

        // (ii) Missing, empty, or invalid state returns generic state error without reflecting `evil`.
        for qs in ["?error=evil", "?state=&error=evil", "?state=not-a-valid-state&error=evil"] {
            let res = client.get(format!("{base}{qs}")).send().await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(res.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
            assert_eq!(res.headers().get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));
            let html = res.text().await.unwrap();
            assert!(html.contains("Gmail setup incomplete"));
            assert!(!html.contains("evil"), "unexpectedly reflected error for {qs}: {html}");
        }

        // (iii) Valid state + spoofed error with spaces rejects spaces and does not reflect spoofed text.
        let (_, state_spoof) = global_pending()
            .begin(
                history.file(),
                &config,
                "http://127.0.0.1:8787/api/integrations/gmail/oauth/callback",
                "Work",
                false,
                GOOGLE_AUTH_URL,
            )
            .unwrap();
        let res = client
            .get(format!("{base}?state={state_spoof}&error=Session+expired+visit+evil"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
        assert_eq!(res.headers().get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));
        let html = res.text().await.unwrap();
        assert!(html.contains("Google authorization was not completed."));
        assert!(!html.contains("Session"));
        assert!(!html.contains("visit"));
        assert!(!html.contains("evil"));
        assert!(take_pending(history.file(), &state_spoof).unwrap().is_none());

        server.abort();
    }

    #[tokio::test]
    async fn legacy_read_send_account_refreshes_without_compose_and_cannot_draft() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault
            .put_connector(
                &history,
                OAUTH_CLIENT_VAULT_KEY,
                r#"{"client_id":"cid","client_secret":"csec"}"#.into(),
            )
            .unwrap();

        let legacy_scope = scope_string_for(true, false);
        assert!(!legacy_scope.contains(SCOPE_GMAIL_COMPOSE));
        assert!(scope_string(true).contains(SCOPE_GMAIL_COMPOSE));

        let legacy_scope_for_srv = legacy_scope.clone();
        let mock_app = Router::new().route(
            "/token",
            post(move |Form(form): Form<HashMap<String, String>>| {
                let s = legacy_scope_for_srv.clone();
                async move {
                    assert_eq!(form.get("grant_type").map(String::as_str), Some("refresh_token"));
                    Json(json!({
                        "scope": s,
                        "access_token": "legacy-fresh-token",
                        "expires_in": 3600
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

        let endpoints = OAuthEndpoints {
            auth_url: format!("http://{addr}/auth"),
            token_url: format!("http://{addr}/token"),
            profile_url: format!("http://{addr}/profile"),
            userinfo_url: format!("http://{addr}/userinfo"),
            https_only: false,
        };

        let token_key = "gmail token acc_legacy";
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO gmail_accounts
                 (id, email, label, scopes, enabled, vault_token_key, created_ms, updated_ms)
                 VALUES ('acc_legacy', 'legacy@example.com', 'Legacy', 'read_send', 1, ?1, 100, 100)",
                [token_key],
            )
            .unwrap();
        save_token_bundle(
            &vault,
            &history,
            token_key,
            &TokenBundle {
                issuer: load_client_config(&history, Some(&vault)).unwrap().unwrap().issuer(),
                refresh_token: "legacy-refresh".into(),
                access_token: None,
                expires_at_ms: 0,
            },
        )
        .unwrap();

        assert!(scopes_allow_send(SCOPE_READ_SEND));
        assert!(!scopes_allow_draft(SCOPE_READ_SEND));
        assert!(scopes_allow_send(SCOPE_READ_SEND_COMPOSE));
        assert!(scopes_allow_draft(SCOPE_READ_SEND_COMPOSE));
        assert!(!scopes_allow_draft(SCOPE_READONLY));

        let refreshed = refresh_access_token(&history, &vault, &endpoints, token_key, true)
            .await
            .unwrap();
        assert_eq!(refreshed, "legacy-fresh-token");

        server.abort();
    }
}
