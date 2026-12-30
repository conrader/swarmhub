//! Signing in to GitHub: the GitHub App device flow, fine-grained personal access tokens, and token
//! refresh.
//!
//! - The device flow needs only the App's public client ID: no client secret and no callback URL.
//! - Tokens live only in the Vault under `github connector <account id>`, which no bot can request
//!   (`vault::workload::reserved_name`). They never enter SQLite, logs, errors or API replies.
//! - A refresh token works once, so one account refreshes one at a time and the new pair is saved
//!   before it is used.

use crate::{
    ApiError,
    github_api::{GitHubApi, GitHubError},
    history::{History, StoreError, now},
    vault::Vault,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

pub(crate) const VAULT_PREFIX: &str = "github connector ";

/// The public client ID of the SwarmHub GitHub App. `SWARMHUB_GITHUB_APP_CLIENT_ID` replaces it, and an
/// empty value there turns the device flow off.
const APP_CLIENT_ID: &str = "Iv23licBOrILrgBWbJSC";
const APP_CLIENT_ID_ENV: &str = "SWARMHUB_GITHUB_APP_CLIENT_ID";
/// The App's name in its github.com address, for the page where a person chooses repositories.
const APP_SLUG: &str = "swarmhub-workspace";
const APP_SLUG_ENV: &str = "SWARMHUB_GITHUB_APP_SLUG";

const FINE_GRAINED_PREFIX: &str = "github_pat_";
const MAX_TOKEN_BYTES: usize = 1024;

const MAX_PENDING_ATTEMPTS: usize = 32;
/// GitHub's own limit is 15 minutes; a longer answer is not believed.
const MAX_ATTEMPT_MS: i64 = 15 * 60_000;
/// How long a finished or expired attempt can still be read.
const KEEP_FINISHED_MS: i64 = 5 * 60_000;
const DEFAULT_INTERVAL_SECS: i64 = 5;
const REFRESH_MARGIN_MS: i64 = 5 * 60_000;

pub(crate) fn vault_token_key(account_id: &str) -> String {
    format!("{VAULT_PREFIX}{account_id}")
}

pub(crate) fn client_id() -> Option<String> {
    client_id_from(std::env::var(APP_CLIENT_ID_ENV).ok().as_deref())
}

fn client_id_from(configured: Option<&str>) -> Option<String> {
    let id = configured.unwrap_or(APP_CLIENT_ID).trim();
    ((1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.'))
        .then(|| id.to_owned())
}

/// The page where a person installs the App and chooses its repositories.
pub(crate) fn install_url() -> Option<String> {
    install_url_from(client_id().as_deref(), std::env::var(APP_SLUG_ENV).ok().as_deref())
}

fn install_url_from(client_id: Option<&str>, configured: Option<&str>) -> Option<String> {
    let slug = match configured {
        Some(slug) => slug.trim(),
        None if client_id == Some(APP_CLIENT_ID) => APP_SLUG,
        // Another App signs people in, so installing the built-in one would not help them.
        None => return None,
    };
    ((1..=64).contains(&slug.len()) && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| format!("https://github.com/apps/{slug}/installations/new"))
}

fn valid_token(token: &str) -> bool {
    (1..=MAX_TOKEN_BYTES).contains(&token.len())
        && token.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

/// Accepts only a fine-grained token: a classic one reaches everything its owner can.
pub(crate) fn fine_grained_token(raw: &str) -> Result<&str, &'static str> {
    let token = raw.trim();
    if token.starts_with(FINE_GRAINED_PREFIX) && token.len() > FINE_GRAINED_PREFIX.len() && valid_token(token) {
        return Ok(token);
    }
    Err(if ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"].iter().any(|prefix| token.starts_with(prefix)) {
        "Use a fine-grained personal access token (it starts with github_pat_). Classic and OAuth tokens reach too much."
    } else {
        "Enter a fine-grained personal access token. It starts with github_pat_."
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AuthKind {
    App,
    Pat,
}

impl AuthKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Pat => "pat",
        }
    }
}

/// One account's saved credential. It has no `Debug`, so it cannot be printed by accident.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct TokenBundle {
    pub kind: AuthKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_expires_at_ms: Option<i64>,
}

impl TokenBundle {
    pub(crate) fn pat(token: &str) -> Self {
        Self {
            kind: AuthKind::Pat,
            client_id: None,
            access_token: token.to_owned(),
            refresh_token: None,
            expires_at_ms: None,
            refresh_expires_at_ms: None,
        }
    }

    fn usable(&self, at: i64) -> bool {
        self.expires_at_ms.is_none_or(|expires| expires - REFRESH_MARGIN_MS > at)
    }
}

fn read_bundle(history: &History, vault: &Vault, account_id: &str) -> Result<Option<TokenBundle>, ApiError> {
    let raw = vault.lookup(history, &vault_token_key(account_id))?;
    // An unreadable entry cannot sign in, exactly like a missing one.
    Ok(raw.and_then(|raw| serde_json::from_str(&raw).ok()))
}

pub(crate) fn save_bundle(
    history: &History,
    vault: &Vault,
    account_id: &str,
    bundle: &TokenBundle,
) -> Result<(), ApiError> {
    let raw = serde_json::to_string(bundle)
        .map_err(|_| ApiError::ConnectedFiles("Could not encode the GitHub sign-in."))?;
    vault.put_connector(history, &vault_token_key(account_id), raw)
}

/// GitHub's answer to a device or refresh request. Both come with HTTP 200 and an `error` field.
#[derive(Default, Deserialize)]
#[serde(default)]
struct TokenReply {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    refresh_token_expires_in: Option<i64>,
    error: Option<String>,
    interval: Option<i64>,
}

impl TokenReply {
    fn bundle(self, client_id: &str, at: i64) -> Option<TokenBundle> {
        let after = |secs: Option<i64>| secs.filter(|s| *s > 0).map(|s| at.saturating_add(s.saturating_mul(1_000)));
        Some(TokenBundle {
            kind: AuthKind::App,
            client_id: Some(client_id.to_owned()),
            access_token: self.access_token.filter(|token| valid_token(token))?,
            refresh_token: self.refresh_token.filter(|token| valid_token(token)),
            expires_at_ms: after(self.expires_in),
            refresh_expires_at_ms: after(self.refresh_token_expires_in),
        })
    }
}

// ---- Device flow ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AttemptState {
    Pending,
    Connected,
    /// Signed in, but the App is not installed on any repository yet.
    NeedsInstall,
    Denied,
    Expired,
    /// The device flow cannot work: it is switched off for the App, or GitHub does not know the App.
    Failed,
}

