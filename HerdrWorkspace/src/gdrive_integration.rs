//! Native Google Drive API v3 integration: operator management routes, per-bot grant
//! enforcement, Drive v3 client (list/search/read/export/create_file/create_folder),
//! MCP tool definitions, and `swarmhub-herdr gdrive` CLI.

use crate::{
    ApiError, Workspace,
    core::Failure,
    gdrive_oauth::{
        self, OAuthClientCredentials, TOKEN_URL, VaultTokenPayload, bounded_response_bytes,
        http_client, load_vault_token, redirect_uri_for_port, resolve_credentials,
        store_vault_token, valid_credential, valid_drive_id, valid_label,
    },
    history::{History, StoreError, now},
    vault::Vault,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    response::IntoResponse,
    routing::{get, patch, post, put},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, StatusCode, Url, header};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    io::Read,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";

const MIME_FOLDER: &str = "application/vnd.google-apps.folder";
const MIME_DOC: &str = "application/vnd.google-apps.document";
const MIME_SHEET: &str = "application/vnd.google-apps.spreadsheet";
const MIME_SLIDES: &str = "application/vnd.google-apps.presentation";
const MIME_DRAWING: &str = "application/vnd.google-apps.drawing";

const FILE_LIST_FIELDS: &str =
    "files(id,name,mimeType,size,modifiedTime,webViewLink,parents),nextPageToken";
const FILE_META_FIELDS: &str = "id,name,mimeType,size,modifiedTime,webViewLink,parents,trashed";

pub(crate) const MAX_LIST_LIMIT: usize = 50;
pub(crate) const DEFAULT_LIST_LIMIT: usize = 25;
pub(crate) const MAX_SEARCH_LIMIT: usize = 30;
pub(crate) const DEFAULT_SEARCH_LIMIT: usize = 15;
pub(crate) const DEFAULT_READ_BYTES: usize = 256 * 1024;
pub(crate) const MAX_READ_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_CREATE_BYTES: usize = 2 * 1024 * 1024;

pub(crate) const CLI_USAGE: &str = "Google Drive integration (per-bot grants):
  swarmhub-herdr gdrive list [--account EMAIL|ID] [--folder-id ID] [--limit N]
  swarmhub-herdr gdrive search QUERY [--account EMAIL|ID] [--mime-type MIME] [--limit N]
  swarmhub-herdr gdrive read FILE_ID [--account EMAIL|ID] [--max-bytes N]
  swarmhub-herdr gdrive create-file --name NAME [--content TEXT | --content-file PATH] [--mime-type MIME] [--parent-id ID] [--account EMAIL|ID]
  swarmhub-herdr gdrive create-folder --name NAME [--parent-id ID] [--account EMAIL|ID]";

struct CachedAccessToken {
    value: String,
    expires_at: Instant,
}

static TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedAccessToken>>> = OnceLock::new();