/// What a client may know about an attempt. `device_code` is not here: whoever holds it gets the tokens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AttemptView {
    pub attempt_id: String,
    pub state: AttemptState,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_at_ms: i64,
    pub interval_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
}

struct Attempt {
    view: AttemptView,
    device_code: String,
    client_id: String,
    label: String,
    next_poll_ms: i64,
    /// One request is asking GitHub now.
    polling: bool,
}

/// What the one caller who won the turn to ask GitHub needs for it.
#[derive(Clone)]
pub(crate) struct Turn {
    attempt_id: String,
    device_code: String,
    client_id: String,
    pub label: String,
}

impl Turn {
    pub(crate) fn id(&self) -> &str {
        &self.attempt_id
    }
}

pub(crate) enum Polled {
    /// Still waiting for the person, or finished without a sign-in: the attempt says which.
    Waiting,
    SignedIn(Box<TokenBundle>),
}

#[derive(Default)]
pub(crate) struct PendingStore(Mutex<Vec<Attempt>>);

pub(crate) static PENDING: LazyLock<PendingStore> = LazyLock::new(PendingStore::default);

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: i64,
    #[serde(default)]
    interval: Option<i64>,
}

impl PendingStore {
    /// Asks GitHub for a code the person enters on github.com.
    pub(crate) async fn start(
        &self,
        api: &GitHubApi,
        client_id: &str,
        label: String,
    ) -> Result<AttemptView, GitHubError> {
        let code: DeviceCode = api.sign_in(&["login", "device", "code"], &[("client_id", client_id)]).await?;
        // The person is sent to this address, so it can only be GitHub's.
        let printable = |text: &str| (1..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_graphic());
        if !code.verification_uri.starts_with("https://github.com/")
            || !printable(&code.verification_uri)
            || !printable(&code.user_code)
            || !valid_token(&code.device_code)
        {
            return Err(GitHubError::Unreadable);
        }
        self.add(code, client_id, label, now()).map_err(|_| GitHubError::Unavailable)
    }

    fn add(&self, code: DeviceCode, client_id: &str, label: String, at: i64) -> Result<AttemptView, StoreError> {
        let interval_ms = code.interval.unwrap_or(DEFAULT_INTERVAL_SECS).clamp(DEFAULT_INTERVAL_SECS, 60) * 1_000;
        let view = AttemptView {
            attempt_id: crate::gcal_oauth::random_hex_id()?,
            state: AttemptState::Pending,
            user_code: code.user_code,
            verification_uri: code.verification_uri,
            expires_at_ms: at + code.expires_in.clamp(0, MAX_ATTEMPT_MS / 1_000) * 1_000,
            interval_ms,
            account_id: None,
            error: None,
        };
        let mut attempts = self.0.lock().map_err(|_| StoreError)?;
        attempts.retain(|kept| kept.view.expires_at_ms + KEEP_FINISHED_MS > at);
        while attempts.len() >= MAX_PENDING_ATTEMPTS {
            attempts.remove(0);
        }
        attempts.push(Attempt {
            view: view.clone(),
            device_code: code.device_code,
            client_id: client_id.to_owned(),
            label,
            next_poll_ms: at + interval_ms,
            polling: false,
        });
        Ok(view)
    }

    fn with<T>(&self, attempt_id: &str, work: impl FnOnce(&mut Attempt) -> T) -> Result<Option<T>, StoreError> {
        let mut attempts = self.0.lock().map_err(|_| StoreError)?;
        Ok(attempts.iter_mut().find(|kept| kept.view.attempt_id == attempt_id).map(work))
    }

    /// The attempt as it is now, or None when it is unknown, cancelled or long over.
    pub(crate) fn view(&self, attempt_id: &str, at: i64) -> Result<Option<AttemptView>, StoreError> {
        self.with(attempt_id, |kept| {
            if kept.view.state == AttemptState::Pending && !kept.polling && at >= kept.view.expires_at_ms {
                kept.view.state = AttemptState::Expired;
            }
            kept.view.clone()
        })
    }

    pub(crate) fn cancel(&self, attempt_id: &str) -> Result<bool, StoreError> {
        let mut attempts = self.0.lock().map_err(|_| StoreError)?;
        let before = attempts.len();
        attempts.retain(|kept| kept.view.attempt_id != attempt_id);
        Ok(attempts.len() < before)
    }

    /// Hands out the turn to ask GitHub, at most once per interval and to one caller at a time.
    pub(crate) fn turn(&self, attempt_id: &str, at: i64) -> Result<Option<Turn>, StoreError> {
        let turn = self.with(attempt_id, |kept| {
            let due = kept.view.state == AttemptState::Pending
                && !kept.polling
                && at >= kept.next_poll_ms
                && at < kept.view.expires_at_ms;
            due.then(|| {
                kept.polling = true;
                Turn {
                    attempt_id: kept.view.attempt_id.clone(),
                    device_code: kept.device_code.clone(),
                    client_id: kept.client_id.clone(),
                    label: kept.label.clone(),
                }
            })
        })?;
        Ok(turn.flatten())
    }