fn token_cache() -> &'static Mutex<HashMap<String, CachedAccessToken>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn evict_cached_token(account_id: &str) {
    if let Ok(mut cache) = token_cache().lock() {
        cache.remove(account_id);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AccountRow {
    pub(crate) id: String,
    pub(crate) email: String,
    pub(crate) label: String,
    pub(crate) scopes: String,
    pub(crate) root_folder_id: Option<String>,
    pub(crate) enabled: bool,
    pub(crate) vault_token_key: String,
    pub(crate) last_sync_ms: Option<i64>,
    pub(crate) last_error: Option<String>,
    pub(crate) created_ms: i64,
    pub(crate) updated_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AccountSummary {
    pub(crate) id: String,
    pub(crate) email: String,
    pub(crate) label: String,
    pub(crate) scopes: String,
    pub(crate) root_folder_id: Option<String>,
    pub(crate) enabled: bool,
    pub(crate) last_sync_ms: Option<i64>,
    pub(crate) last_error: Option<String>,
    pub(crate) created_ms: i64,
    pub(crate) updated_ms: i64,
    pub(crate) grants: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
struct BotSummary {
    id: String,
    name: String,
}

#[derive(Debug, Clone, Serialize)]
struct AccountsResponse {
    oauth_configured: bool,
    oauth_mode: &'static str,
    vault_configured: bool,
    redirect_uri: String,
    bots: Vec<BotSummary>,
    accounts: Vec<AccountSummary>,
}

fn account_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AccountRow> {
    Ok(AccountRow {
        id: row.get(0)?,
        email: row.get(1)?,
        label: row.get(2)?,
        scopes: row.get(3)?,
        root_folder_id: row.get(4)?,
        enabled: row.get::<_, i64>(5)? != 0,
        vault_token_key: row.get(6)?,
        last_sync_ms: row.get(7)?,
        last_error: row.get(8)?,
        created_ms: row.get(9)?,
        updated_ms: row.get(10)?,
    })
}

fn load_account(db: &Connection, id: &str) -> Result<Option<AccountRow>, StoreError> {
    Ok(db
        .query_row(
            "SELECT id, email, label, scopes, root_folder_id, enabled, vault_token_key,
                    last_sync_ms, last_error, created_ms, updated_ms
             FROM gdrive_accounts WHERE id = ?1",
            [id],
            account_from_row,
        )
        .optional()?)
}

fn load_all_accounts(db: &Connection) -> Result<Vec<AccountRow>, StoreError> {
    let mut stmt = db.prepare(
        "SELECT id, email, label, scopes, root_folder_id, enabled, vault_token_key,
                last_sync_ms, last_error, created_ms, updated_ms
         FROM gdrive_accounts ORDER BY created_ms ASC, email ASC",
    )?;
    let rows = stmt
        .query_map([], account_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn load_grants_for_account(
    db: &Connection,
    account_id: &str,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut stmt = db.prepare(
        "SELECT bot_name, access FROM gdrive_bot_grants WHERE account_id = ?1 ORDER BY bot_name COLLATE NOCASE",
    )?;
    let mut grants = BTreeMap::new();
    let rows = stmt.query_map([account_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (bot_name, access) = row?;
        grants.insert(bot_name, access);
    }
    Ok(grants)
}

fn summarize_account(db: &Connection, row: AccountRow) -> Result<AccountSummary, StoreError> {
    let grants = load_grants_for_account(db, &row.id)?;
    Ok(AccountSummary {
        id: row.id,
        email: row.email,
        label: row.label,
        scopes: row.scopes,
        root_folder_id: row.root_folder_id,
        enabled: row.enabled,
        last_sync_ms: row.last_sync_ms,
        last_error: row.last_error,
        created_ms: row.created_ms,
        updated_ms: row.updated_ms,
        grants,
    })
}

fn valid_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn valid_access(access: &str) -> bool {
    matches!(access, "none" | "read" | "read_write")
}

fn valid_mime_type(mime: &str) -> bool {
    !mime.is_empty()
        && mime.len() <= 128
        && mime.contains('/')
        && mime
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+/_-".contains(&b))
}

fn valid_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.trim() == name
        && !name.contains('/')
        && !name.contains('\0')
        && !name.chars().any(char::is_control)
}

/// Escapes a string literal for Google Drive API v3 single-quoted `q` clauses.
pub(crate) fn escape_drive_query_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            continue;
        }
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route("/api/integrations/gdrive/accounts", get(list_accounts))
        .route(
            "/api/integrations/gdrive/accounts/{id}",
            patch(update_account).delete(delete_account),
        )
        .route(
            "/api/integrations/gdrive/accounts/{id}/toggle",
            post(toggle_account),
        )
        .route(
            "/api/integrations/gdrive/accounts/{id}/grants",
            put(update_grants),
        )
        .route(
            "/api/integrations/gdrive/accounts/{id}/test",
            post(test_account),
        )
}

async fn list_accounts(State(w): State<Workspace>) -> Result<impl IntoResponse, ApiError> {
    let creds = resolve_credentials(&w.history, w.vault.as_ref())?;
    let db = w.history.db()?;
    let rows = load_all_accounts(&db)?;
    let mut accounts = Vec::with_capacity(rows.len());
    for row in rows {
        accounts.push(summarize_account(&db, row)?);
    }
    let bots = crate::bots::all(&db)
        .map_err(StoreError::from)?
        .into_iter()
        .map(|bot| BotSummary {
            id: bot.id,
            name: bot.name,
        })
        .collect();
    Ok(Json(AccountsResponse {
        oauth_configured: creds.is_some(),
        oauth_mode: crate::google_oauth_broker::mode(creds.as_ref()),
        vault_configured: w.vault.is_some(),
        redirect_uri: redirect_uri_for_port(w.port),
        bots,
        accounts,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToggleBody {
    enabled: Option<bool>,
}

async fn toggle_account(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    let requested: Option<bool> = if body.is_empty() {
        None
    } else {
        let parsed: ToggleBody = serde_json::from_slice(&body)
            .map_err(|_| Failure::Input("Invalid toggle request body."))?;
        parsed.enabled
    };
    let db = w.history.db()?;
    let account = load_account(&db, &id)?.ok_or(ApiError::NotFound)?;
    let next_enabled = requested.unwrap_or(!account.enabled);
    let ts = now();
    db.execute(
        "UPDATE gdrive_accounts SET enabled = ?2, updated_ms = ?3 WHERE id = ?1",
        params![id, if next_enabled { 1 } else { 0 }, ts],
    )
    .map_err(StoreError::from)?;
    let updated = load_account(&db, &id)?.ok_or(ApiError::NotFound)?;
    Ok(Json(summarize_account(&db, updated)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchAccountBody {
    label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    root_folder_id: Option<Option<String>>,
}

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

async fn update_account(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<PatchAccountBody>,
) -> Result<impl IntoResponse, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    let db = w.history.db()?;
    let existing = load_account(&db, &id)?.ok_or(ApiError::NotFound)?;
    let next_label = match body.label {
        Some(raw) => {
            let trimmed = raw.trim().to_owned();
            if !valid_label(&trimmed) {
                return Err(Failure::Input(
                    "Account label must be at most 80 characters with no control characters.",
                )
                .into());
            }
            trimmed
        }
        None => existing.label,
    };
    let next_root = match body.root_folder_id {
        None => existing.root_folder_id,
        Some(None) => None,
        Some(Some(raw)) => {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                None
            } else if valid_drive_id(&trimmed) {
                Some(trimmed)
            } else {
                return Err(Failure::Input(
                    "`root_folder_id` must be a valid Google Drive folder ID.",
                )
                .into());
            }
        }
    };
    let ts = now();
    db.execute(
        "UPDATE gdrive_accounts SET label = ?2, root_folder_id = ?3, updated_ms = ?4 WHERE id = ?1",
        params![id, next_label, next_root, ts],
    )
    .map_err(StoreError::from)?;
    let updated = load_account(&db, &id)?.ok_or(ApiError::NotFound)?;
    Ok(Json(summarize_account(&db, updated)?))
}

pub(crate) fn disconnect_account(
    history: &History,
    vault: Option<&Vault>,
    id: &str,
) -> Result<bool, ApiError> {
    if !valid_account_id(id) {
        return Ok(false);
    }
    let account = {
        let db = history.db()?;
        load_account(&db, id)?
    };
    let Some(account) = account else {
        return Ok(false);
    };
    if let Some(vault) = vault {
        vault.remove_connector(history, &account.vault_token_key)?;
    }
    evict_cached_token(&account.id);
    let mut db = history.db()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    tx.execute("DELETE FROM gdrive_bot_grants WHERE account_id = ?1", [&account.id])
        .map_err(StoreError::from)?;
    tx.execute("DELETE FROM gdrive_accounts WHERE id = ?1", [&account.id])
        .map_err(StoreError::from)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(true)
}

async fn delete_account(
    State(w): State<Workspace>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    if !disconnect_account(&w.history, w.vault.as_ref(), &id)? {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({ "deleted": true, "id": id })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateGrantsBody {
    grants: BTreeMap<String, String>,
}

async fn update_grants(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<UpdateGrantsBody>,
) -> Result<impl IntoResponse, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    for (bot_name, access) in &body.grants {
        let trimmed = bot_name.trim();
        if trimmed.is_empty() || trimmed.len() > 120 || trimmed.chars().any(char::is_control) {
            return Err(Failure::Input("Bot name in grants map is invalid.").into());
        }
        if !valid_access(access) {
            return Err(Failure::Input("Grant access must be 'none', 'read', or 'read_write'.").into());
        }
    }
    let mut db = w.history.db()?;
    if load_account(&db, &id)?.is_none() {
        return Err(ApiError::NotFound);
    }
    let ts = now();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    for (bot_name, access) in body.grants {
        let trimmed = bot_name.trim().to_owned();
        tx.execute(
            "INSERT INTO gdrive_bot_grants (account_id, bot_name, access, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id, bot_name) DO UPDATE SET
                 bot_name = excluded.bot_name,
                 access = excluded.access,
                 updated_ms = excluded.updated_ms",
            params![id, trimmed, access, ts],
        )
        .map_err(StoreError::from)?;
    }
    tx.execute("UPDATE gdrive_accounts SET updated_ms = ?2 WHERE id = ?1", params![id, ts])
        .map_err(StoreError::from)?;
    tx.commit().map_err(StoreError::from)?;
    let updated = load_account(&db, &id)?.ok_or(ApiError::NotFound)?;
    Ok(Json(summarize_account(&db, updated)?))
}

async fn test_account(
    State(w): State<Workspace>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    if !valid_account_id(&id) {
        return Err(ApiError::NotFound);
    }
    let account = {
        let db = w.history.db()?;
        load_account(&db, &id)?.ok_or(ApiError::NotFound)?
    };
    let vault = w.vault.as_ref().ok_or(ApiError::Conflict(
        "Configure the SwarmHub Vault before testing Google Drive.",
    ))?;
    let creds = resolve_credentials(&w.history, Some(vault))?.ok_or(Failure::Input(
        "Google OAuth client credentials are not configured.",
    ))?;
    let api = DriveApiClient::production()?;
    match api.test_connection(&w.history, vault, &creds, &account).await {
        Ok(about) => {
            let ts = now();
            if let Ok(db) = w.history.db() {
                let _ = db.execute(
                    "UPDATE gdrive_accounts SET last_sync_ms = ?2, last_error = NULL, updated_ms = ?2 WHERE id = ?1",
                    params![account.id, ts],
                );
            }
            Ok(Json(json!({
                "ok": true,
                "email": about.user.email_address,
                "display_name": about.user.display_name,
                "last_sync_ms": ts,
            })))
        }
        Err(error) => {
            let ts = now();
            if let Ok(db) = w.history.db() {
                let _ = db.execute(
                    "UPDATE gdrive_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1",
                    params![account.id, error, ts],
                );
            }
            Ok(Json(json!({
                "ok": false,
                "error": error,
                "last_sync_ms": account.last_sync_ms,
            })))
        }
    }
}

// ---------------------------------------------------------------------------
// Google Drive API v3 Client
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct DriveApiClient {
    client: Client,
    token_url: Url,
    drive_base: Url,
    upload_base: Url,
}

#[derive(Debug, Deserialize)]
struct RefreshResponse {
    scope: Option<String>,
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriveAboutResponse {
    pub(crate) user: DriveAboutUser,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriveAboutUser {
    pub(crate) email_address: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriveFile {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) mime_type: String,
    #[serde(default)]
    pub(crate) size: Option<String>,
    #[serde(default)]
    pub(crate) modified_time: Option<String>,
    #[serde(default)]
    pub(crate) web_view_link: Option<String>,
    #[serde(default)]
    pub(crate) parents: Vec<String>,
    #[serde(default)]
    pub(crate) trashed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFileList {
    #[serde(default)]
    files: Vec<DriveFile>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ReadFileResult {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) mime_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exported_as: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) modified_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) web_view_link: Option<String>,
    pub(crate) bytes: usize,
    pub(crate) truncated: bool,
    pub(crate) binary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content: Option<String>,
}

impl DriveApiClient {
    pub(crate) fn production() -> Result<Self, ApiError> {
        Ok(Self {
            client: http_client(true)?,
            token_url: Url::parse(TOKEN_URL).expect("fixed token URL"),
            drive_base: Url::parse(DRIVE_API_BASE).expect("fixed Drive API base"),
            upload_base: Url::parse(DRIVE_UPLOAD_BASE).expect("fixed Drive upload base"),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            client: http_client(false).unwrap(),
            token_url: Url::parse(&format!("{base}/token")).unwrap(),
            drive_base: Url::parse(&format!("{base}/drive/v3")).unwrap(),
            upload_base: Url::parse(&format!("{base}/upload/drive/v3")).unwrap(),
        }
    }

    fn endpoint(&self, base: &Url, segments: &[&str]) -> Result<Url, String> {
        let mut url = base.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| "Invalid Google Drive endpoint URL.".to_owned())?;
            for seg in segments {
                path.push(seg);
            }
        }
        Ok(url)
    }

    async fn obtain_access_token(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
        force_refresh: bool,
    ) -> Result<String, String> {
        if !force_refresh {
            if let Ok(cache) = token_cache().lock() {
                if let Some(entry) = cache
                    .get(&account.id)
                    .filter(|entry| entry.expires_at > Instant::now())
                {
                    return Ok(entry.value.clone());
                }
            }
        }

        let stored = load_vault_token(vault, history, &account.vault_token_key)
            .map_err(|_| "Could not read Google Drive credentials from Vault.".to_owned())?
            .ok_or_else(|| {
                format!(
                    "Google Drive tokens for {} are missing from Vault. Reconnect the account.",
                    account.email
                )
            })?;

        let now_ms = now();
        if !force_refresh {
            if let (Some(access), Some(exp)) = (&stored.access_token, stored.expires_at_ms) {
                if valid_credential(access) && exp > now_ms + 60_000 {
                    let ttl_secs = ((exp - now_ms) / 1000).clamp(1, 3600) as u64;
                    if let Ok(mut cache) = token_cache().lock() {
                        cache.insert(
                            account.id.clone(),
                            CachedAccessToken {
                                value: access.clone(),
                                expires_at: Instant::now() + Duration::from_secs(ttl_secs),
                            },
                        );
                    }
                    return Ok(access.clone());
                }
            }
        }

        let resp = creds.refresh(&self.client, self.token_url.as_str(),
            &stored.issuer, &stored.refresh_token)?
            .send()
            .await
            .map_err(|_| "Could not reach Google OAuth token endpoint.".to_owned())?;
        if !resp.status().is_success() {
            return Err(format!(
                "Google Drive token refresh failed (HTTP {}). Reconnect {}.",
                resp.status().as_u16(),
                account.email
            ));
        }
        let (body, truncated) = bounded_response_bytes(resp, 32 * 1024).await?;
        if truncated {
            return Err("Google OAuth refresh response was unexpectedly large.".into());
        }
        let refreshed: RefreshResponse = serde_json::from_slice(&body)
            .map_err(|_| "Could not decode Google OAuth refresh response.".to_owned())?;
        if !valid_credential(&refreshed.access_token) {
            return Err("Google returned an invalid refreshed access token.".into());
        }

        let ttl_secs = refreshed
            .expires_in
            .unwrap_or(3600)
            .saturating_sub(60)
            .clamp(30, 3600);
        let consent = crate::google_scopes::Grant::Drive {
            write: account.scopes == "read_write",
        }.validate(refreshed.scope.as_deref());
        if consent.is_err() {
            evict_cached_token(&account.id);
        }
        let rotation = refreshed.refresh_token.filter(|token| token != &stored.refresh_token);
        if rotation.as_deref().is_some_and(|token| !valid_credential(token)) {
            return Err("Google returned an invalid Drive refresh token.".into());
        }
        let rotated = rotation.is_some();
        let mut next_payload = VaultTokenPayload {
            issuer: creds.issuer(),
            refresh_token: rotation.unwrap_or(stored.refresh_token),
            access_token: consent.is_ok().then(|| refreshed.access_token.clone()),
            expires_at_ms: Some(now() + (ttl_secs as i64) * 1000),
        };
        if store_vault_token(vault, history, &account.vault_token_key, &next_payload).is_err() && rotated {
            // A large access token can put the bundle over Vault's size limit.
            next_payload.access_token = None;
            next_payload.expires_at_ms = None;
            store_vault_token(vault, history, &account.vault_token_key, &next_payload)
                .map_err(|_| "Could not save rotated Google Drive refresh token to Vault. Reconnect Drive.")?;
        }
        consent?;
        if let Ok(mut cache) = token_cache().lock() {
            cache.insert(
                account.id.clone(),
                CachedAccessToken {
                    value: refreshed.access_token.clone(),
                    expires_at: Instant::now() + Duration::from_secs(ttl_secs),
                },
            );
        }
        Ok(refreshed.access_token)
    }

    async fn authed_get(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
        url: Url,
    ) -> Result<reqwest::Response, String> {
        for attempt in 0..=1 {
            let token = self
                .obtain_access_token(history, vault, creds, account, attempt == 1)
                .await?;
            let resp = self
                .client
                .get(url.clone())
                .bearer_auth(&token)
                .header(header::ACCEPT_ENCODING, "identity")
                .send()
                .await
                .map_err(|_| "Could not reach Google Drive API.".to_owned())?;
            if resp.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                evict_cached_token(&account.id);
                continue;
            }
            return Ok(resp);
        }
        Err("Google Drive authorization failed.".into())
    }

    async fn authed_post(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
        url: Url,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<reqwest::Response, String> {
        for attempt in 0..=1 {
            let token = self
                .obtain_access_token(history, vault, creds, account, attempt == 1)
                .await?;
            let resp = self
                .client
                .post(url.clone())
                .bearer_auth(&token)
                .header(header::CONTENT_TYPE, content_type)
                .body(body.clone())
                .send()
                .await
                .map_err(|_| "Could not reach Google Drive API.".to_owned())?;
            if resp.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                evict_cached_token(&account.id);
                continue;
            }
            return Ok(resp);
        }
        Err("Google Drive authorization failed.".into())
    }

    pub(crate) async fn test_connection(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
    ) -> Result<DriveAboutResponse, String> {
        // Force a refresh to confirm the Vault refresh token is still valid.
        let token = self
            .obtain_access_token(history, vault, creds, account, true)
            .await?;
        let mut url = self.endpoint(&self.drive_base, &["about"])?;
        url.query_pairs_mut()
            .append_pair("fields", "user(emailAddress,displayName)");
        let resp = self
            .client
            .get(url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|_| "Could not reach Google Drive API.".to_owned())?;
        if !resp.status().is_success() {
            return Err(format!(
                "Google Drive /about check failed (HTTP {}).",
                resp.status().as_u16()
            ));
        }
        let (bytes, truncated) = bounded_response_bytes(resp, 32 * 1024).await?;
        if truncated {
            return Err("Google Drive /about response exceeded size limit.".into());
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| "Could not decode Google Drive /about response.".to_owned())
    }

    pub(crate) async fn list_files(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
        folder_id: Option<&str>,
        limit: Option<usize>,
    ) -> Result<(String, Vec<DriveFile>, bool), String> {
        let folder = match folder_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some("root") => "root".to_owned(),
            Some(id) if valid_drive_id(id) => id.to_owned(),
            Some(_) => return Err("Invalid `folder_id`.".into()),
            None => account
                .root_folder_id
                .clone()
                .unwrap_or_else(|| "root".to_owned()),
        };
        let page_size = limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, MAX_LIST_LIMIT);
        let q = format!("'{}' in parents and trashed = false", escape_drive_query_literal(&folder));
        let mut url = self.endpoint(&self.drive_base, &["files"])?;
        url.query_pairs_mut()
            .append_pair("q", &q)
            .append_pair("pageSize", &page_size.to_string())
            .append_pair("fields", FILE_LIST_FIELDS)
            .append_pair("orderBy", "folder,name")
            .append_pair("supportsAllDrives", "true")
            .append_pair("includeItemsFromAllDrives", "true");

        let resp = self.authed_get(history, vault, creds, account, url).await?;
        if !resp.status().is_success() {
            return Err(format!(
                "Google Drive list failed (HTTP {}).",
                resp.status().as_u16()
            ));
        }
        let (bytes, _) = bounded_response_bytes(resp, 512 * 1024).await?;
        let parsed: DriveFileList = serde_json::from_slice(&bytes)
            .map_err(|_| "Could not decode Google Drive listing.".to_owned())?;
        Ok((folder, parsed.files, parsed.next_page_token.is_some()))
    }

    pub(crate) async fn search_files(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
        query: &str,
        mime_type: Option<&str>,
        limit: Option<usize>,
    ) -> Result<(Vec<DriveFile>, bool), String> {
        let trimmed = query.trim();
        if trimmed.is_empty() || trimmed.len() > 256 {
            return Err("`query` must be 1 to 256 characters.".into());
        }
        let escaped = escape_drive_query_literal(trimmed);
        if escaped.is_empty() {
            return Err("`query` contains no searchable characters.".into());
        }
        let mut q = format!(
            "trashed = false and (name contains '{escaped}' or fullText contains '{escaped}')"
        );
        if let Some(mime) = mime_type.map(str::trim).filter(|s| !s.is_empty()) {
            if !valid_mime_type(mime) {
                return Err("Invalid `mime_type` filter.".into());
            }
            q.push_str(&format!(
                " and mimeType = '{}'",
                escape_drive_query_literal(mime)
            ));
        }
        let page_size = limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT);
        let mut url = self.endpoint(&self.drive_base, &["files"])?;
        url.query_pairs_mut()
            .append_pair("q", &q)
            .append_pair("pageSize", &page_size.to_string())
            .append_pair("fields", FILE_LIST_FIELDS)
            .append_pair("supportsAllDrives", "true")
            .append_pair("includeItemsFromAllDrives", "true");

        let resp = self.authed_get(history, vault, creds, account, url).await?;
        if !resp.status().is_success() {
            return Err(format!(
                "Google Drive search failed (HTTP {}).",
                resp.status().as_u16()
            ));
        }
        let (bytes, _) = bounded_response_bytes(resp, 512 * 1024).await?;
        let parsed: DriveFileList = serde_json::from_slice(&bytes)
            .map_err(|_| "Could not decode Google Drive search results.".to_owned())?;
        Ok((parsed.files, parsed.next_page_token.is_some()))
    }

    pub(crate) async fn read_file(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
        file_id: &str,
        max_bytes: Option<usize>,
    ) -> Result<ReadFileResult, String> {
        let file_id = file_id.trim();
        if !valid_drive_id(file_id) {
            return Err("Invalid `file_id`.".into());
        }
        let cap = max_bytes
            .unwrap_or(DEFAULT_READ_BYTES)
            .clamp(1024, MAX_READ_BYTES);

        let mut meta_url = self.endpoint(&self.drive_base, &["files", file_id])?;
        meta_url
            .query_pairs_mut()
            .append_pair("fields", FILE_META_FIELDS)
            .append_pair("supportsAllDrives", "true");
        let meta_resp = self
            .authed_get(history, vault, creds, account, meta_url)
            .await?;
        if meta_resp.status() == StatusCode::NOT_FOUND {
            return Err("Google Drive file not found.".into());
        }
        if !meta_resp.status().is_success() {
            return Err(format!(
                "Could not read file metadata from Google Drive (HTTP {}).",
                meta_resp.status().as_u16()
            ));
        }
        let (meta_bytes, _) = bounded_response_bytes(meta_resp, 64 * 1024).await?;
        let meta: DriveFile = serde_json::from_slice(&meta_bytes)
            .map_err(|_| "Could not decode Google Drive file metadata.".to_owned())?;
        if meta.trashed {
            return Err("Google Drive file is in the trash.".into());
        }
        if meta.mime_type == MIME_FOLDER {
            return Err(format!(
                "'{}' is a folder, not a file. Use gdrive_list with folder_id='{}' instead.",
                meta.name, meta.id
            ));
        }

        let export_targets: &[&str] = match meta.mime_type.as_str() {
            MIME_DOC => &["text/markdown", "text/plain"],
            MIME_SHEET => &["text/csv"],
            MIME_SLIDES => &["text/plain"],
            MIME_DRAWING => &["image/svg+xml"],
            _ => &[],
        };

        let (bytes, truncated, exported_as) = if !export_targets.is_empty() {
            let mut last_status = StatusCode::BAD_REQUEST;
            let mut result: Option<(Vec<u8>, bool, String)> = None;
            for target_mime in export_targets {
                let mut export_url =
                    self.endpoint(&self.drive_base, &["files", file_id, "export"])?;
                export_url
                    .query_pairs_mut()
                    .append_pair("mimeType", target_mime);
                let resp = self
                    .authed_get(history, vault, creds, account, export_url)
                    .await?;
                if resp.status().is_success() {
                    let (data, trunc) = bounded_response_bytes(resp, cap).await?;
                    result = Some((data, trunc, (*target_mime).to_owned()));
                    break;
                }
                last_status = resp.status();
            }
            let Some((data, trunc, mime)) = result else {
                return Err(format!(
                    "Could not export Google Workspace file (HTTP {}).",
                    last_status.as_u16()
                ));
            };
            (data, trunc, Some(mime))
        } else {
            // Avoid downloading obviously huge binary files into memory.
            if let Some(declared) = meta.size.as_deref().and_then(|s| s.parse::<u64>().ok()) {
                if declared > (MAX_READ_BYTES as u64) * 4 && is_likely_binary(&meta.mime_type) {
                    return Ok(ReadFileResult {
                        id: meta.id,
                        name: meta.name,
                        mime_type: meta.mime_type,
                        exported_as: None,
                        modified_time: meta.modified_time,
                        web_view_link: meta.web_view_link,
                        bytes: declared.min(usize::MAX as u64) as usize,
                        truncated: true,
                        binary: true,
                        content: None,
                    });
                }
            }
            let mut dl_url = self.endpoint(&self.drive_base, &["files", file_id])?;
            dl_url
                .query_pairs_mut()
                .append_pair("alt", "media")
                .append_pair("supportsAllDrives", "true");
            let resp = self
                .authed_get(history, vault, creds, account, dl_url)
                .await?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Could not download Google Drive file (HTTP {}).",
                    resp.status().as_u16()
                ));
            }
            let (data, trunc) = bounded_response_bytes(resp, cap).await?;
            (data, trunc, None)
        };

        let is_binary_mime = is_likely_binary(exported_as.as_deref().unwrap_or(&meta.mime_type));
        let (binary, content) = if is_binary_mime {
            (true, None)
        } else {
            match std::str::from_utf8(&bytes) {
                Ok(text) => (false, Some(text.to_owned())),
                Err(_) if truncated => {
                    // May have sliced in the middle of a multi-byte UTF-8 sequence at cap.
                    let valid_up_to = std::str::from_utf8(&bytes)
                        .err()
                        .map(|e| e.valid_up_to())
                        .unwrap_or(0);
                    if valid_up_to > 0 && valid_up_to + 4 >= bytes.len() {
                        (false, Some(String::from_utf8_lossy(&bytes[..valid_up_to]).into_owned()))
                    } else {
                        (true, None)
                    }
                }
                Err(_) => (true, None),
            }
        };

        Ok(ReadFileResult {
            id: meta.id,
            name: meta.name,
            mime_type: meta.mime_type,
            exported_as,
            modified_time: meta.modified_time,
            web_view_link: meta.web_view_link,
            bytes: bytes.len(),
            truncated,
            binary,
            content,
        })
    }

    pub(crate) async fn create_file(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
        name: &str,
        content: &str,
        mime_type: Option<&str>,
        parent_id: Option<&str>,
    ) -> Result<DriveFile, String> {
        let name = name.trim();
        if !valid_filename(name) {
            return Err("Invalid file `name`.".into());
        }
        if content.len() > MAX_CREATE_BYTES {
            return Err(format!(
                "File content exceeds the {} byte limit.",
                MAX_CREATE_BYTES
            ));
        }
        let mime = mime_type
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("text/plain");
        if !valid_mime_type(mime) {
            return Err("Invalid `mime_type`.".into());
        }
        let parent = resolve_parent_id(parent_id, account.root_folder_id.as_deref())?;

        let mut metadata = json!({
            "name": name,
            "mimeType": mime,
        });
        if let Some(parent) = parent {
            metadata["parents"] = json!([parent]);
        }

        let mut rand_bytes = [0u8; 16];
        SystemRandom::new()
            .fill(&mut rand_bytes)
            .map_err(|_| "Could not generate multipart boundary.".to_owned())?;
        let boundary = format!("swarmhub_gdrive_{}", URL_SAFE_NO_PAD.encode(rand_bytes));

        let mut body = Vec::with_capacity(content.len() + 512);
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
        body.extend_from_slice(metadata.to_string().as_bytes());
        body.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
        body.extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
        body.extend_from_slice(content.as_bytes());
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let mut url = self.endpoint(&self.upload_base, &["files"])?;
        url.query_pairs_mut()
            .append_pair("uploadType", "multipart")
            .append_pair("fields", FILE_META_FIELDS)
            .append_pair("supportsAllDrives", "true");

        let content_type = format!("multipart/related; boundary={boundary}");
        let resp = self
            .authed_post(history, vault, creds, account, url, &content_type, body)
            .await?;
        if !resp.status().is_success() {
            return Err(format!(
                "Google Drive file creation failed (HTTP {}).",
                resp.status().as_u16()
            ));
        }
        let (bytes, _) = bounded_response_bytes(resp, 64 * 1024).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| "Could not decode created Google Drive file response.".to_owned())
    }

    pub(crate) async fn create_folder(
        &self,
        history: &History,
        vault: &Vault,
        creds: &OAuthClientCredentials,
        account: &AccountRow,
        name: &str,
        parent_id: Option<&str>,
    ) -> Result<DriveFile, String> {
        let name = name.trim();
        if !valid_filename(name) {
            return Err("Invalid folder `name`.".into());
        }
        let parent = resolve_parent_id(parent_id, account.root_folder_id.as_deref())?;
        let mut metadata = json!({
            "name": name,
            "mimeType": MIME_FOLDER,
        });
        if let Some(parent) = parent {
            metadata["parents"] = json!([parent]);
        }

        let mut url = self.endpoint(&self.drive_base, &["files"])?;
        url.query_pairs_mut()
            .append_pair("fields", FILE_META_FIELDS)
            .append_pair("supportsAllDrives", "true");
        let resp = self
            .authed_post(
                history,
                vault,
                creds,
                account,
                url,
                "application/json; charset=UTF-8",
                metadata.to_string().into_bytes(),
            )
            .await?;
        if !resp.status().is_success() {
            return Err(format!(
                "Google Drive folder creation failed (HTTP {}).",
                resp.status().as_u16()
            ));
        }
        let (bytes, _) = bounded_response_bytes(resp, 64 * 1024).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| "Could not decode created Google Drive folder response.".to_owned())
    }
}