    /// Asks GitHub once whether the person entered the code. After `SignedIn` the caller saves the
    /// account and calls `finish`; the turn stays taken until then.
    pub(crate) async fn poll(&self, api: &GitHubApi, turn: &Turn) -> Result<Polled, StoreError> {
        let reply: Result<TokenReply, GitHubError> = api
            .sign_in(
                &["login", "oauth", "access_token"],
                &[
                    ("client_id", turn.client_id.as_str()),
                    ("device_code", turn.device_code.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ],
            )
            .await;
        let at = now();
        let mut signed_in = None;
        self.with(&turn.attempt_id, |kept| {
            // An unreachable GitHub is asked again at the next interval.
            kept.next_poll_ms = at + kept.view.interval_ms;
            let reply = reply.unwrap_or_else(|_| TokenReply {
                error: Some("authorization_pending".into()),
                ..TokenReply::default()
            });
            let (state, error) = match reply.error.as_deref() {
                Some("authorization_pending") => (AttemptState::Pending, None),
                Some("slow_down") => {
                    // GitHub adds 5 seconds for each of these, and names the new interval.
                    let asked = reply.interval.unwrap_or(0).clamp(0, 300) * 1_000;
                    kept.view.interval_ms = (kept.view.interval_ms + 5_000).max(asked);
                    kept.next_poll_ms = at + kept.view.interval_ms;
                    (AttemptState::Pending, None)
                }
                Some("expired_token") => (AttemptState::Expired, None),
                Some("access_denied") => (AttemptState::Denied, None),
                Some("device_flow_disabled") => (
                    AttemptState::Failed,
                    Some("The device sign-in is switched off for this GitHub App. Turn it on in the App's settings."),
                ),
                Some(_) => (AttemptState::Failed, Some("GitHub refused this sign-in. Check the App's client ID, then start again.")),
                None => match reply.bundle(&turn.client_id, at) {
                    Some(bundle) => {
                        signed_in = Some(Box::new(bundle));
                        return;
                    }
                    None => (AttemptState::Failed, Some("GitHub sent a sign-in SwarmHub could not read. Start again.")),
                },
            };
            kept.view.state = state;
            kept.view.error = error;
            kept.polling = false;
        })?;
        Ok(signed_in.map_or(Polled::Waiting, Polled::SignedIn))
    }

    /// Whether the person has not cancelled while GitHub was answering.
    pub(crate) fn wanted(&self, turn: &Turn) -> Result<bool, StoreError> {
        Ok(self.with(&turn.attempt_id, |_| ())?.is_some())
    }

    pub(crate) fn finish(
        &self,
        attempt_id: &str,
        state: AttemptState,
        account_id: Option<String>,
        error: Option<&'static str>,
    ) -> Result<(), StoreError> {
        self.with(attempt_id, |kept| {
            kept.view.state = state;
            kept.view.account_id = account_id;
            kept.view.error = error;
            kept.polling = false;
        })?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn make_due(&self, attempt_id: &str) {
        self.with(attempt_id, |kept| kept.next_poll_ms = 0).unwrap().unwrap();
    }
}

// ---- Using and refreshing a token ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthError {
    /// The account cannot sign in again without the person.
    NeedsReconnect,
    GitHub(GitHubError),
    Storage,
}

impl AuthError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::NeedsReconnect => "This GitHub account needs to be reconnected in Integrations.",
            Self::GitHub(error) => error.message(),
            Self::Storage => "The workspace could not use its saved GitHub sign-in.",
        }
    }
}

impl From<ApiError> for AuthError {
    fn from(_: ApiError) -> Self {
        Self::Storage
    }
}

/// Held by whoever refreshes, replaces or removes one account's sign-in, so that none of them undoes another.
pub(crate) fn refresh_lock(account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Mutex::default);
    let mut locks = LOCKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Locks nobody holds or waits for are dropped, so removed accounts leave nothing behind.
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks.entry(account_id.to_owned()).or_default().clone()
}

pub(crate) fn account_exists(history: &History, account_id: &str) -> Result<bool, StoreError> {
    let db = history.db()?;
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM github_accounts WHERE id=?1)", [account_id], |row| row.get(0))?)
}

/// Records that an account cannot sign in until the person reconnects it.
fn needs_reconnect(history: &History, account_id: &str) -> AuthError {
    let marked = history.db().and_then(|db| {
        db.execute(
            "UPDATE github_accounts SET status='needs_reconnect',last_error=?2,updated_ms=?3 WHERE id=?1",
            params![account_id, AuthError::NeedsReconnect.message(), now()],
        )
        .map_err(StoreError::from)
    });
    if marked.is_ok() { AuthError::NeedsReconnect } else { AuthError::Storage }
}

/// A token that works now, refreshed first when it is about to expire.
pub(crate) async fn access_token(
    history: &History,
    vault: &Vault,
    api: &GitHubApi,
    account_id: &str,
) -> Result<String, AuthError> {
    if let Some(bundle) = read_bundle(history, vault, account_id)?
        && bundle.usable(now())
    {
        return Ok(bundle.access_token);
    }
    let (history, vault, api, account_id) = (history.clone(), vault.clone(), api.clone(), account_id.to_owned());
    // A task of its own: a caller that gives up between GitHub's answer and the save would lose the
    // only copy of the new refresh token.
    tokio::spawn(async move { refresh(&history, &vault, &api, &account_id).await })
        .await
        .map_err(|_| AuthError::Storage)?
}

async fn refresh(
    history: &History,
    vault: &Vault,
    api: &GitHubApi,
    account_id: &str,
) -> Result<String, AuthError> {
    let lock = refresh_lock(account_id);
    let _turn = lock.lock().await;
    // Whoever held the lock before may have refreshed already, and spent the token read earlier.
    let Some(bundle) = read_bundle(history, vault, account_id)? else {
        return Err(needs_reconnect(history, account_id));
    };
    if bundle.usable(now()) {
        return Ok(bundle.access_token);
    }
    let (Some(refresh_token), Some(client_id)) = (&bundle.refresh_token, &bundle.client_id) else {
        return Err(needs_reconnect(history, account_id));
    };
    if bundle.refresh_expires_at_ms.is_some_and(|expires| expires <= now()) {
        return Err(needs_reconnect(history, account_id));
    }
    let reply: TokenReply = api
        .sign_in(
            &["login", "oauth", "access_token"],
            &[
                ("client_id", client_id.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
            ],
        )
        .await
        .map_err(AuthError::GitHub)?;
    // This answer is about the token that was sent. It must not bring back an account that was removed
    // meanwhile, nor overwrite or blame a newer sign-in.
    if !account_exists(history, account_id).map_err(|_| AuthError::Storage)? {
        return Err(AuthError::NeedsReconnect);
    }
    match read_bundle(history, vault, account_id)? {
        Some(current) if current.refresh_token == bundle.refresh_token => {}
        Some(current) if current.usable(now()) => return Ok(current.access_token),
        _ => return Err(AuthError::GitHub(GitHubError::Unavailable)),
    }
    if reply.error.is_some() {
        // Spent, expired or revoked. If a reply was lost earlier, this is where it shows.
        return Err(needs_reconnect(history, account_id));
    }
    let Some(renewed) = reply.bundle(client_id, now()) else {
        return Err(needs_reconnect(history, account_id));
    };
    // The old refresh token is spent now. Without this save the pair is gone.
    if save_bundle(history, vault, account_id, &renewed).is_err() {
        return Err(needs_reconnect(history, account_id));
    }
    Ok(renewed.access_token)
}

/// GitHub refused `token`. The account needs its person, unless another request replaced the token meanwhile.
pub(crate) fn refused(history: &History, vault: &Vault, account_id: &str, token: &str) -> AuthError {
    match read_bundle(history, vault, account_id) {
        Ok(Some(bundle)) if bundle.access_token != token => AuthError::GitHub(GitHubError::Unavailable),
        Ok(_) => needs_reconnect(history, account_id),
        Err(_) => AuthError::Storage,
    }
}

#[cfg(test)]
mod tests;