fn resolve_parent_id(
    requested: Option<&str>,
    account_root: Option<&str>,
) -> Result<Option<String>, String> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some("root") => Ok(Some("root".to_owned())),
        Some(id) if valid_drive_id(id) => Ok(Some(id.to_owned())),
        Some(_) => Err("Invalid `parent_id`.".into()),
        None => Ok(account_root.map(str::to_owned)),
    }
}

fn is_likely_binary(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("text/") {
        return false;
    }
    if matches!(
        lower.as_str(),
        "application/json"
            | "application/xml"
            | "application/javascript"
            | "application/x-yaml"
            | "application/yaml"
            | "application/toml"
            | "application/csv"
            | "image/svg+xml"
    ) || lower.ends_with("+json")
        || lower.ends_with("+xml")
    {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Per-Bot Grant Enforcement & Bot-Callable Command / MCP / CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Command {
    GdriveList {
        #[serde(default)]
        account: Option<String>,
        #[serde(default)]
        folder_id: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    GdriveSearch {
        #[serde(default)]
        account: Option<String>,
        query: String,
        #[serde(default)]
        mime_type: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    GdriveRead {
        #[serde(default)]
        account: Option<String>,
        file_id: String,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    GdriveCreateFile {
        #[serde(default)]
        account: Option<String>,
        name: String,
        content: String,
        #[serde(default)]
        mime_type: Option<String>,
        #[serde(default)]
        parent_id: Option<String>,
    },
    GdriveCreateFolder {
        #[serde(default)]
        account: Option<String>,
        name: String,
        #[serde(default)]
        parent_id: Option<String>,
    },
}

impl Command {
    pub(crate) fn requires_write(&self) -> bool {
        matches!(self, Command::GdriveCreateFile { .. } | Command::GdriveCreateFolder { .. })
    }

    pub(crate) fn account_selector(&self) -> Option<&str> {
        match self {
            Command::GdriveList { account, .. }
            | Command::GdriveSearch { account, .. }
            | Command::GdriveRead { account, .. }
            | Command::GdriveCreateFile { account, .. }
            | Command::GdriveCreateFolder { account, .. } => account.as_deref(),
        }
    }

    pub(crate) fn parse_mcp(tool_name: &str, args: &Value) -> Result<Self, String> {
        let Some(map) = args.as_object() else {
            return Err("Tool arguments must be a JSON object.".into());
        };
        let mut tagged = map.clone();
        tagged.insert("tool".into(), json!(tool_name));
        serde_json::from_value(Value::Object(tagged))
            .map_err(|error| format!("Invalid arguments for `{tool_name}`: {error}"))
    }
}

pub(crate) fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "gdrive_list",
            "description": "List files and folders in a connected Google Drive account that this bot has been granted access to. Defaults to the account's configured root folder (or Drive root). Limit is capped at 50.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional account email, label, or ID (required only when this bot has access to multiple Drive accounts)." },
                    "folder_id": { "type": "string", "description": "Optional Google Drive folder ID (defaults to the account's root folder or 'root')." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum items to return (default 25, max 50)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gdrive_search",
            "description": "Search files in a connected Google Drive account by name or full text. Limit is capped at 30.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query text to match against file names and contents." },
                    "account": { "type": "string", "description": "Optional account email, label, or ID." },
                    "mime_type": { "type": "string", "description": "Optional MIME type filter (e.g. 'application/vnd.google-apps.document')." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Maximum items to return (default 15, max 30)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gdrive_read",
            "description": "Read a Google Drive file's metadata and text content. Automatically exports Google Docs to markdown/plain text, Sheets to CSV, and Slides to plain text. Content size is bounded.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file_id": { "type": "string", "description": "Google Drive file ID to read." },
                    "account": { "type": "string", "description": "Optional account email, label, or ID." },
                    "max_bytes": { "type": "integer", "minimum": 1024, "maximum": 2097152, "description": "Maximum content bytes to return (default 262144, max 2097152)." }
                },
                "required": ["file_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gdrive_create_file",
            "description": "Create a new text, markdown, JSON, CSV, or PDF file in Google Drive. Requires both 'read_write' bot grant and a Read & Write Drive account connection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Filename (e.g. 'notes.md')." },
                    "content": { "type": "string", "description": "File content to upload." },
                    "mime_type": { "type": "string", "description": "MIME type (default 'text/plain'; e.g. 'text/markdown', 'application/json', 'application/pdf')." },
                    "parent_id": { "type": "string", "description": "Optional parent folder ID (defaults to the account's root folder)." },
                    "account": { "type": "string", "description": "Optional account email, label, or ID." }
                },
                "required": ["name", "content"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "gdrive_create_folder",
            "description": "Create a new folder in Google Drive. Requires both 'read_write' bot grant and a Read & Write Drive account connection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Folder name." },
                    "parent_id": { "type": "string", "description": "Optional parent folder ID (defaults to the account's root folder)." },
                    "account": { "type": "string", "description": "Optional account email, label, or ID." }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
    ]
}

fn bot_grant_for(db: &Connection, account_id: &str, bot_name: &str) -> Result<String, StoreError> {
    let found: Option<String> = db
        .query_row(
            "SELECT access FROM gdrive_bot_grants
             WHERE account_id = ?1 AND bot_name = ?2 COLLATE NOCASE",
            params![account_id, bot_name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.unwrap_or_else(|| "none".to_owned()))
}

/// Strictly authorizes `bot_name` against `gdrive_accounts` and `gdrive_bot_grants`.
pub(crate) fn authorize_bot_account(
    db: &Connection,
    bot_name: &str,
    account_selector: Option<&str>,
    require_write: bool,
) -> Result<AccountRow, String> {
    let all = load_all_accounts(db)
        .map_err(|_| "Could not read Google Drive accounts from workspace database.".to_owned())?;

    if let Some(selector) = account_selector.map(str::trim).filter(|s| !s.is_empty()) {
        let account = all
            .into_iter()
            .find(|a| {
                a.id.eq_ignore_ascii_case(selector)
                    || a.email.eq_ignore_ascii_case(selector)
                    || (!a.label.is_empty() && a.label.eq_ignore_ascii_case(selector))
            })
            .ok_or_else(|| format!("No Google Drive account matches '{selector}'."))?;
        if !account.enabled {
            return Err(format!(
                "Google Drive account '{}' is currently disabled.",
                account.email
            ));
        }
        let grant = bot_grant_for(db, &account.id, bot_name)
            .map_err(|_| "Could not verify Google Drive bot grant.".to_owned())?;
        return check_grant_and_scope(bot_name, account, &grant, require_write);
    }

    let mut granted_any = Vec::new();
    let mut granted_write = Vec::new();
    for account in all {
        if !account.enabled {
            continue;
        }
        let grant = bot_grant_for(db, &account.id, bot_name)
            .map_err(|_| "Could not verify Google Drive bot grant.".to_owned())?;
        if grant == "read" || grant == "read_write" {
            if grant == "read_write" && account.scopes == "read_write" {
                granted_write.push(account.clone());
            }
            granted_any.push((account, grant));
        }
    }

    if require_write {
        match granted_write.len() {
            0 => {
                if let Some((first, grant)) = granted_any.first() {
                    return check_grant_and_scope(bot_name, first.clone(), grant, true);
                }
                Err(format!(
                    "Bot '{bot_name}' does not have Google Drive write access. Ask the person to enable a Read & Write Google Drive grant in Settings → Integrations."
                ))
            }
            1 => Ok(granted_write.into_iter().next().unwrap()),
            _ => {
                let choices = granted_write
                    .iter()
                    .map(|a| a.email.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "Multiple writable Google Drive accounts are available ({choices}). Pass `account` to select one."
                ))
            }
        }
    } else {
        match granted_any.len() {
            0 => Err(format!(
                "Bot '{bot_name}' does not have Google Drive access. Ask the person to grant access in Settings → Integrations."
            )),
            1 => Ok(granted_any.into_iter().next().unwrap().0),
            _ => {
                let choices = granted_any
                    .iter()
                    .map(|(a, _)| a.email.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "Multiple Google Drive accounts are available ({choices}). Pass `account` to select one."
                ))
            }
        }
    }
}

fn check_grant_and_scope(
    bot_name: &str,
    account: AccountRow,
    grant: &str,
    require_write: bool,
) -> Result<AccountRow, String> {
    match grant {
        "read_write" => {
            if require_write && account.scopes != "read_write" {
                return Err(format!(
                    "Google Drive account '{}' was connected as read-only. Reconnect it with Read & Write access to create files or folders.",
                    account.email
                ));
            }
            Ok(account)
        }
        "read" => {
            if require_write {
                return Err(format!(
                    "Bot '{bot_name}' only has read-only access to Google Drive account '{}'.",
                    account.email
                ));
            }
            Ok(account)
        }
        _ => Err(format!(
            "Bot '{bot_name}' does not have Google Drive access to '{}'.",
            account.email
        )),
    }
}

pub(crate) async fn execute_bot_command(
    history: &History,
    vault: Option<&Vault>,
    creds: Option<&OAuthClientCredentials>,
    api: &DriveApiClient,
    bot_name: &str,
    command: Command,
) -> Result<String, String> {
    let account = {
        let db = history
            .db()
            .map_err(|_| "Could not open workspace database.".to_owned())?;
        authorize_bot_account(&db, bot_name, command.account_selector(), command.requires_write())?
    };

    let vault = vault.ok_or_else(|| "SwarmHub Vault is not configured.".to_owned())?;
    let creds = creds.ok_or_else(|| {
        "Google OAuth client credentials are not configured on this workspace.".to_owned()
    })?;

    let result = match command {
        Command::GdriveList {
            folder_id, limit, ..
        } => {
            let (folder, files, has_more) = api
                .list_files(history, vault, creds, &account, folder_id.as_deref(), limit)
                .await?;
            json!({
                "account": account.email,
                "folder_id": folder,
                "files": files,
                "has_more": has_more,
            })
        }
        Command::GdriveSearch {
            query,
            mime_type,
            limit,
            ..
        } => {
            let (files, has_more) = api
                .search_files(
                    history,
                    vault,
                    creds,
                    &account,
                    &query,
                    mime_type.as_deref(),
                    limit,
                )
                .await?;
            json!({
                "account": account.email,
                "query": query,
                "files": files,
                "has_more": has_more,
            })
        }
        Command::GdriveRead {
            file_id, max_bytes, ..
        } => {
            let read = api
                .read_file(history, vault, creds, &account, &file_id, max_bytes)
                .await?;
            json!({
                "account": account.email,
                "file": read,
            })
        }
        Command::GdriveCreateFile {
            name,
            content,
            mime_type,
            parent_id,
            ..
        } => {
            let created = api
                .create_file(
                    history,
                    vault,
                    creds,
                    &account,
                    &name,
                    &content,
                    mime_type.as_deref(),
                    parent_id.as_deref(),
                )
                .await?;
            json!({
                "account": account.email,
                "created": created,
            })
        }
        Command::GdriveCreateFolder {
            name, parent_id, ..
        } => {
            let created = api
                .create_folder(
                    history,
                    vault,
                    creds,
                    &account,
                    &name,
                    parent_id.as_deref(),
                )
                .await?;
            json!({
                "account": account.email,
                "created": created,
            })
        }
    };

    if let Ok(db) = history.db() {
        let ts = now();
        let _ = db.execute(
            "UPDATE gdrive_accounts SET last_sync_ms = ?2, last_error = NULL, updated_ms = ?2 WHERE id = ?1",
            params![account.id, ts],
        );
    }

    serde_json::to_string_pretty(&result)
        .map_err(|_| "Could not serialize Google Drive result.".to_owned())
}

/// Async entry point called from `bots::desk::answer` so Drive HTTP traffic runs outside SQLite locks.
pub(crate) async fn bot_command_async(
    w: &Workspace,
    key: &str,
    command: Command,
) -> Result<String, String> {
    const HELPER: &str = "A helper does not have direct Google Drive access. Ask the parent bot to read or write Drive files.";
    const UNKNOWN_BOT: &str = "This agent does not belong to a registered bot on this server, so Google Drive access is denied.";

    let bot_name = {
        let db = w
            .history
            .db()
            .map_err(|_| "Could not open workspace database.".to_owned())?;
        match crate::bots::of_launch(&db, key)
            .map_err(|_| "Could not resolve bot identity.".to_owned())?
        {
            crate::bots::Who::Bot(bot) => bot.name,
            crate::bots::Who::Helper => return Err(HELPER.to_owned()),
            crate::bots::Who::Nobody => return Err(UNKNOWN_BOT.to_owned()),
        }
    };

    let creds = resolve_credentials(&w.history, w.vault.as_ref())
        .map_err(|_| "Could not read Google OAuth credentials from Vault.".to_owned())?;
    let api = DriveApiClient::production()
        .map_err(|_| "Could not initialize Google Drive client.".to_owned())?;
    execute_bot_command(
        &w.history,
        w.vault.as_ref(),
        creds.as_ref(),
        &api,
        &bot_name,
        command,
    )
    .await
}

// ---------------------------------------------------------------------------
// CLI: `swarmhub-herdr gdrive search|list|read|create-file|create-folder`
// ---------------------------------------------------------------------------

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let command = parse_cli_args(&args)?;
    let reply = crate::helpers::cli::ask(
        crate::helpers::Action::Bot(crate::bots::Ask::Gdrive { command }),
        Duration::from_secs(60),
    )
    .map_err(crate::bots::cli::worded)?;
    println!("{}", reply.text);
    Ok(())
}

fn parse_cli_args(args: &[String]) -> Result<Command, Box<dyn std::error::Error>> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(CLI_USAGE.into());
    };
    let rest = &args[1..];
    match sub {
        "list" => {
            let mut account = None;
            let mut folder_id = None;
            let mut limit = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account = Some(rest.get(i).ok_or("Missing value for --account.")?.clone());
                    }
                    "--folder-id" | "--folder" => {
                        i += 1;
                        folder_id =
                            Some(rest.get(i).ok_or("Missing value for --folder-id.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let raw = rest.get(i).ok_or("Missing value for --limit.")?;
                        limit = Some(
                            raw.parse::<usize>()
                                .map_err(|_| "--limit must be a positive integer.")?,
                        );
                    }
                    other => return Err(format!("Unknown argument `{other}`.\n{CLI_USAGE}").into()),
                }
                i += 1;
            }
            Ok(Command::GdriveList {
                account,
                folder_id,
                limit,
            })
        }
        "search" => {
            let mut account = None;
            let mut mime_type = None;
            let mut limit = None;
            let mut query_parts = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account = Some(rest.get(i).ok_or("Missing value for --account.")?.clone());
                    }
                    "--mime-type" => {
                        i += 1;
                        mime_type =
                            Some(rest.get(i).ok_or("Missing value for --mime-type.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let raw = rest.get(i).ok_or("Missing value for --limit.")?;
                        limit = Some(
                            raw.parse::<usize>()
                                .map_err(|_| "--limit must be a positive integer.")?,
                        );
                    }
                    "--query" => {
                        i += 1;
                        query_parts
                            .push(rest.get(i).ok_or("Missing value for --query.")?.clone());
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown argument `{other}`.\n{CLI_USAGE}").into());
                    }
                    positional => query_parts.push(positional.to_owned()),
                }
                i += 1;
            }
            let query = query_parts.join(" ").trim().to_owned();
            if query.is_empty() {
                return Err("Usage: swarmhub-herdr gdrive search QUERY [--account ...] [--mime-type ...] [--limit N]".into());
            }
            Ok(Command::GdriveSearch {
                account,
                query,
                mime_type,
                limit,
            })
        }
        "read" => {
            let mut account = None;
            let mut max_bytes = None;
            let mut file_id = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account = Some(rest.get(i).ok_or("Missing value for --account.")?.clone());
                    }
                    "--max-bytes" => {
                        i += 1;
                        let raw = rest.get(i).ok_or("Missing value for --max-bytes.")?;
                        max_bytes = Some(
                            raw.parse::<usize>()
                                .map_err(|_| "--max-bytes must be a positive integer.")?,
                        );
                    }
                    "--file-id" => {
                        i += 1;
                        file_id = Some(rest.get(i).ok_or("Missing value for --file-id.")?.clone());
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown argument `{other}`.\n{CLI_USAGE}").into());
                    }
                    positional => {
                        if file_id.is_some() {
                            return Err("Unexpected extra argument for `gdrive read`.".into());
                        }
                        file_id = Some(positional.to_owned());
                    }
                }
                i += 1;
            }
            let file_id = file_id
                .filter(|s| !s.trim().is_empty())
                .ok_or("Usage: swarmhub-herdr gdrive read FILE_ID [--account ...] [--max-bytes N]")?;
            Ok(Command::GdriveRead {
                account,
                file_id,
                max_bytes,
            })
        }
        "create-file" => {
            let mut account = None;
            let mut name = None;
            let mut content = None;
            let mut content_file = None;
            let mut mime_type = None;
            let mut parent_id = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account = Some(rest.get(i).ok_or("Missing value for --account.")?.clone());
                    }
                    "--name" => {
                        i += 1;
                        name = Some(rest.get(i).ok_or("Missing value for --name.")?.clone());
                    }
                    "--content" => {
                        i += 1;
                        content = Some(rest.get(i).ok_or("Missing value for --content.")?.clone());
                    }
                    "--content-file" => {
                        i += 1;
                        content_file =
                            Some(rest.get(i).ok_or("Missing value for --content-file.")?.clone());
                    }
                    "--mime-type" => {
                        i += 1;
                        mime_type =
                            Some(rest.get(i).ok_or("Missing value for --mime-type.")?.clone());
                    }
                    "--parent-id" | "--parent" => {
                        i += 1;
                        parent_id =
                            Some(rest.get(i).ok_or("Missing value for --parent-id.")?.clone());
                    }
                    other => return Err(format!("Unknown argument `{other}`.\n{CLI_USAGE}").into()),
                }
                i += 1;
            }
            let name = name
                .filter(|s| !s.trim().is_empty())
                .ok_or("Missing required `--name` for `gdrive create-file`.")?;
            let resolved_content = match (content, content_file) {
                (Some(c), None) if c == "-" => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .take((MAX_CREATE_BYTES + 1) as u64)
                        .read_to_string(&mut buf)?;
                    if buf.len() > MAX_CREATE_BYTES {
                        return Err("Stdin content exceeds 2 MiB limit.".into());
                    }
                    buf
                }
                (Some(c), None) => c,
                (None, Some(path)) => {
                    let file = std::fs::File::open(path)?;
                    let mut buf = String::new();
                    file.take((MAX_CREATE_BYTES + 1) as u64)
                        .read_to_string(&mut buf)?;
                    if buf.len() > MAX_CREATE_BYTES {
                        return Err("Content file exceeds 2 MiB limit.".into());
                    }
                    buf
                }
                (Some(_), Some(_)) => {
                    return Err("Specify either `--content` or `--content-file`, not both.".into());
                }
                (None, None) => {
                    return Err("Specify `--content TEXT` (or `-` for stdin) or `--content-file PATH`.".into());
                }
            };
            Ok(Command::GdriveCreateFile {
                account,
                name,
                content: resolved_content,
                mime_type,
                parent_id,
            })
        }
        "create-folder" => {
            let mut account = None;
            let mut name = None;
            let mut parent_id = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account = Some(rest.get(i).ok_or("Missing value for --account.")?.clone());
                    }
                    "--name" => {
                        i += 1;
                        name = Some(rest.get(i).ok_or("Missing value for --name.")?.clone());
                    }
                    "--parent-id" | "--parent" => {
                        i += 1;
                        parent_id =
                            Some(rest.get(i).ok_or("Missing value for --parent-id.")?.clone());
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown argument `{other}`.\n{CLI_USAGE}").into());
                    }
                    positional => {
                        if name.is_some() {
                            return Err("Unexpected extra argument for `gdrive create-folder`.".into());
                        }
                        name = Some(positional.to_owned());
                    }
                }
                i += 1;
            }
            let name = name
                .filter(|s| !s.trim().is_empty())
                .ok_or("Usage: swarmhub-herdr gdrive create-folder --name NAME [--parent-id ID] [--account ...]")?;
            Ok(Command::GdriveCreateFolder {
                account,
                name,
                parent_id,
            })
        }
        _ => Err(CLI_USAGE.into()),
    }
}

/// Lists all connected Google Drive accounts and their per-bot grants (optionally filtered to one bot name).
pub(crate) fn list_rights(
    db: &Connection,
    bot_filter: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id, email, label, scopes, root_folder_id, enabled
         FROM gdrive_accounts
         ORDER BY created_ms ASC, email COLLATE NOCASE",
    )?;
    let accounts: Vec<(String, String, String, String, Option<String>, bool)> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get::<_, i64>(5)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access FROM gdrive_bot_grants
         WHERE account_id = ?1
         ORDER BY bot_name COLLATE NOCASE",
    )?;
    let mut out = Vec::with_capacity(accounts.len());
    for (id, email, label, scopes, root_folder_id, enabled) in accounts {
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
            "root_folder_id": root_folder_id,
            "enabled": enabled,
            "grants": grants,
        }));
    }
    Ok(out)
}

/// Sets or revokes (`"none"`) a bot's Google Drive grant on the target account(s) inside an open transaction.
pub(crate) fn set_bot_grant(
    db: &Connection,
    bot_name: &str,
    access: &str,
    account: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<Result<Vec<Value>, String>> {
    let canonical_bot = bot_name.trim();
    if canonical_bot.is_empty() || canonical_bot.len() > 120 || canonical_bot.chars().any(char::is_control) {
        return Ok(Err("Bot name in grants map is invalid.".into()));
    }
    let level = access.trim().to_ascii_lowercase();
    if !valid_access(&level) {
        return Ok(Err("Grant access must be 'none', 'read', or 'read_write'.".into()));
    }
    let mut stmt = db.prepare(
        "SELECT id, email, label FROM gdrive_accounts ORDER BY created_ms ASC, email COLLATE NOCASE",
    )?;
    let accounts: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if accounts.is_empty() {
        return Ok(Err("No Google Drive accounts are connected.".into()));
    }
    let targets: Vec<(String, String, String)> = match account.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if accounts.len() == 1 {
                accounts
            } else {
                let emails: Vec<&str> = accounts.iter().map(|(_, email, _)| email.as_str()).collect();
                return Ok(Err(format!(
                    "Multiple Google Drive accounts are connected ({}). Specify --account EMAIL_OR_ID or --account all.",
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
                return Ok(Err(format!("No Google Drive account matches \"{req}\".")));
            }
            if matched.len() > 1 {
                return Ok(Err(format!(
                    "Multiple Google Drive accounts match \"{req}\". Use an exact account id."
                )));
            }
            matched
        }
    };
    let mut updated = Vec::with_capacity(targets.len());
    for (account_id, email, label) in targets {
        let previous: String = db
            .query_row(
                "SELECT access FROM gdrive_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)
                 ORDER BY updated_ms DESC LIMIT 1",
                params![account_id, canonical_bot],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "none".into());
        if level == "none" {
            db.execute(
                "DELETE FROM gdrive_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![account_id, canonical_bot],
            )?;
        } else {
            db.execute(
                "INSERT INTO gdrive_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                     bot_name = excluded.bot_name,
                     access = excluded.access,
                     updated_ms = excluded.updated_ms",
                params![account_id, canonical_bot, level, now_ms],
            )?;
        }
        db.execute(
            "UPDATE gdrive_accounts SET updated_ms = ?2 WHERE id = ?1",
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
    use axum::{Form, extract::Query, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn insert_test_account(
        history: &History,
        vault: &Vault,
        id: &str,
        email: &str,
        scopes: &str,
        root_folder_id: Option<&str>,
        enabled: bool,
    ) {
        let token_key = gdrive_oauth::vault_token_key(id);
        store_vault_token(
            vault,
            history,
            &token_key,
            &VaultTokenPayload {
                issuer: Default::default(),
                refresh_token: format!("1//refresh-{id}"),
                access_token: None,
                expires_at_ms: None,
            },
        )
        .unwrap();
        let db = history.db().unwrap();
        let ts = now();
        db.execute(
            "INSERT INTO gdrive_accounts
             (id, email, label, scopes, root_folder_id, enabled, vault_token_key, created_ms, updated_ms)
             VALUES (?1, ?2, 'Test Drive', ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                id,
                email,
                scopes,
                root_folder_id,
                if enabled { 1 } else { 0 },
                token_key,
                ts
            ],
        )
        .unwrap();
    }

    fn set_grant(history: &History, account_id: &str, bot_name: &str, access: &str) {
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO gdrive_bot_grants (account_id, bot_name, access, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id, bot_name) DO UPDATE SET access = excluded.access",
            params![account_id, bot_name, access, now()],
        )
        .unwrap();
    }

    #[test]
    fn migration_creates_gdrive_tables_and_enforces_access_check_constraint() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let db = history.db().unwrap();

        let ts = now();
        db.execute(
            "INSERT INTO gdrive_accounts (id, email, vault_token_key, created_ms, updated_ms)
             VALUES ('acc1', 'a@example.com', 'gdrive token acc1', ?1, ?1)",
            [ts],
        )
        .unwrap();
        // Valid grants accepted
        for access in ["none", "read", "read_write"] {
            db.execute(
                "INSERT INTO gdrive_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc1', ?1, ?2, ?3)",
                params![format!("Bot-{access}"), access, ts],
            )
            .unwrap();
        }
        // Invalid grant rejected by CHECK constraint
        assert!(
            db.execute(
                "INSERT INTO gdrive_bot_grants (account_id, bot_name, access, updated_ms)
                 VALUES ('acc1', 'BadBot', 'admin', ?1)",
                [ts],
            )
            .is_err()
        );
    }

    #[test]
    fn query_escaping_neutralizes_quotes_backslashes_and_controls() {
        assert_eq!(
            escape_drive_query_literal("O'Brien \\ Q1\nreport\r\0"),
            "O\\'Brien \\\\ Q1report"
        );
    }

    #[test]
    fn strict_per_bot_grant_enforcement_blocks_none_disabled_and_readonly_writes() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        insert_test_account(&history, &vault, "acc_ro", "ro@example.com", "readonly", None, true);
        insert_test_account(&history, &vault, "acc_rw", "rw@example.com", "read_write", None, true);
        insert_test_account(&history, &vault, "acc_off", "off@example.com", "read_write", None, false);

        set_grant(&history, "acc_ro", "ReaderBot", "read");
        set_grant(&history, "acc_rw", "ReaderBot", "read");
        set_grant(&history, "acc_rw", "WriterBot", "read_write");
        set_grant(&history, "acc_ro", "WriterBot", "read_write");
        set_grant(&history, "acc_rw", "DeniedBot", "none");
        set_grant(&history, "acc_off", "WriterBot", "read_write");

        let db = history.db().unwrap();

        // DeniedBot ('none') is refused for read and write
        assert!(authorize_bot_account(&db, "DeniedBot", Some("rw@example.com"), false).is_err());
        assert!(authorize_bot_account(&db, "DeniedBot", None, false).is_err());

        // Unknown bot with no grant row is refused
        assert!(authorize_bot_account(&db, "StrangerBot", Some("rw@example.com"), false).is_err());

        // Disabled account is refused even with read_write grant
        assert!(authorize_bot_account(&db, "WriterBot", Some("off@example.com"), false).is_err());

        // ReaderBot can read rw@example.com, CANNOT write to it
        assert!(authorize_bot_account(&db, "ReaderBot", Some("rw@example.com"), false).is_ok());
        assert!(authorize_bot_account(&db, "ReaderBot", Some("rw@example.com"), true).is_err());

        // WriterBot has read_write grant on acc_ro, but acc_ro has readonly scope -> write denied!
        assert!(authorize_bot_account(&db, "WriterBot", Some("ro@example.com"), false).is_ok());
        assert!(authorize_bot_account(&db, "WriterBot", Some("ro@example.com"), true).is_err());

        // WriterBot CAN write to acc_rw (both grant and account scope are read_write)
        let selected = authorize_bot_account(&db, "WriterBot", None, true).unwrap();
        assert_eq!(selected.id, "acc_rw");
    }

    #[test]
    fn disconnect_removes_vault_token_and_cascades_grants() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        insert_test_account(&history, &vault, "acc_del", "del@example.com", "read_write", None, true);
        set_grant(&history, "acc_del", "Planner", "read_write");
        let key = gdrive_oauth::vault_token_key("acc_del");
        assert!(load_vault_token(&vault, &history, &key).unwrap().is_some());

        assert!(disconnect_account(&history, Some(&vault), "acc_del").unwrap());
        assert!(load_vault_token(&vault, &history, &key).unwrap().is_none());

        let db = history.db().unwrap();
        assert!(load_account(&db, "acc_del").unwrap().is_none());
        let grant_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM gdrive_bot_grants WHERE account_id = 'acc_del'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(grant_count, 0);
    }

    #[tokio::test]
    async fn mock_drive_v3_list_search_read_export_create_and_test() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();

        insert_test_account(
            &history,
            &vault,
            "acc_mock",
            "mock@example.com",
            "read_write",
            Some("root_folder_1"),
            true,
        );
        set_grant(&history, "acc_mock", "OpsBot", "read_write");
        set_grant(&history, "acc_mock", "ViewBot", "read");

        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let refresh_counter = refresh_hits.clone();

        let mock_app = Router::new()
            .route(
                "/token",
                post(move |Form(form): Form<HashMap<String, String>>| {
                    let counter = refresh_counter.clone();
                    async move {
                        assert_eq!(form.get("grant_type").map(String::as_str), Some("refresh_token"));
                        let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
                        Json(json!({
                            "access_token": "ya29.mock-fresh-token",
                            "scope": gdrive_oauth::oauth_scope_string(count < 3),
                            "refresh_token": format!("rotation-{count}"),
                            "expires_in": 3600
                        }))
                    }
                }),
            )
            .route(
                "/drive/v3/about",
                get(|| async {
                    Json(json!({
                        "user": {
                            "emailAddress": "mock@example.com",
                            "displayName": "Mock User"
                        }
                    }))
                }),
            )
            .route(
                "/drive/v3/files",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    let q = params.get("q").cloned().unwrap_or_default();
                    if q.contains("'root_folder_1' in parents") {
                        Json(json!({
                            "files": [
                                {"id": "doc1", "name": "Spec", "mimeType": MIME_DOC},
                                {"id": "sheet1", "name": "Budget", "mimeType": MIME_SHEET},
                                {"id": "txt1", "name": "readme.txt", "mimeType": "text/plain", "size": "11"}
                            ]
                        }))
                    } else if q.contains("O\\'Brien") {
                        Json(json!({
                            "files": [
                                {"id": "doc1", "name": "O'Brien Spec", "mimeType": MIME_DOC}
                            ]
                        }))
                    } else {
                        Json(json!({ "files": [] }))
                    }
                })
                .post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["mimeType"], MIME_FOLDER);
                    Json(json!({
                        "id": "folder_new_1",
                        "name": body["name"],
                        "mimeType": MIME_FOLDER,
                        "parents": body["parents"]
                    }))
                }),
            )
            .route(
                "/drive/v3/files/{id}",
                get(|Path(id): Path<String>, Query(params): Query<HashMap<String, String>>| async move {
                    if params.get("alt").map(String::as_str) == Some("media") {
                        return (StatusCode::OK, "hello world".to_owned()).into_response();
                    }
                    let meta = match id.as_str() {
                        "doc1" => json!({"id": "doc1", "name": "Spec", "mimeType": MIME_DOC, "trashed": false}),
                        "sheet1" => json!({"id": "sheet1", "name": "Budget", "mimeType": MIME_SHEET, "trashed": false}),
                        "txt1" => json!({"id": "txt1", "name": "readme.txt", "mimeType": "text/plain", "size": "11", "trashed": false}),
                        _ => return StatusCode::NOT_FOUND.into_response(),
                    };
                    Json(meta).into_response()
                }),
            )
            .route(
                "/drive/v3/files/{id}/export",
                get(|Path(id): Path<String>, Query(params): Query<HashMap<String, String>>| async move {
                    let mime = params.get("mimeType").cloned().unwrap_or_default();
                    match (id.as_str(), mime.as_str()) {
                        ("doc1", "text/markdown") => (StatusCode::OK, "# Spec\n\nExported markdown".to_owned()).into_response(),
                        ("sheet1", "text/csv") => (StatusCode::OK, "item,cost\ncloud,42\n".to_owned()).into_response(),
                        _ => StatusCode::BAD_REQUEST.into_response(),
                    }
                }),
            )
            .route(
                "/upload/drive/v3/files",
                post(|body: Bytes| async move {
                    let raw = String::from_utf8_lossy(&body);
                    assert!(raw.contains("\"name\":\"report.md\""));
                    assert!(raw.contains("# Weekly Report"));
                    assert!(raw.contains("root_folder_1"));
                    Json(json!({
                        "id": "file_new_1",
                        "name": "report.md",
                        "mimeType": "text/markdown",
                        "parents": ["root_folder_1"]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let api = DriveApiClient::for_test(&format!("http://{addr}"));
        let creds = OAuthClientCredentials::Custom {
            source: "vault",
            client_id: "cid".into(),
            client_secret: "csecret".into(),
        };

        // 1. Test connection
        let acc = load_account(&history.db().unwrap(), "acc_mock").unwrap().unwrap();
        let about = api.test_connection(&history, &vault, &creds, &acc).await.unwrap();
        assert_eq!(about.user.email_address, "mock@example.com");
        assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);

        // 2. List defaults to account root_folder_1
        let list_out = execute_bot_command(
            &history,
            Some(&vault),
            Some(&creds),
            &api,
            "ViewBot",
            Command::GdriveList {
                account: None,
                folder_id: None,
                limit: Some(10),
            },
        )
        .await
        .unwrap();
        let list_json: Value = serde_json::from_str(&list_out).unwrap();
        assert_eq!(list_json["folder_id"], "root_folder_1");
        assert_eq!(list_json["files"].as_array().unwrap().len(), 3);

        // 3. Search escapes quotes properly
        let search_out = execute_bot_command(
            &history,
            Some(&vault),
            Some(&creds),
            &api,
            "ViewBot",
            Command::GdriveSearch {
                account: None,
                query: "O'Brien".into(),
                mime_type: None,
                limit: Some(5),
            },
        )
        .await
        .unwrap();
        let search_json: Value = serde_json::from_str(&search_out).unwrap();
        assert_eq!(search_json["files"][0]["name"], "O'Brien Spec");

        // 4. Read exports Google Doc -> text/markdown, Sheet -> text/csv, plain file -> media
        let doc_out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                Some(&vault),
                Some(&creds),
                &api,
                "ViewBot",
                Command::GdriveRead {
                    account: None,
                    file_id: "doc1".into(),
                    max_bytes: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(doc_out["file"]["exported_as"], "text/markdown");
        assert_eq!(doc_out["file"]["content"], "# Spec\n\nExported markdown");

        let sheet_out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                Some(&vault),
                Some(&creds),
                &api,
                "ViewBot",
                Command::GdriveRead {
                    account: None,
                    file_id: "sheet1".into(),
                    max_bytes: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sheet_out["file"]["exported_as"], "text/csv");
        assert_eq!(sheet_out["file"]["content"], "item,cost\ncloud,42\n");

        let txt_out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                Some(&vault),
                Some(&creds),
                &api,
                "ViewBot",
                Command::GdriveRead {
                    account: None,
                    file_id: "txt1".into(),
                    max_bytes: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(txt_out["file"]["content"], "hello world");

        // 5. Read-only ViewBot is refused create_file and create_folder
        assert!(
            execute_bot_command(
                &history,
                Some(&vault),
                Some(&creds),
                &api,
                "ViewBot",
                Command::GdriveCreateFile {
                    account: None,
                    name: "report.md".into(),
                    content: "# Weekly Report".into(),
                    mime_type: Some("text/markdown".into()),
                    parent_id: None,
                },
            )
            .await
            .is_err()
        );

        // 6. OpsBot (read_write) creates file via multipart upload and creates folder
        let created_file: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                Some(&vault),
                Some(&creds),
                &api,
                "OpsBot",
                Command::GdriveCreateFile {
                    account: None,
                    name: "report.md".into(),
                    content: "# Weekly Report".into(),
                    mime_type: Some("text/markdown".into()),
                    parent_id: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(created_file["created"]["id"], "file_new_1");

        let created_folder: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                Some(&vault),
                Some(&creds),
                &api,
                "OpsBot",
                Command::GdriveCreateFolder {
                    account: None,
                    name: "Archive".into(),
                    parent_id: None,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(created_folder["created"]["id"], "folder_new_1");
        assert_eq!(created_folder["created"]["name"], "Archive");

        // Cached access token was reused across calls (only 1 refresh total)
        assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);
        history.db().unwrap().execute_batch(
            "CREATE TRIGGER deny_rotation BEFORE UPDATE ON vault_secrets BEGIN SELECT RAISE(ABORT, 'blocked'); END;"
        ).unwrap();
        let err = api.obtain_access_token(&history, &vault, &creds, &acc, true).await.unwrap_err();
        assert!(err.contains("rotated Google Drive"));

        history.db().unwrap().execute_batch("DROP TRIGGER deny_rotation").unwrap();
        let err = api.obtain_access_token(&history, &vault, &creds, &acc, true).await.unwrap_err();
        assert!(err.contains("permissions"));
        let saved = load_vault_token(&vault, &history, &acc.vault_token_key).unwrap().unwrap();
        assert_eq!(saved.refresh_token, "rotation-3");
        assert!(saved.access_token.is_none());
        assert!(!token_cache().lock().unwrap().contains_key(&acc.id));

        server.abort();
    }

    #[test]
    fn cli_parser_handles_all_gdrive_subcommands() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_cli_args(&s(&["list", "--folder-id", "abc", "--limit", "10"])).unwrap(),
            Command::GdriveList {
                account: None,
                folder_id: Some("abc".into()),
                limit: Some(10),
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["search", "quarterly", "budget", "--mime-type", "text/plain"])).unwrap(),
            Command::GdriveSearch {
                account: None,
                query: "quarterly budget".into(),
                mime_type: Some("text/plain".into()),
                limit: None,
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["read", "file123", "--max-bytes", "8192"])).unwrap(),
            Command::GdriveRead {
                account: None,
                file_id: "file123".into(),
                max_bytes: Some(8192),
            }
        );
        assert_eq!(
            parse_cli_args(&s(&[
                "create-file",
                "--name",
                "notes.md",
                "--content",
                "# Hi",
                "--mime-type",
                "text/markdown"
            ]))
            .unwrap(),
            Command::GdriveCreateFile {
                account: None,
                name: "notes.md".into(),
                content: "# Hi".into(),
                mime_type: Some("text/markdown".into()),
                parent_id: None,
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["create-folder", "Q4 Reports", "--parent-id", "p1"])).unwrap(),
            Command::GdriveCreateFolder {
                account: None,
                name: "Q4 Reports".into(),
                parent_id: Some("p1".into()),
            }
        );
    }

    #[tokio::test]
    async fn operator_http_routes_manage_accounts_grants_and_never_leak_tokens() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        insert_test_account(
            &history,
            &vault,
            "acc_http_1",
            "ops@example.com",
            "read_write",
            None,
            true,
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "b".repeat(64);
        let w = Workspace {
            core: crate::core::Core(temp.path().join("core.sock")),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: Some(vault.clone()),
            slack: None,
            browser_boxes: Default::default(),
            port,
            token: token.clone(),
        };
        let app = crate::workspace_router(w);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Unauthenticated GET /accounts -> 401
        let unauth = client
            .get(format!("{base}/api/integrations/gdrive/accounts"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // OAuth callback is reachable without Bearer auth on localhost and sets no-referrer
        let cb = client
            .get(format!("{base}/api/integrations/gdrive/oauth/callback?error=access_denied"))
            .send()
            .await
            .unwrap();
        assert_eq!(cb.status(), StatusCode::OK);
        assert_eq!(
            cb.headers()
                .get("referrer-policy")
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );

        // Authenticated GET /accounts never exposes token key or refresh token
        let list_raw = client
            .get(format!("{base}/api/integrations/gdrive/accounts"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!list_raw.contains("vault_token_key"));
        assert!(!list_raw.contains("1//refresh-acc_http_1"));
        let list_json: Value = serde_json::from_str(&list_raw).unwrap();
        assert_eq!(
            list_json["redirect_uri"],
            format!("http://127.0.0.1:{port}/api/integrations/google/oauth/callback")
        );
        assert_eq!(list_json["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(list_json["accounts"][0]["email"], "ops@example.com");

        // Toggle off
        let toggled: Value = serde_json::from_slice(
            &client
                .post(format!("{base}/api/integrations/gdrive/accounts/acc_http_1/toggle"))
                .bearer_auth(&token)
                .header(header::ORIGIN, &base)
                .header(header::CONTENT_TYPE, "application/json")
                .body(json!({"enabled": false}).to_string())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(toggled["enabled"], false);

        // Patch label + root_folder_id
        let patched: Value = serde_json::from_slice(
            &client
                .patch(format!("{base}/api/integrations/gdrive/accounts/acc_http_1"))
                .bearer_auth(&token)
                .header(header::ORIGIN, &base)
                .header(header::CONTENT_TYPE, "application/json")
                .body(json!({"label": "Shared Docs", "root_folder_id": "fld_99"}).to_string())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(patched["label"], "Shared Docs");
        assert_eq!(patched["root_folder_id"], "fld_99");

        // Update grants
        let granted: Value = serde_json::from_slice(
            &client
                .put(format!("{base}/api/integrations/gdrive/accounts/acc_http_1/grants"))
                .bearer_auth(&token)
                .header(header::ORIGIN, &base)
                .header(header::CONTENT_TYPE, "application/json")
                .body(json!({"grants": {"Planner": "read", "Builder": "read_write"}}).to_string())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(granted["grants"]["Planner"], "read");
        assert_eq!(granted["grants"]["Builder"], "read_write");

        // Invalid grant rejected
        let bad_grant = client
            .put(format!("{base}/api/integrations/gdrive/accounts/acc_http_1/grants"))
            .bearer_auth(&token)
            .header(header::ORIGIN, &base)
            .header(header::CONTENT_TYPE, "application/json")
            .body(json!({"grants": {"Planner": "superuser"}}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(bad_grant.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Delete removes account, grants, and Vault token
        let deleted: Value = serde_json::from_slice(
            &client
                .delete(format!("{base}/api/integrations/gdrive/accounts/acc_http_1"))
                .bearer_auth(&token)
                .header(header::ORIGIN, &base)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(deleted["deleted"], true);
        let key = gdrive_oauth::vault_token_key("acc_http_1");
        assert!(load_vault_token(&vault, &history, &key).unwrap().is_none());

        server.abort();
    }

    #[tokio::test]
    async fn grants_bot_name_is_case_insensitive_single_row() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        insert_test_account(
            &history,
            &vault,
            "acc_case",
            "case@example.com",
            "read_write",
            None,
            true,
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "c".repeat(64);
        let w = Workspace {
            core: crate::core::Core(temp.path().join("core.sock")),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: Some(vault.clone()),
            slack: None,
            browser_boxes: Default::default(),
            port,
            token: token.clone(),
        };
        let app = crate::workspace_router(w);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // First write with "Planner"
        client
            .put(format!("{base}/api/integrations/gdrive/accounts/acc_case/grants"))
            .bearer_auth(&token)
            .header(header::ORIGIN, &base)
            .header(header::CONTENT_TYPE, "application/json")
            .body(json!({"grants": {"Planner": "read"}}).to_string())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();

        // Second write with "planner" (differing case) must update the single row, not insert a duplicate.
        let updated: Value = serde_json::from_slice(
            &client
                .put(format!("{base}/api/integrations/gdrive/accounts/acc_case/grants"))
                .bearer_auth(&token)
                .header(header::ORIGIN, &base)
                .header(header::CONTENT_TYPE, "application/json")
                .body(json!({"grants": {"planner": "read_write"}}).to_string())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(updated["grants"].as_object().unwrap().len(), 1);
        assert_eq!(updated["grants"]["planner"], "read_write");

        let db = history.db().unwrap();
        let row_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM gdrive_bot_grants WHERE account_id = 'acc_case'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(row_count, 1);
        assert_eq!(bot_grant_for(&db, "acc_case", "PLANNER").unwrap(), "read_write");

        server.abort();
    }

    #[tokio::test]
    async fn shared_google_oauth_callback_dispatches_to_gmail_or_gdrive() {
        let temp = tempfile::tempdir().unwrap();
        let history = History::open_at(&temp.path().join("workspace")).unwrap();
        let vault = Vault::fixture();
        vault
            .put_connector(
                &history,
                "google oauth client",
                r#"{"client_id":"shared-cid","client_secret":"shared-secret"}"#.into(),
            )
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "test-bearer-token-shared-cb".to_owned();
        let w = Workspace {
            core: crate::core::Core(temp.path().join("core.sock")),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            drive_files: None,
            github_project: None,
            vault: Some(vault),
            slack: None,
            browser_boxes: Default::default(),
            port,
            token: token.clone(),
        };
        let app = crate::workspace_router(w);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://127.0.0.1:{port}");
        let expected_redirect = format!("{base}/api/integrations/google/oauth/callback");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 1. Both gdrive and gmail start endpoints advertise the single shared redirect URI.
        let gdrive_start: Value = serde_json::from_slice(
            &client
                .get(format!("{base}/api/integrations/gdrive/oauth/start?label=Docs&write=0"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(gdrive_start["redirect_uri"], expected_redirect);
        let gdrive_url = reqwest::Url::parse(gdrive_start["url"].as_str().unwrap()).unwrap();
        let gdrive_state = gdrive_url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();

        let gmail_start: Value = serde_json::from_slice(
            &client
                .get(format!("{base}/api/integrations/gmail/oauth/start?label=Mail&send=0"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(gmail_start["redirect_uri"], expected_redirect);
        let gmail_url = reqwest::Url::parse(gmail_start["url"].as_str().unwrap()).unwrap();
        let gmail_state = gmail_url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();

        // 2. Shared callback dispatches Gmail state -> Gmail handler (200 HTML with error reason).
        let gmail_cb = client
            .get(format!("{expected_redirect}?state={gmail_state}&error=access_denied"))
            .send()
            .await
            .unwrap();
        assert_eq!(gmail_cb.status(), StatusCode::OK);
        assert_eq!(
            gmail_cb.headers().get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            gmail_cb.headers().get("referrer-policy").and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        let gmail_html = gmail_cb.text().await.unwrap();
        assert!(gmail_html.contains("Gmail setup incomplete"));
        assert!(gmail_html.contains("access_denied"));
        assert!(!gmail_html.contains("local callback URI"));

        // 3. Shared callback dispatches Google Drive state -> Google Drive handler (200 HTML).
        let gdrive_cb = client
            .get(format!("{expected_redirect}?state={gdrive_state}&error=access_denied"))
            .send()
            .await
            .unwrap();
        assert_eq!(gdrive_cb.status(), StatusCode::OK);
        assert_eq!(
            gdrive_cb.headers().get("referrer-policy").and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        let gdrive_html = gdrive_cb.text().await.unwrap();
        assert!(gdrive_html.contains("Google Drive connection incomplete"));

        // 4. Unknown/replayed state hits generic no-referrer fallback.
        let unknown_cb = client
            .get(format!("{expected_redirect}?state={gdrive_state}&code=replay"))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown_cb.status(), StatusCode::OK);
        assert_eq!(
            unknown_cb.headers().get("referrer-policy").and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        let unknown_html = unknown_cb.text().await.unwrap();
        assert!(unknown_html.contains("Google sign-in incomplete"));

        server.abort();
    }

    #[test]
    fn set_bot_grant_rejects_ambiguous_account_match() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Shop"]);
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO gdrive_accounts(id,email,label,scopes,enabled,vault_token_key,created_ms,updated_ms)
             VALUES('one@example.com','two@example.com','Drive 1','drive',1,'kd1',100,100),
                   ('gd2','one@example.com','Drive 2','drive',1,'kd2',200,200)",
            [],
        )
        .unwrap();
        let err = set_bot_grant(&db, "Shop", "read", Some("one@example.com"), 300)
            .unwrap()
            .unwrap_err();
        assert!(err.contains("Multiple Google Drive accounts match"), "{err}");
        assert!(err.contains("exact account id"), "{err}");
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM gdrive_bot_grants", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}

#[cfg(test)]
#[tokio::test]
async fn google_oauth_broker_gdrive_exchange_and_refresh() {
    use crate::google_oauth_broker::{Credentials, fixture::*};
    let temp = tempfile::tempdir().unwrap();
    let history = History::open_at(&temp.path().join("workspace")).unwrap();
    let vault = Vault::fixture();
    let base = mock(gdrive_oauth::oauth_scope_string(true).into()).await;
    let creds = Credentials::Broker(base.clone());
    let store = gdrive_oauth::FlowStore::default();
    let url = store.begin(&creds, REDIRECT.into(), "Drive".into(), true, None).unwrap();
    let (state, code) = params(&base, url);
    let flow = store.take(&state).unwrap().unwrap();
    let api = DriveApiClient::for_test(&base);
    let profile = Url::parse(&format!("{base}/profile")).unwrap();
    let (id, _) = gdrive_oauth::complete_exchange(
        &history, &vault, &creds, flow, &code, &api.client, &api.token_url, &profile,
    ).await.unwrap();
    let account = load_account(&history.db().unwrap(), &id).unwrap().unwrap();
    assert_eq!(api.obtain_access_token(&history, &vault, &creds, &account, true).await.unwrap(), "fresh");
}
