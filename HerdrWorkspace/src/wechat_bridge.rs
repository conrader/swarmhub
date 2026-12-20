//! Built-in zero-config Personal WeChat QR bridge managed by `HerdrWorkspace`.
//!
//! Binds strictly to `127.0.0.1:0` (ephemeral loopback port) with an ephemeral per-process
//! 256-bit bearer token verified in constant time on every request. Implements the exact
//! HTTP/JSON bridge contract expected by `WeChatManager`:
//! - `POST /sessions/{id}/start`
//! - `GET  /sessions/{id}/status`
//! - `POST /sessions/{id}/sync`
//! - `POST /sessions/{id}/send`
//! - `POST /sessions/{id}/logout`
//!
//! Uses the WeChat Web / UOS QR login & sync HTTP protocol (`jslogin`, `login` long-poll,
//! `webwxnewloginpage` with UOS desktop headers, `webwxinit`, `webwxgetcontact`, `webwxsync`,
//! `webwxsendmsg`, `webwxlogout`), encrypting active session state (cookies, tokens, SyncKey)
//! on disk with AES-256-GCM (`0o700`/`0o600` atomic write).

use crate::{
    history::now,
    wechat_runtime::{constant_time_eq, load_or_create_local_key, random_hex_id},
};
use axum::{
    Json, Router,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use ring::{
    aead::{Aad, NONCE_LEN, Nonce},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;

const BRIDGE_SESSIONS_DIR: &str = "bridge-sessions";
const DEFAULT_LOGIN_BASE: &str = "https://login.wx2.qq.com";
const FALLBACK_LOGIN_BASE: &str = "https://login.wx.qq.com";
const DEFAULT_QR_URL_BASE: &str = "https://login.weixin.qq.com/l";
const DEFAULT_REDIRECT_URI: &str =
    "https://wx2.qq.com/cgi-bin/mmwebwx-bin/webwxnewloginpage?mod=desktop";
const DEFAULT_APPID: &str = "wx782c26e4c19acffb";
const UOS_CLIENT_VERSION: &str = "2.0.0";
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const QR_TTL_MS: i64 = 240_000;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 25;
const DEFAULT_LOGIN_POLL_TIMEOUT_SECS: u64 = 30;
const DEFAULT_MAX_QR_REFRESHES: u32 = 4;

#[derive(Clone, Debug)]
pub(crate) struct WeChatUpstreamConfig {
    pub login_base: String,
    pub fallback_login_base: Option<String>,
    pub qr_url_base: String,
    pub redirect_uri: String,
    pub appid: String,
    pub allow_loopback_upstream: bool,
    pub login_poll_timeout_secs: u64,
    pub max_qr_refreshes: u32,
}

impl WeChatUpstreamConfig {
    pub(crate) fn production() -> Self {
        Self {
            login_base: DEFAULT_LOGIN_BASE.to_owned(),
            fallback_login_base: Some(FALLBACK_LOGIN_BASE.to_owned()),
            qr_url_base: DEFAULT_QR_URL_BASE.to_owned(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_owned(),
            appid: DEFAULT_APPID.to_owned(),
            allow_loopback_upstream: false,
            login_poll_timeout_secs: DEFAULT_LOGIN_POLL_TIMEOUT_SECS,
            max_qr_refreshes: DEFAULT_MAX_QR_REFRESHES,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_mock(base_url: impl Into<String>) -> Self {
        let base = base_url.into().trim_end_matches('/').to_owned();
        Self {
            login_base: base.clone(),
            fallback_login_base: None,
            qr_url_base: DEFAULT_QR_URL_BASE.to_owned(),
            redirect_uri: format!("{base}/cgi-bin/mmwebwx-bin/webwxnewloginpage?mod=desktop"),
            appid: DEFAULT_APPID.to_owned(),
            allow_loopback_upstream: true,
            login_poll_timeout_secs: 5,
            max_qr_refreshes: 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContactInfo {
    pub user_name: String,
    pub nick_name: String,
    #[serde(default)]
    pub remark_name: String,
}

impl ContactInfo {
    pub(crate) fn display_name(&self) -> &str {
        if !self.remark_name.trim().is_empty() {
            self.remark_name.trim()
        } else if !self.nick_name.trim().is_empty() {
            self.nick_name.trim()
        } else {
            self.user_name.trim()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ActiveSession {
    pub base_uri: String,
    pub sync_host: String,
    pub skey: String,
    pub wxsid: String,
    pub wxuin: String,
    pub pass_ticket: String,
    pub device_id: String,
    pub cookies: HashMap<String, String>,
    pub sync_key: Value,
    pub user_name: String,
    pub nick_name: String,
    #[serde(default)]
    pub contacts: HashMap<String, ContactInfo>,
}

impl ActiveSession {
    fn base_request_json(&self) -> Value {
        json!({
            "Uin": self.wxuin,
            "Sid": self.wxsid,
            "Skey": self.skey,
            "DeviceID": self.device_id,
        })
    }

    fn cookie_header(&self) -> String {
        let mut pairs: Vec<String> = self
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        pairs.sort_unstable();
        pairs.join("; ")
    }

    fn merge_set_cookies(&mut self, headers: &reqwest::header::HeaderMap) {
        self.cookies.extend(extract_set_cookies(headers));
    }
}

fn extract_set_cookies(headers: &reqwest::header::HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for value in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        let Some(first) = raw.split(';').next() else {
            continue;
        };
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if !k.is_empty() {
            out.insert(k.to_owned(), v.to_owned());
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LoginPollResult {
    Waiting,
    Scanned,
    Confirmed { redirect_uri: String },
    Expired,
    Unknown { code: Option<i32>, raw: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoginCredentials {
    pub skey: String,
    pub wxsid: String,
    pub wxuin: String,
    pub pass_ticket: String,
}

#[derive(Clone, Debug)]
enum SessionState {
    Pairing {
        qr: String,
        qr_expires_ms: i64,
        scanned: bool,
        last_error: Option<String>,
    },
    Connected {
        session: ActiveSession,
        pending_messages: Vec<Value>,
    },
    Error {
        message: String,
    },
    Disconnected,
}

struct SessionEntry {
    generation: u64,
    state: SessionState,
    cancel_poller: Option<watch::Sender<bool>>,
}

impl SessionEntry {
    fn cancel_task(&mut self) {
        if let Some(tx) = self.cancel_poller.take() {
            let _ = tx.send(true);
        }
    }
}

struct BridgeState {
    bearer_token: String,
    secrets_dir: PathBuf,
    upstream: WeChatUpstreamConfig,
    http: reqwest::Client,
    poll_http: reqwest::Client,
    sessions: Mutex<HashMap<String, SessionEntry>>,
    next_generation: AtomicU64,
}

impl BridgeState {
    fn next_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::SeqCst)
    }
}

pub(crate) struct BuiltInWeChatBridge {
    addr: SocketAddr,
    bearer_token: String,
    state: Arc<BridgeState>,
    shutdown_tx: watch::Sender<bool>,
}

impl BuiltInWeChatBridge {
    pub(crate) async fn start(
        secrets_dir: PathBuf,
        upstream: WeChatUpstreamConfig,
    ) -> Result<Arc<Self>, String> {
        let bearer_token = generate_ephemeral_token()?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "Could not initialize WeChat bridge HTTP client.".to_owned())?;
        let poll_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(upstream.login_poll_timeout_secs.max(3)))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "Could not initialize WeChat bridge poll client.".to_owned())?;

        let state = Arc::new(BridgeState {
            bearer_token: bearer_token.clone(),
            secrets_dir,
            upstream,
            http,
            poll_http,
            sessions: Mutex::new(HashMap::new()),
            next_generation: AtomicU64::new(1),
        });

        let app = Router::new()
            .route("/sessions/{id}/start", post(start_session_http))
            .route("/sessions/{id}/status", get(status_session_http))
            .route("/sessions/{id}/sync", post(sync_session_http))
            .route("/sessions/{id}/send", post(send_session_http))
            .route("/sessions/{id}/logout", post(logout_session_http))
            .with_state(Arc::clone(&state));

        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .map_err(|err| format!("Could not bind built-in WeChat bridge on 127.0.0.1: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("Could not inspect built-in WeChat bridge address: {err}"))?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.wait_for(|v| *v).await;
                })
                .await;
        });

        Ok(Arc::new(Self {
            addr,
            bearer_token,
            state,
            shutdown_tx,
        }))
    }

    pub(crate) fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    pub(crate) fn bearer_token(&self) -> &str {
        &self.bearer_token
    }
}

impl Drop for BuiltInWeChatBridge {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        let mut guard = self
            .state
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in guard.values_mut() {
            entry.cancel_task();
        }
        guard.clear();
    }
}

// ---------------------------------------------------------------------------
// Auth, validation & encrypted disk persistence
// ---------------------------------------------------------------------------

pub(crate) fn generate_ephemeral_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Could not generate ephemeral WeChat bridge bearer token.".to_owned())?;
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn generate_device_id() -> String {
    let mut bytes = [0u8; 8];
    if SystemRandom::new().fill(&mut bytes).is_ok() {
        let n = u64::from_le_bytes(bytes) % 1_000_000_000_000_000;
        return format!("e{n:015}");
    }
    format!("e{:015}", (now().unsigned_abs()) % 1_000_000_000_000_000)
}

fn authorize_bearer(headers: &HeaderMap, expected_token: &str) -> bool {
    let Some(raw) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(provided) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    !provided.is_empty() && constant_time_eq(provided.as_bytes(), expected_token.as_bytes())
}

fn validate_account_id(id: &str) -> Result<&str, String> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("Invalid WeChat bridge account ID.".to_owned());
    }
    Ok(id)
}

fn session_file_path(secrets_dir: &Path, account_id: &str) -> Result<PathBuf, String> {
    let clean = validate_account_id(account_id)?;
    Ok(secrets_dir
        .join(BRIDGE_SESSIONS_DIR)
        .join(format!("{clean}.enc")))
}

fn ensure_bridge_sessions_dir(secrets_dir: &Path) -> Result<PathBuf, String> {
    let dir = secrets_dir.join(BRIDGE_SESSIONS_DIR);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|_| "Could not create private WeChat bridge sessions directory.".to_owned())?;
    let mode = fs::symlink_metadata(&dir)
        .map_err(|_| "Could not inspect WeChat bridge sessions directory.".to_owned())?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

pub(crate) fn save_persisted_session(
    secrets_dir: &Path,
    account_id: &str,
    session: &ActiveSession,
) -> Result<(), String> {
    let clean = validate_account_id(account_id)?;
    let key = load_or_create_local_key(secrets_dir)?;
    let dir = ensure_bridge_sessions_dir(secrets_dir)?;
    let path = dir.join(format!("{clean}.enc"));

    let serialized = serde_json::to_vec(session)
        .map_err(|_| "Could not serialize WeChat bridge session.".to_owned())?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| "Could not generate encryption nonce for WeChat session.".to_owned())?;
    let aad_str = format!("wechat_bridge_session:{clean}");
    let mut buffer = serialized;
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad_str.as_bytes()),
        &mut buffer,
    )
    .map_err(|_| "Could not encrypt WeChat bridge session.".to_owned())?;

    let mut out = Vec::with_capacity(NONCE_LEN + buffer.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&buffer);

    let tmp = dir.join(format!("{clean}.{}.tmp", random_hex_id()));
    {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| "Could not create temporary WeChat session file.".to_owned())?;
        file.write_all(&out)
            .map_err(|_| "Could not write encrypted WeChat session file.".to_owned())?;
        let _ = file.sync_all();
    }
    fs::rename(&tmp, &path).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "Could not persist encrypted WeChat session file.".to_owned()
    })?;
    Ok(())
}

pub(crate) fn load_persisted_session(
    secrets_dir: &Path,
    account_id: &str,
) -> Result<Option<ActiveSession>, String> {
    let clean = validate_account_id(account_id)?;
    let path = session_file_path(secrets_dir, clean)?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path)
        .map_err(|_| "Could not read encrypted WeChat bridge session file.".to_owned())?;
    if bytes.len() <= NONCE_LEN {
        return Err("Stored WeChat bridge session file is truncated.".to_owned());
    }
    let key = load_or_create_local_key(secrets_dir)?;
    let nonce = Nonce::try_assume_unique_for_key(&bytes[..NONCE_LEN])
        .map_err(|_| "Invalid WeChat bridge session encryption nonce.".to_owned())?;
    let aad_str = format!("wechat_bridge_session:{clean}");
    let mut ciphertext = bytes[NONCE_LEN..].to_vec();
    let plaintext = key
        .open_in_place(nonce, Aad::from(aad_str.as_bytes()), &mut ciphertext)
        .map_err(|_| "Could not decrypt WeChat bridge session.".to_owned())?;
    let session: ActiveSession = serde_json::from_slice(plaintext)
        .map_err(|_| "Decrypted WeChat bridge session is invalid JSON.".to_owned())?;
    Ok(Some(session))
}

pub(crate) fn delete_persisted_session(secrets_dir: &Path, account_id: &str) {
    if let Ok(path) = session_file_path(secrets_dir, account_id)
        && path.exists()
    {
        let _ = fs::remove_file(path);
    }
}

// ---------------------------------------------------------------------------
// WeChat Web / UOS protocol parsers & formatters
// ---------------------------------------------------------------------------

pub(crate) fn qr_payload_for_uuid(qr_url_base: &str, uuid: &str) -> String {
    format!("{}/{}", qr_url_base.trim_end_matches('/'), uuid.trim())
}

pub(crate) fn parse_jslogin_response(body: &str) -> Result<String, String> {
    static CODE_RE: OnceLock<Regex> = OnceLock::new();
    static UUID_RE: OnceLock<Regex> = OnceLock::new();
    let code_re = CODE_RE.get_or_init(|| {
        Regex::new(r#"window\.QRLogin\.code\s*=\s*(\d+)"#).expect("valid regex")
    });
    let uuid_re = UUID_RE.get_or_init(|| {
        Regex::new(r#"window\.QRLogin\.uuid\s*=\s*"([^"]+)""#).expect("valid regex")
    });
    let code = code_re
        .captures(body)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i32>().ok())
        .ok_or_else(|| "WeChat QR login endpoint returned an unexpected response.".to_owned())?;
    if code != 200 {
        return Err(format!(
            "WeChat QR login endpoint rejected request (code {code})."
        ));
    }
    let uuid = uuid_re
        .captures(body)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "WeChat QR login response did not include a UUID.".to_owned())?;
    Ok(uuid.to_owned())
}

pub(crate) fn parse_login_poll_response(body: &str) -> LoginPollResult {
    static CODE_RE: OnceLock<Regex> = OnceLock::new();
    static REDIRECT_RE: OnceLock<Regex> = OnceLock::new();
    let code_re =
        CODE_RE.get_or_init(|| Regex::new(r#"window\.code\s*=\s*(\d+)"#).expect("valid regex"));
    let redirect_re = REDIRECT_RE.get_or_init(|| {
        Regex::new(r#"window\.redirect_uri\s*=\s*"([^"]+)""#).expect("valid regex")
    });
    let code = code_re
        .captures(body)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i32>().ok());
    match code {
        Some(408) => LoginPollResult::Waiting,
        Some(201) => LoginPollResult::Scanned,
        Some(200) => {
            if let Some(uri) = redirect_re
                .captures(body)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim())
                .filter(|s| !s.is_empty())
            {
                LoginPollResult::Confirmed {
                    redirect_uri: uri.to_owned(),
                }
            } else {
                LoginPollResult::Unknown {
                    code: Some(200),
                    raw: body.chars().take(200).collect(),
                }
            }
        }
        Some(400 | 500 | 0) => LoginPollResult::Expired,
        other => LoginPollResult::Unknown {
            code: other,
            raw: body.chars().take(200).collect(),
        },
    }
}

pub(crate) fn format_tencent_error(code: i64, raw_message: &str) -> String {
    let msg = raw_message.trim();
    let lower = msg.to_ascii_lowercase();
    let mentions_unavailable = lower.contains("unavailable for your account")
        || lower.contains("service is unavailable for your account")
        || msg.contains("暂不对");
    if mentions_unavailable {
        return format!(
            "Web WeChat is unavailable for your account (Tencent code {code}: {msg}). Tencent blocks Legacy Web WeChat on most overseas and newer personal accounts — use WeCom (Enterprise WeChat) instead."
        );
    }
    let mentions_desktop_block = msg.contains("不能登录网页微信")
        || msg.contains("桌面")
        || lower.contains("desktop")
        || lower.contains("account security")
        || lower.contains("log in on");
    match code {
        1203 | 1205 => {
            let detail = if msg.is_empty() {
                "Tencent restricted Web WeChat access for this account."
            } else {
                msg
            };
            format!(
                "WeChat blocked Web login (Tencent code {code}: {detail}). Many newer personal WeChat accounts require WeChat Desktop/Mobile instead of Web WeChat; use WeCom, Official Account, or configure a custom external bridge under Advanced."
            )
        }
        1100 | 1101 | 1102 => {
            let detail = if msg.is_empty() {
                "Session logged out or rejected on mobile."
            } else {
                msg
            };
            format!(
                "WeChat session rejected or logged out (Tencent code {code}: {detail}). Click Reconnect to scan a fresh QR code, or verify the login prompt on your phone."
            )
        }
        _ if mentions_desktop_block => {
            format!(
                "WeChat requires desktop/mobile login for this account (Tencent code {code}: {msg}). Use WeCom, Official Account, or a custom external bridge under Advanced."
            )
        }
        _ => {
            if msg.is_empty() {
                format!("WeChat returned protocol error code {code}.")
            } else {
                format!("WeChat returned error (code {code}): {msg}")
            }
        }
    }
}

pub(crate) fn parse_newloginpage_xml(body: &str) -> Result<LoginCredentials, String> {
    let trimmed = body.trim();
    let doc = roxmltree::Document::parse(trimmed).map_err(|_| {
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.contains("不能登录网页微信")
            || lower.contains("log in on")
            || lower.contains("unavailable for your account")
            || lower.contains("service is unavailable for your account")
            || trimmed.contains("暂不对")
        {
            format_tencent_error(1205, trimmed)
        } else {
            "WeChat login redirect returned unreadable XML.".to_owned()
        }
    })?;
    let root = doc.root_element();
    let child = |tag: &str| -> Option<String> {
        root.children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(tag))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let ret = child("ret")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let message = child("message").unwrap_or_default();
    if ret != 0 {
        return Err(format_tencent_error(ret, &message));
    }
    let skey = child("skey").ok_or_else(|| {
        if !message.is_empty() {
            return format_tencent_error(1205, &message);
        }
        let body_text: String = root
            .descendants()
            .filter(|n| n.is_text())
            .filter_map(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let lower = body_text.to_ascii_lowercase();
        if body_text.contains("不能登录网页微信")
            || lower.contains("log in on")
            || lower.contains("unavailable for your account")
            || lower.contains("service is unavailable for your account")
            || body_text.contains("暂不对")
        {
            format_tencent_error(1205, &body_text)
        } else {
            "WeChat login response did not include skey.".to_owned()
        }
    })?;
    let wxsid = child("wxsid")
        .ok_or_else(|| "WeChat login response did not include wxsid.".to_owned())?;
    let wxuin = child("wxuin")
        .ok_or_else(|| "WeChat login response did not include wxuin.".to_owned())?;
    let pass_ticket = child("pass_ticket").unwrap_or_default();
    Ok(LoginCredentials {
        skey,
        wxsid,
        wxuin,
        pass_ticket,
    })
}

pub(crate) fn derive_api_base_and_sync_host(
    redirect_uri: &str,
    allow_loopback: bool,
) -> Result<(String, String), String> {
    let parsed = reqwest::Url::parse(redirect_uri)
        .map_err(|_| "WeChat returned an invalid login redirect URL.".to_owned())?;
    let host = parsed
        .host_str()
        .ok_or_else(|| "WeChat login redirect URL is missing host.".to_owned())?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    let is_tencent = host.ends_with(".qq.com")
        || host == "qq.com"
        || host.ends_with(".wechat.com")
        || host == "wechat.com";

    match parsed.scheme() {
        "https" if is_tencent || (allow_loopback && is_loopback) => {}
        "http" if allow_loopback && is_loopback => {}
        _ => {
            return Err(format!(
                "Refused unexpected WeChat redirect host '{}'.",
                host
            ));
        }
    }

    let origin = if let Some(port) = parsed.port() {
        format!("{}://{}:{port}", parsed.scheme(), host)
    } else {
        format!("{}://{}", parsed.scheme(), host)
    };
    let base_uri = format!("{origin}/cgi-bin/mmwebwx-bin");
    let sync_host = if is_loopback {
        origin
    } else if host.starts_with("webpush.") {
        format!("https://{host}")
    } else {
        format!("https://webpush.{host}")
    };
    Ok((base_uri, sync_host))
}

fn unescape_wechat_text(raw: &str) -> String {
    raw.replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

pub(crate) fn parse_add_msg_list(
    items: &[Value],
    self_user_name: &str,
    contacts: &HashMap<String, ContactInfo>,
) -> Vec<Value> {
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let msg_type = obj.get("MsgType").and_then(Value::as_i64).unwrap_or(1);
        // MsgType 51 is Web WeChat's internal status-notify heartbeat; skip it.
        if msg_type == 51 {
            continue;
        }
        let msg_id = obj
            .get("MsgId")
            .or_else(|| obj.get("NewMsgId"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("wx_{}", random_hex_id()));

        let from_user = obj
            .get("FromUserName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let to_user = obj
            .get("ToUserName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if from_user.is_empty() && to_user.is_empty() {
            continue;
        }

        let from_me = !self_user_name.is_empty() && from_user == self_user_name;
        let is_group = from_user.ends_with("@chatroom")
            || to_user.ends_with("@chatroom")
            || from_user.starts_with("@@")
            || to_user.starts_with("@@");

        let chat_id = if is_group {
            if from_user.ends_with("@chatroom") || from_user.starts_with("@@") {
                from_user
            } else {
                to_user
            }
        } else if from_me {
            to_user
        } else {
            from_user
        };
        if chat_id.is_empty() {
            continue;
        }

        let raw_content = obj
            .get("Content")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (sender_id, content_str) = if is_group && !from_me {
            if let Some((prefix, rest)) = raw_content.split_once(":<br/>") {
                (prefix.trim().to_owned(), rest.trim_start_matches('\n'))
            } else if let Some((prefix, rest)) = raw_content.split_once(":\n") {
                (prefix.trim().to_owned(), rest)
            } else {
                (from_user.to_owned(), raw_content)
            }
        } else {
            (from_user.to_owned(), raw_content)
        };

        let (body, media_type): (String, Option<&str>) = match msg_type {
            1 => (unescape_wechat_text(content_str), None),
            3 => ("[image]".to_owned(), Some("image")),
            34 => ("[voice]".to_owned(), Some("voice")),
            43 | 62 => ("[video]".to_owned(), Some("video")),
            47 => ("[sticker]".to_owned(), Some("sticker")),
            49 => {
                let file_name = obj
                    .get("FileName")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let body = file_name
                    .map(|f| format!("[file: {f}]"))
                    .unwrap_or_else(|| "[link]".to_owned());
                (body, Some("app"))
            }
            10000 => (unescape_wechat_text(content_str), Some("system")),
            _ => {
                let clean = unescape_wechat_text(content_str);
                let body = if clean.trim().is_empty() {
                    format!("[message type {msg_type}]")
                } else {
                    clean
                };
                (body, Some("other"))
            }
        };

        let chat_title = contacts
            .get(chat_id)
            .map(|c| c.display_name().to_owned())
            .unwrap_or_else(|| chat_id.to_owned());
        let sender_name = contacts
            .get(&sender_id)
            .map(|c| c.display_name().to_owned())
            .unwrap_or_else(|| sender_id.clone());

        let create_time = obj.get("CreateTime").and_then(Value::as_i64);
        let timestamp_ms = match create_time {
            Some(v) if v > 0 && v < 10_000_000_000 => v.saturating_mul(1000),
            Some(v) if v >= 10_000_000_000 => v,
            _ => now(),
        };

        out.push(json!({
            "id": msg_id,
            "chat_id": chat_id,
            "chat_type": if is_group { "group" } else { "user" },
            "chat_title": chat_title,
            "is_group": is_group,
            "sender_id": sender_id,
            "sender_name": sender_name,
            "from_me": from_me,
            "body": body,
            "media_type": media_type,
            "timestamp_ms": timestamp_ms,
        }));
    }
    out
}

// ---------------------------------------------------------------------------
// Upstream WeChat HTTP operations
// ---------------------------------------------------------------------------

async fn fetch_login_uuid(
    http: &reqwest::Client,
    upstream: &WeChatUpstreamConfig,
) -> Result<(String, String), String> {
    let ts = now();
    let encoded_redirect =
        utf8_percent_encode(&upstream.redirect_uri, NON_ALPHANUMERIC).to_string();
    let query = format!(
        "jslogin?appid={}&redirect_uri={encoded_redirect}&fun=new&lang=en_US&_={ts}",
        upstream.appid
    );
    let primary_base = upstream.login_base.trim_end_matches('/').to_owned();
    let primary_url = format!("{primary_base}/{query}");
    match fetch_login_uuid_from_url(http, &primary_url).await {
        Ok(uuid) => Ok((uuid, primary_base)),
        Err(primary_err) => {
            if let Some(ref fallback) = upstream.fallback_login_base {
                let fallback_base = fallback.trim_end_matches('/').to_owned();
                let fallback_url = format!("{fallback_base}/{query}");
                fetch_login_uuid_from_url(http, &fallback_url)
                    .await
                    .map(|uuid| (uuid, fallback_base))
                    .map_err(|_| primary_err)
            } else {
                Err(primary_err)
            }
        }
    }
}

async fn fetch_login_uuid_from_url(http: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = http
        .get(url)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
        .header(reqwest::header::REFERER, "https://wx2.qq.com/")
        .send()
        .await
        .map_err(|err| format!("Could not reach WeChat QR login server: {}", err.without_url()))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|err| format!("Could not read WeChat QR login response: {}", err.without_url()))?;
    if !status.is_success() {
        return Err(format!(
            "WeChat QR login server returned HTTP {status}."
        ));
    }
    parse_jslogin_response(&body)
}

async fn poll_login_once(
    http: &reqwest::Client,
    login_base: &str,
    uuid: &str,
    tip: u8,
) -> Result<LoginPollResult, String> {
    let ts = now();
    let r = !(ts / 1000) as i32;
    let encoded_uuid = utf8_percent_encode(uuid, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/cgi-bin/mmwebwx-bin/login?loginicon=true&uuid={encoded_uuid}&tip={tip}&r={r}&_={ts}",
        login_base.trim_end_matches('/')
    );
    let resp = match http
        .get(&url)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
        .header(reqwest::header::REFERER, "https://wx2.qq.com/")
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) if err.is_timeout() => return Ok(LoginPollResult::Waiting),
        Err(err) => {
            return Err(format!(
                "Could not poll WeChat QR login status: {}",
                err.without_url()
            ));
        }
    };
    let status = resp.status();
    let body = resp.text().await.map_err(|err| {
        format!(
            "Could not read WeChat QR poll response: {}",
            err.without_url()
        )
    })?;
    if !status.is_success() {
        return Err(format!("WeChat QR poll returned HTTP {status}."));
    }
    Ok(parse_login_poll_response(&body))
}

async fn complete_web_login(
    http: &reqwest::Client,
    upstream: &WeChatUpstreamConfig,
    redirect_uri: &str,
) -> Result<ActiveSession, String> {
    let (base_uri, sync_host) =
        derive_api_base_and_sync_host(redirect_uri, upstream.allow_loopback_upstream)?;
    let full_redirect = if redirect_uri.contains("fun=new") {
        redirect_uri.to_owned()
    } else if redirect_uri.contains('?') {
        format!("{redirect_uri}&fun=new&version=v2&lang=en_US")
    } else {
        format!("{redirect_uri}?fun=new&version=v2&lang=en_US")
    };

    let resp = http
        .get(&full_redirect)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
        .header(reqwest::header::REFERER, "https://wx2.qq.com/")
        .header("client-version", UOS_CLIENT_VERSION)
        .header("extspam", "swarmhub-uos")
        .send()
        .await
        .map_err(|err| format!("Could not complete WeChat login handshake: {}", err.without_url()))?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.text().await.map_err(|err| {
        format!(
            "Could not read WeChat login handshake response: {}",
            err.without_url()
        )
    })?;
    if !status.is_success() {
        return Err(format!("WeChat login handshake returned HTTP {status}."));
    }

    let creds = parse_newloginpage_xml(&body)?;
    let mut session = ActiveSession {
        base_uri,
        sync_host,
        skey: creds.skey,
        wxsid: creds.wxsid,
        wxuin: creds.wxuin,
        pass_ticket: creds.pass_ticket,
        device_id: generate_device_id(),
        cookies: HashMap::new(),
        sync_key: json!({ "Count": 0, "List": [] }),
        user_name: String::new(),
        nick_name: String::new(),
        contacts: HashMap::new(),
    };
    session.merge_set_cookies(&headers);

    // Initialize Web WeChat session (webwxinit)
    let ts = now();
    let r = !(ts / 1000) as i32;
    let pt = utf8_percent_encode(&session.pass_ticket, NON_ALPHANUMERIC).to_string();
    let init_url = format!("{}/webwxinit?r={r}&lang=en_US&pass_ticket={pt}", session.base_uri);
    let init_body = serde_json::to_string(&json!({
        "BaseRequest": session.base_request_json(),
    }))
    .unwrap_or_else(|_| "{}".to_owned());

    let mut init_req = http
        .post(&init_url)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
        .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
        .header("client-version", UOS_CLIENT_VERSION)
        .body(init_body);
    let cookie_str = session.cookie_header();
    if !cookie_str.is_empty() {
        init_req = init_req.header(reqwest::header::COOKIE, cookie_str);
    }
    let init_resp = init_req.send().await.map_err(|err| {
        format!(
            "Could not initialize WeChat session (webwxinit): {}",
            err.without_url()
        )
    })?;
    let init_status = init_resp.status();
    session.merge_set_cookies(init_resp.headers());
    let init_text = init_resp.text().await.map_err(|err| {
        format!(
            "Could not read WeChat webwxinit response: {}",
            err.without_url()
        )
    })?;
    if !init_status.is_success() {
        return Err(format!("WeChat webwxinit returned HTTP {init_status}."));
    }
    let init_json: Value = serde_json::from_str(&init_text)
        .map_err(|_| "WeChat webwxinit returned unreadable JSON.".to_owned())?;
    let ret = init_json["BaseResponse"]["Ret"].as_i64().unwrap_or(0);
    if ret != 0 {
        let errmsg = init_json["BaseResponse"]["ErrMsg"].as_str().unwrap_or("");
        return Err(format_tencent_error(ret, errmsg));
    }

    session.user_name = init_json["User"]["UserName"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    session.nick_name = init_json["User"]["NickName"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    if let Some(sk) = init_json.get("SyncKey").filter(|v| v.is_object()) {
        session.sync_key = sk.clone();
    }
    ingest_contacts_array(&mut session.contacts, init_json.get("ContactList"));

    // Best-effort status notify + contact list hydration
    let _ = send_status_notify(http, &session).await;
    let _ = fetch_contacts(http, &mut session).await;

    Ok(session)
}

fn ingest_contacts_array(contacts: &mut HashMap<String, ContactInfo>, raw: Option<&Value>) {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return;
    };
    for item in arr {
        let Some(user_name) = item["UserName"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let nick_name = item["NickName"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_owned();
        let remark_name = item["RemarkName"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_owned();
        contacts.insert(
            user_name.to_owned(),
            ContactInfo {
                user_name: user_name.to_owned(),
                nick_name,
                remark_name,
            },
        );
    }
}

async fn send_status_notify(http: &reqwest::Client, session: &ActiveSession) -> Result<(), ()> {
    let pt = utf8_percent_encode(&session.pass_ticket, NON_ALPHANUMERIC).to_string();
    let url = format!("{}/webwxstatusnotify?lang=en_US&pass_ticket={pt}", session.base_uri);
    let body = serde_json::to_string(&json!({
        "BaseRequest": session.base_request_json(),
        "Code": 3,
        "FromUserName": session.user_name,
        "ToUserName": session.user_name,
        "ClientMsgId": now(),
    }))
    .map_err(|_| ())?;
    let mut req = http
        .post(&url)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
        .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
        .body(body);
    let cookie_str = session.cookie_header();
    if !cookie_str.is_empty() {
        req = req.header(reqwest::header::COOKIE, cookie_str);
    }
    let _ = req.send().await;
    Ok(())
}

async fn fetch_contacts(http: &reqwest::Client, session: &mut ActiveSession) -> Result<(), ()> {
    let skey = utf8_percent_encode(&session.skey, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/webwxgetcontact?r={}&seq=0&skey={skey}",
        session.base_uri,
        now()
    );
    let mut req = http
        .get(&url)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT);
    let cookie_str = session.cookie_header();
    if !cookie_str.is_empty() {
        req = req.header(reqwest::header::COOKIE, cookie_str);
    }
    let resp = req.send().await.map_err(|_| ())?;
    if !resp.status().is_success() {
        return Err(());
    }
    let text = resp.text().await.map_err(|_| ())?;
    let val: Value = serde_json::from_str(&text).map_err(|_| ())?;
    ingest_contacts_array(&mut session.contacts, val.get("MemberList"));
    Ok(())
}

enum SessionOpError {
    LoggedOut(String),
    Restricted(String),
    Failed(String),
}

struct SyncOutcome {
    messages: Vec<Value>,
    new_cookies: HashMap<String, String>,
    new_sync_key: Option<Value>,
    mod_contacts: HashMap<String, ContactInfo>,
}

async fn sync_active_session(
    http: &reqwest::Client,
    session: &mut ActiveSession,
) -> Result<SyncOutcome, SessionOpError> {
    let sid = utf8_percent_encode(&session.wxsid, NON_ALPHANUMERIC).to_string();
    let skey = utf8_percent_encode(&session.skey, NON_ALPHANUMERIC).to_string();
    let pt = utf8_percent_encode(&session.pass_ticket, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/webwxsync?sid={sid}&skey={skey}&pass_ticket={pt}",
        session.base_uri
    );
    let rr = !(now() / 1000) as i32;
    let body = serde_json::to_string(&json!({
        "BaseRequest": session.base_request_json(),
        "SyncKey": session.sync_key,
        "rr": rr,
    }))
    .map_err(|_| SessionOpError::Failed("Could not serialize WeChat sync request.".to_owned()))?;

    let mut req = http
        .post(&url)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
        .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
        .header("client-version", UOS_CLIENT_VERSION)
        .body(body);
    let cookie_str = session.cookie_header();
    if !cookie_str.is_empty() {
        req = req.header(reqwest::header::COOKIE, cookie_str);
    }
    let resp = req.send().await.map_err(|err| {
        SessionOpError::Failed(format!(
            "Could not reach WeChat sync server: {}",
            err.without_url()
        ))
    })?;
    let status = resp.status();
    let new_cookies = extract_set_cookies(resp.headers());
    session.cookies.extend(new_cookies.clone());
    let text = resp.text().await.map_err(|err| {
        SessionOpError::Failed(format!(
            "Could not read WeChat sync response: {}",
            err.without_url()
        ))
    })?;
    if !status.is_success() {
        return Err(SessionOpError::Failed(format!(
            "WeChat sync server returned HTTP {status}."
        )));
    }
    let val: Value = serde_json::from_str(&text)
        .map_err(|_| SessionOpError::Failed("WeChat sync returned unreadable JSON.".to_owned()))?;
    let ret = val["BaseResponse"]["Ret"].as_i64().unwrap_or(0);
    if ret != 0 {
        let errmsg = val["BaseResponse"]["ErrMsg"].as_str().unwrap_or("");
        let msg = format_tencent_error(ret, errmsg);
        return match ret {
            1100 | 1101 | 1102 => Err(SessionOpError::LoggedOut(msg)),
            1203 | 1205 => Err(SessionOpError::Restricted(msg)),
            _ => Err(SessionOpError::Failed(msg)),
        };
    }

    let has_sync_key_entries = |v: &Value| {
        v["Count"].as_i64().unwrap_or(0) > 0
            && v["List"].as_array().is_none_or(|arr| !arr.is_empty())
    };
    let new_sync_key = val
        .get("SyncKey")
        .filter(|v| has_sync_key_entries(v))
        .or_else(|| {
            val.get("SyncCheckKey")
                .filter(|v| has_sync_key_entries(v))
        })
        .cloned();
    if let Some(ref sk) = new_sync_key {
        session.sync_key = sk.clone();
    }
    let mut mod_contacts = HashMap::new();
    ingest_contacts_array(&mut mod_contacts, val.get("ModContactList"));
    session.contacts.extend(mod_contacts.clone());
    let add_msgs = val
        .get("AddMsgList")
        .and_then(Value::as_array)
        .map(|arr| parse_add_msg_list(arr, &session.user_name, &session.contacts))
        .unwrap_or_default();
    Ok(SyncOutcome {
        messages: add_msgs,
        new_cookies,
        new_sync_key,
        mod_contacts,
    })
}

async fn send_active_session(
    http: &reqwest::Client,
    session: &ActiveSession,
    chat_id: &str,
    text: &str,
) -> Result<(String, HashMap<String, String>), SessionOpError> {
    let pt = utf8_percent_encode(&session.pass_ticket, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/webwxsendmsg?lang=en_US&pass_ticket={pt}",
        session.base_uri
    );
    let mut rnd = [0u8; 2];
    let suffix = if SystemRandom::new().fill(&mut rnd).is_ok() {
        u16::from_le_bytes(rnd) % 10_000
    } else {
        1234
    };
    let local_id = format!("{}{suffix:04}", now());
    let body = serde_json::to_string(&json!({
        "BaseRequest": session.base_request_json(),
        "Msg": {
            "Type": 1,
            "Content": text,
            "FromUserName": session.user_name,
            "ToUserName": chat_id,
            "LocalID": local_id,
            "ClientMsgId": local_id,
        },
        "Scene": 0,
    }))
    .map_err(|_| SessionOpError::Failed("Could not serialize WeChat send payload.".to_owned()))?;

    let mut req = http
        .post(&url)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
        .header(reqwest::header::CONTENT_TYPE, "application/json;charset=UTF-8")
        .header("client-version", UOS_CLIENT_VERSION)
        .body(body);
    let cookie_str = session.cookie_header();
    if !cookie_str.is_empty() {
        req = req.header(reqwest::header::COOKIE, cookie_str);
    }
    let resp = req.send().await.map_err(|err| {
        SessionOpError::Failed(format!(
            "Could not reach WeChat send server: {}",
            err.without_url()
        ))
    })?;
    let status = resp.status();
    let new_cookies = extract_set_cookies(resp.headers());
    let resp_text = resp.text().await.map_err(|err| {
        SessionOpError::Failed(format!(
            "Could not read WeChat send response: {}",
            err.without_url()
        ))
    })?;
    if !status.is_success() {
        return Err(SessionOpError::Failed(format!(
            "WeChat send server returned HTTP {status}."
        )));
    }
    let val: Value = serde_json::from_str(&resp_text)
        .map_err(|_| SessionOpError::Failed("WeChat send returned unreadable JSON.".to_owned()))?;
    let ret = val["BaseResponse"]["Ret"].as_i64().unwrap_or(0);
    if ret != 0 {
        let errmsg = val["BaseResponse"]["ErrMsg"].as_str().unwrap_or("");
        let msg = format_tencent_error(ret, errmsg);
        return match ret {
            1100 | 1101 | 1102 => Err(SessionOpError::LoggedOut(msg)),
            1203 | 1205 => Err(SessionOpError::Restricted(msg)),
            _ => Err(SessionOpError::Failed(msg)),
        };
    }
    let msg_id = val["MsgID"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(local_id);
    Ok((msg_id, new_cookies))
}

async fn logout_active_session(http: &reqwest::Client, session: &ActiveSession) {
    let skey = utf8_percent_encode(&session.skey, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/webwxlogout?redirect=1&type=1&skey={skey}",
        session.base_uri
    );
    let form = format!(
        "sid={}&uin={}",
        utf8_percent_encode(&session.wxsid, NON_ALPHANUMERIC),
        utf8_percent_encode(&session.wxuin, NON_ALPHANUMERIC),
    );
    let mut req = http
        .post(&url)
        .header(reqwest::header::USER_AGENT, BROWSER_USER_AGENT)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(form);
    let cookie_str = session.cookie_header();
    if !cookie_str.is_empty() {
        req = req.header(reqwest::header::COOKIE, cookie_str);
    }
    let _ = req.send().await;
}

// ---------------------------------------------------------------------------
// Background pairing task
// ---------------------------------------------------------------------------

fn spawn_pairing_task(
    state: Arc<BridgeState>,
    account_id: String,
    generation: u64,
    initial_uuid: String,
    initial_login_base: String,
) -> watch::Sender<bool> {
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut uuid = initial_uuid;
        let mut login_base = initial_login_base;
        let mut tip: u8 = 1;
        let mut refreshes: u32 = 0;

        loop {
            if *cancel_rx.borrow() {
                break;
            }
            let poll_fut = poll_login_once(&state.poll_http, &login_base, &uuid, tip);
            let poll_res = tokio::select! {
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = poll_fut => res,
            };

            match poll_res {
                Ok(LoginPollResult::Waiting) => {}
                Ok(LoginPollResult::Scanned) => {
                    tip = 0;
                    let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    if *cancel_rx.borrow() {
                        break;
                    }
                    if let Some(entry) = guard.get_mut(&account_id)
                        && entry.generation == generation
                        && let SessionState::Pairing {
                            ref mut scanned,
                            ref mut last_error,
                            ..
                        } = entry.state
                    {
                        *scanned = true;
                        *last_error = None;
                    } else {
                        break;
                    }
                }
                Ok(LoginPollResult::Confirmed { redirect_uri }) => {
                    if *cancel_rx.borrow() {
                        break;
                    }
                    let complete_fut =
                        complete_web_login(&state.http, &state.upstream, &redirect_uri);
                    let complete_res = tokio::select! {
                        changed = cancel_rx.changed() => {
                            if changed.is_err() || *cancel_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        res = complete_fut => res,
                    };
                    match complete_res {
                        Ok(active) => {
                            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                            if !*cancel_rx.borrow()
                                && let Some(entry) = guard.get_mut(&account_id)
                                && entry.generation == generation
                                && matches!(entry.state, SessionState::Pairing { .. })
                            {
                                let _ = save_persisted_session(
                                    &state.secrets_dir,
                                    &account_id,
                                    &active,
                                );
                                entry.generation = state.next_generation();
                                entry.state = SessionState::Connected {
                                    session: active,
                                    pending_messages: Vec::new(),
                                };
                                entry.cancel_poller = None;
                            }
                        }
                        Err(err) => {
                            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                            if !*cancel_rx.borrow()
                                && let Some(entry) = guard.get_mut(&account_id)
                                && entry.generation == generation
                                && matches!(entry.state, SessionState::Pairing { .. })
                            {
                                entry.state = SessionState::Error { message: err };
                                entry.cancel_poller = None;
                            }
                        }
                    }
                    break;
                }
                Ok(LoginPollResult::Expired) => {
                    if refreshes >= state.upstream.max_qr_refreshes {
                        let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                        if !*cancel_rx.borrow()
                            && let Some(entry) = guard.get_mut(&account_id)
                            && entry.generation == generation
                            && matches!(entry.state, SessionState::Pairing { .. })
                        {
                            entry.state = SessionState::Error {
                                message:
                                    "WeChat QR code expired. Click Refresh QR or Reconnect to generate a new QR code."
                                        .to_owned(),
                            };
                            entry.cancel_poller = None;
                        }
                        break;
                    }
                    refreshes += 1;
                    if *cancel_rx.borrow() {
                        break;
                    }
                    let fetch_fut = fetch_login_uuid(&state.http, &state.upstream);
                    let fetch_res = tokio::select! {
                        changed = cancel_rx.changed() => {
                            if changed.is_err() || *cancel_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        res = fetch_fut => res,
                    };
                    match fetch_res {
                        Ok((next_uuid, next_login_base)) => {
                            let qr = qr_payload_for_uuid(&state.upstream.qr_url_base, &next_uuid);
                            let qr_expires_ms = now().saturating_add(QR_TTL_MS);
                            uuid = next_uuid;
                            login_base = next_login_base;
                            tip = 1;
                            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                            if !*cancel_rx.borrow()
                                && let Some(entry) = guard.get_mut(&account_id)
                                && entry.generation == generation
                                && matches!(entry.state, SessionState::Pairing { .. })
                            {
                                entry.state = SessionState::Pairing {
                                    qr,
                                    qr_expires_ms,
                                    scanned: false,
                                    last_error: None,
                                };
                            } else {
                                break;
                            }
                        }
                        Err(err) => {
                            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                            if !*cancel_rx.borrow()
                                && let Some(entry) = guard.get_mut(&account_id)
                                && entry.generation == generation
                                && matches!(entry.state, SessionState::Pairing { .. })
                            {
                                entry.state = SessionState::Error { message: err };
                                entry.cancel_poller = None;
                            }
                            break;
                        }
                    }
                }
                Ok(LoginPollResult::Unknown { code, raw }) => {
                    let msg = format!(
                        "WeChat QR login returned unexpected status ({:?}): {}",
                        code, raw
                    );
                    let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    if !*cancel_rx.borrow()
                        && let Some(entry) = guard.get_mut(&account_id)
                        && entry.generation == generation
                        && matches!(entry.state, SessionState::Pairing { .. })
                    {
                        entry.state = SessionState::Error { message: msg };
                        entry.cancel_poller = None;
                    }
                    break;
                }
                Err(err) => {
                    {
                        let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                        if *cancel_rx.borrow() {
                            break;
                        }
                        if let Some(entry) = guard.get_mut(&account_id)
                            && entry.generation == generation
                            && let SessionState::Pairing {
                                ref mut last_error, ..
                            } = entry.state
                        {
                            *last_error = Some(err);
                        } else {
                            break;
                        }
                    }
                    let backoff = tokio::time::sleep(Duration::from_secs(2));
                    tokio::select! {
                        changed = cancel_rx.changed() => {
                            if changed.is_err() || *cancel_rx.borrow() {
                                break;
                            }
                        }
                        _ = backoff => {}
                    }
                }
            }
        }
    });
    cancel_tx
}

// ---------------------------------------------------------------------------
// Bridge HTTP handlers (exact contract expected by WeChatManager)
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct StartBody {
    #[serde(default)]
    #[allow(dead_code)]
    session_mode: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    session_token: Option<String>,
}

#[derive(Deserialize)]
struct SendBody {
    chat_id: String,
    text: String,
    #[serde(default)]
    #[allow(dead_code)]
    reply_to: Option<String>,
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Unauthorized WeChat bridge request." })),
    )
        .into_response()
}

fn bad_request_response(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg.into() }))).into_response()
}

fn session_status_json(state: &SessionState) -> Value {
    match state {
        SessionState::Pairing {
            qr,
            qr_expires_ms,
            scanned,
            last_error,
        } => json!({
            "status": "pairing",
            "qr": qr,
            "qr_expires_ms": qr_expires_ms,
            "scanned": scanned,
            "error": last_error,
        }),
        SessionState::Connected { session, .. } => {
            let display = (!session.nick_name.trim().is_empty()).then(|| session.nick_name.clone());
            let handle = (!session.user_name.trim().is_empty()).then(|| session.user_name.clone());
            json!({
                "status": "connected",
                "display_name": display,
                "account_handle": handle,
                "wxid": handle,
            })
        }
        SessionState::Error { message } => json!({
            "status": "error",
            "error": message,
        }),
        SessionState::Disconnected => json!({
            "status": "disconnected",
        }),
    }
}

async fn start_session_http(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    AxumPath(account_id): AxumPath<String>,
    _body: Option<Json<StartBody>>,
) -> Response {
    if !authorize_bearer(&headers, &state.bearer_token) {
        return unauthorized_response();
    }
    if let Err(err) = validate_account_id(&account_id) {
        return bad_request_response(err);
    }

    // 1. If already connected in memory, return immediately.
    let (was_pairing, initial_gen, persisted) = {
        let guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(&account_id) {
            Some(entry) if matches!(entry.state, SessionState::Connected { .. }) => {
                return Json(session_status_json(&entry.state)).into_response();
            }
            Some(entry) if matches!(entry.state, SessionState::Pairing { .. }) => {
                (true, Some(entry.generation), None)
            }
            other => {
                let restored = load_persisted_session(&state.secrets_dir, &account_id)
                    .ok()
                    .flatten();
                (false, other.map(|e| e.generation), restored)
            }
        }
    };

    // 2. If not explicitly refreshing an active pairing QR, try restoring encrypted disk session.
    if !was_pairing
        && let Some(mut restored) = persisted
    {
        match sync_active_session(&state.http, &mut restored).await {
            Ok(outcome) => {
                let connected = SessionState::Connected {
                    session: restored.clone(),
                    pending_messages: outcome.messages,
                };
                let resp_json = session_status_json(&connected);
                let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let still_on_disk = session_file_path(&state.secrets_dir, &account_id)
                    .map(|p| p.exists())
                    .unwrap_or(false);
                if still_on_disk && guard.get(&account_id).map(|e| e.generation) == initial_gen {
                    let _ = save_persisted_session(&state.secrets_dir, &account_id, &restored);
                    if let Some(prev) = guard.get_mut(&account_id) {
                        prev.cancel_task();
                    }
                    guard.insert(
                        account_id,
                        SessionEntry {
                            generation: state.next_generation(),
                            state: connected,
                            cancel_poller: None,
                        },
                    );
                    return Json(resp_json).into_response();
                }
                return Json(session_status_json(&SessionState::Disconnected)).into_response();
            }
            Err(SessionOpError::LoggedOut(_) | SessionOpError::Restricted(_)) => {
                let guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                if guard.get(&account_id).map(|e| e.generation) == initial_gen {
                    delete_persisted_session(&state.secrets_dir, &account_id);
                }
            }
            Err(SessionOpError::Failed(err)) => {
                // Keep the encrypted disk session intact on transient network/HTTP errors.
                let err_state = SessionState::Error { message: err };
                let resp_json = session_status_json(&err_state);
                let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                if guard.get(&account_id).map(|e| e.generation) == initial_gen {
                    if let Some(prev) = guard.get_mut(&account_id) {
                        prev.cancel_task();
                    }
                    guard.insert(
                        account_id,
                        SessionEntry {
                            generation: state.next_generation(),
                            state: err_state,
                            cancel_poller: None,
                        },
                    );
                }
                return Json(resp_json).into_response();
            }
        }
    }

    // 3. Fetch a fresh live WeChat QR login UUID and spawn the background login poller.
    let (uuid, login_base) = match fetch_login_uuid(&state.http, &state.upstream).await {
        Ok(u) => u,
        Err(err) => {
            let err_state = SessionState::Error {
                message: err.clone(),
            };
            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard.get_mut(&account_id) {
                prev.cancel_task();
            }
            guard.insert(
                account_id,
                SessionEntry {
                    generation: state.next_generation(),
                    state: err_state.clone(),
                    cancel_poller: None,
                },
            );
            return Json(session_status_json(&err_state)).into_response();
        }
    };

    let qr = qr_payload_for_uuid(&state.upstream.qr_url_base, &uuid);
    let qr_expires_ms = now().saturating_add(QR_TTL_MS);
    let pairing_state = SessionState::Pairing {
        qr,
        qr_expires_ms,
        scanned: false,
        last_error: None,
    };
    let resp_json = session_status_json(&pairing_state);

    {
        let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.get_mut(&account_id) {
            prev.cancel_task();
        }
        let generation = state.next_generation();
        let cancel_tx = spawn_pairing_task(
            Arc::clone(&state),
            account_id.clone(),
            generation,
            uuid,
            login_base,
        );
        guard.insert(
            account_id,
            SessionEntry {
                generation,
                state: pairing_state,
                cancel_poller: Some(cancel_tx),
            },
        );
    }

    Json(resp_json).into_response()
}

async fn status_session_http(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    AxumPath(account_id): AxumPath<String>,
) -> Response {
    if !authorize_bearer(&headers, &state.bearer_token) {
        return unauthorized_response();
    }
    if let Err(err) = validate_account_id(&account_id) {
        return bad_request_response(err);
    }

    let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.get(&account_id) {
        return Json(session_status_json(&entry.state)).into_response();
    }

    // Lazily hydrate persisted encrypted session from disk if available (e.g. after restart).
    if let Ok(Some(restored)) = load_persisted_session(&state.secrets_dir, &account_id) {
        let connected = SessionState::Connected {
            session: restored,
            pending_messages: Vec::new(),
        };
        let resp_json = session_status_json(&connected);
        guard.insert(
            account_id,
            SessionEntry {
                generation: state.next_generation(),
                state: connected,
                cancel_poller: None,
            },
        );
        return Json(resp_json).into_response();
    }

    Json(session_status_json(&SessionState::Disconnected)).into_response()
}

async fn sync_session_http(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    AxumPath(account_id): AxumPath<String>,
) -> Response {
    if !authorize_bearer(&headers, &state.bearer_token) {
        return unauthorized_response();
    }
    if let Err(err) = validate_account_id(&account_id) {
        return bad_request_response(err);
    }

    let (op_generation, mut session, mut buffered) = {
        let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get_mut(&account_id) {
            Some(entry) => match &mut entry.state {
                SessionState::Connected {
                    session,
                    pending_messages,
                } => (
                    entry.generation,
                    session.clone(),
                    std::mem::take(pending_messages),
                ),
                _ => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": "WeChat session is not connected yet." })),
                    )
                        .into_response();
                }
            },
            None => match load_persisted_session(&state.secrets_dir, &account_id) {
                Ok(Some(restored)) => {
                    let generation = state.next_generation();
                    guard.insert(
                        account_id.clone(),
                        SessionEntry {
                            generation,
                            state: SessionState::Connected {
                                session: restored.clone(),
                                pending_messages: Vec::new(),
                            },
                            cancel_poller: None,
                        },
                    );
                    (generation, restored, Vec::new())
                }
                _ => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": "WeChat session is not connected yet." })),
                    )
                        .into_response();
                }
            },
        }
    };

    match sync_active_session(&state.http, &mut session).await {
        Ok(mut outcome) => {
            buffered.append(&mut outcome.messages);
            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let still_connected = match guard.get_mut(&account_id) {
                Some(entry) if entry.generation == op_generation => match entry.state {
                    SessionState::Connected {
                        session: ref mut live_session,
                        ..
                    } => {
                        live_session.cookies.extend(outcome.new_cookies);
                        if let Some(sk) = outcome.new_sync_key {
                            live_session.sync_key = sk;
                        }
                        live_session.contacts.extend(outcome.mod_contacts);
                        let _ = save_persisted_session(
                            &state.secrets_dir,
                            &account_id,
                            live_session,
                        );
                        true
                    }
                    _ => false,
                },
                _ => false,
            };
            if !still_connected {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": "WeChat session was disconnected during sync." })),
                )
                    .into_response();
            }
            Json(json!({ "messages": buffered })).into_response()
        }
        Err(SessionOpError::LoggedOut(msg)) => {
            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&account_id)
                && entry.generation == op_generation
                && matches!(entry.state, SessionState::Connected { .. })
            {
                delete_persisted_session(&state.secrets_dir, &account_id);
                entry.cancel_task();
                entry.generation = state.next_generation();
                entry.state = SessionState::Error {
                    message: msg.clone(),
                };
            }
            (StatusCode::UNAUTHORIZED, Json(json!({ "error": msg }))).into_response()
        }
        Err(SessionOpError::Restricted(msg)) => {
            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&account_id)
                && entry.generation == op_generation
                && matches!(entry.state, SessionState::Connected { .. })
            {
                delete_persisted_session(&state.secrets_dir, &account_id);
                entry.cancel_task();
                entry.generation = state.next_generation();
                entry.state = SessionState::Error {
                    message: msg.clone(),
                };
            }
            (StatusCode::FORBIDDEN, Json(json!({ "error": msg }))).into_response()
        }
        Err(SessionOpError::Failed(msg)) => {
            // Re-buffer any previously drained messages so nothing is lost on transient failure.
            if !buffered.is_empty() {
                let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.get_mut(&account_id)
                    && entry.generation == op_generation
                    && let SessionState::Connected {
                        pending_messages, ..
                    } = &mut entry.state
                {
                    let mut restored = buffered;
                    restored.append(pending_messages);
                    *pending_messages = restored;
                }
            }
            (StatusCode::BAD_GATEWAY, Json(json!({ "error": msg }))).into_response()
        }
    }
}

async fn send_session_http(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    AxumPath(account_id): AxumPath<String>,
    Json(body): Json<SendBody>,
) -> Response {
    if !authorize_bearer(&headers, &state.bearer_token) {
        return unauthorized_response();
    }
    if let Err(err) = validate_account_id(&account_id) {
        return bad_request_response(err);
    }
    let chat_id = body.chat_id.trim();
    if chat_id.is_empty() || body.text.trim().is_empty() {
        return bad_request_response("chat_id and text are required.");
    }

    let (op_generation, session) = {
        let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(&account_id) {
            Some(entry) => match &entry.state {
                SessionState::Connected { session, .. } => (entry.generation, session.clone()),
                _ => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": "WeChat session is not connected. Scan the QR code first." })),
                    )
                        .into_response();
                }
            },
            None => match load_persisted_session(&state.secrets_dir, &account_id) {
                Ok(Some(restored)) => {
                    let generation = state.next_generation();
                    guard.insert(
                        account_id.clone(),
                        SessionEntry {
                            generation,
                            state: SessionState::Connected {
                                session: restored.clone(),
                                pending_messages: Vec::new(),
                            },
                            cancel_poller: None,
                        },
                    );
                    (generation, restored)
                }
                _ => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": "WeChat session is not connected. Scan the QR code first." })),
                    )
                        .into_response();
                }
            },
        }
    };

    match send_active_session(&state.http, &session, chat_id, &body.text).await {
        Ok((message_id, new_cookies)) => {
            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&account_id)
                && entry.generation == op_generation
                && let SessionState::Connected {
                    session: ref mut live_session,
                    ..
                } = entry.state
            {
                if !new_cookies.is_empty() {
                    live_session.cookies.extend(new_cookies);
                    let _ = save_persisted_session(&state.secrets_dir, &account_id, live_session);
                }
            }
            Json(json!({ "message_id": message_id })).into_response()
        }
        Err(SessionOpError::LoggedOut(msg)) => {
            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&account_id)
                && entry.generation == op_generation
                && matches!(entry.state, SessionState::Connected { .. })
            {
                delete_persisted_session(&state.secrets_dir, &account_id);
                entry.cancel_task();
                entry.generation = state.next_generation();
                entry.state = SessionState::Error {
                    message: msg.clone(),
                };
            }
            (StatusCode::UNAUTHORIZED, Json(json!({ "error": msg }))).into_response()
        }
        Err(SessionOpError::Restricted(msg)) => {
            let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&account_id)
                && entry.generation == op_generation
                && matches!(entry.state, SessionState::Connected { .. })
            {
                delete_persisted_session(&state.secrets_dir, &account_id);
                entry.cancel_task();
                entry.generation = state.next_generation();
                entry.state = SessionState::Error {
                    message: msg.clone(),
                };
            }
            (StatusCode::FORBIDDEN, Json(json!({ "error": msg }))).into_response()
        }
        Err(SessionOpError::Failed(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
    }
}

async fn logout_session_http(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    AxumPath(account_id): AxumPath<String>,
) -> Response {
    if !authorize_bearer(&headers, &state.bearer_token) {
        return unauthorized_response();
    }
    if let Err(err) = validate_account_id(&account_id) {
        return bad_request_response(err);
    }

    let removed_session = {
        let mut guard = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = if let Some(mut entry) = guard.remove(&account_id) {
            entry.cancel_task();
            match entry.state {
                SessionState::Connected { session, .. } => Some(session),
                _ => None,
            }
        } else {
            load_persisted_session(&state.secrets_dir, &account_id)
                .ok()
                .flatten()
        };
        delete_persisted_session(&state.secrets_dir, &account_id);
        session
    };

    if let Some(session) = removed_session {
        logout_active_session(&state.http, &session).await;
    }

    Json(json!({ "ok": true })).into_response()
}

// ---------------------------------------------------------------------------
// Unit & integration tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::Query as AxumQuery,
        http::{HeaderValue, header as axum_header},
        routing::{get as axum_get, post as axum_post},
    };
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    async fn spawn_mock_wechat(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn parses_jslogin_and_builds_qr_url() {
        let body = r#"window.QRLogin.code = 200; window.QRLogin.uuid = "QdG2-iyGSA==";"#;
        let uuid = parse_jslogin_response(body).unwrap();
        assert_eq!(uuid, "QdG2-iyGSA==");
        assert_eq!(
            qr_payload_for_uuid(DEFAULT_QR_URL_BASE, &uuid),
            "https://login.weixin.qq.com/l/QdG2-iyGSA=="
        );

        let err = parse_jslogin_response("window.QRLogin.code = 400;").unwrap_err();
        assert!(err.contains("400"));
        assert!(parse_jslogin_response("garbage").is_err());
    }

    #[test]
    fn parses_login_poll_states() {
        assert_eq!(
            parse_login_poll_response("window.code=408;"),
            LoginPollResult::Waiting
        );
        assert_eq!(
            parse_login_poll_response("window.code=201;window.userAvatar='data:image/jpeg;base64,xxx';"),
            LoginPollResult::Scanned
        );
        assert_eq!(
            parse_login_poll_response(
                r#"window.code=200;window.redirect_uri="https://wx2.qq.com/cgi-bin/mmwebwx-bin/webwxnewloginpage?ticket=abc";"#
            ),
            LoginPollResult::Confirmed {
                redirect_uri: "https://wx2.qq.com/cgi-bin/mmwebwx-bin/webwxnewloginpage?ticket=abc"
                    .into()
            }
        );
        assert_eq!(
            parse_login_poll_response("window.code=400;"),
            LoginPollResult::Expired
        );
    }

    #[test]
    fn parses_newloginpage_xml_and_handles_tencent_1205_1101_errors() {
        let ok_xml = r#"<error>
            <ret>0</ret>
            <message></message>
            <skey>@crypt_abc</skey>
            <wxsid>sid_123</wxsid>
            <wxuin>987654321</wxuin>
            <pass_ticket>pt_xyz</pass_ticket>
        </error>"#;
        let creds = parse_newloginpage_xml(ok_xml).unwrap();
        assert_eq!(creds.skey, "@crypt_abc");
        assert_eq!(creds.wxsid, "sid_123");
        assert_eq!(creds.wxuin, "987654321");
        assert_eq!(creds.pass_ticket, "pt_xyz");

        let blocked_1205 = r#"<error><ret>1205</ret><message>为了你的帐号安全，此微信号不能登录网页微信。</message></error>"#;
        let err = parse_newloginpage_xml(blocked_1205).unwrap_err();
        assert!(err.contains("1205"));
        assert!(err.contains("WeChat Desktop/Mobile"));

        let blocked_1101 = r#"<error><ret>1101</ret><message>Login session invalid</message></error>"#;
        let err = parse_newloginpage_xml(blocked_1101).unwrap_err();
        assert!(err.contains("1101"));
        assert!(err.contains("Reconnect"));
    }

    #[test]
    fn formats_service_unavailable_for_your_account_errors_pointing_to_wecom() {
        let err_en = format_tencent_error(1203, "Service is unavailable for your account.");
        assert!(err_en.contains("WeCom"), "unexpected error: {err_en}");
        assert!(
            err_en.contains("Service is unavailable for your account"),
            "unexpected error: {err_en}"
        );

        let err_other_code = format_tencent_error(9999, "This feature is unavailable for your account");
        assert!(err_other_code.contains("WeCom"), "unexpected error: {err_other_code}");

        let err_zh = format_tencent_error(1205, "该功能暂不对当前账号开放");
        assert!(err_zh.contains("WeCom"), "unexpected error: {err_zh}");
        assert!(err_zh.contains("暂不对"), "unexpected error: {err_zh}");

        let xml_unavailable =
            r#"<error><ret>1203</ret><message>Service is unavailable for your account</message></error>"#;
        let err_xml = parse_newloginpage_xml(xml_unavailable).unwrap_err();
        assert!(err_xml.contains("WeCom"), "unexpected error: {err_xml}");
        assert!(err_xml.contains("1203"), "unexpected error: {err_xml}");

        let plain_html_unavailable = "<html><body>Service is unavailable for your account</body></html>";
        let err_html = parse_newloginpage_xml(plain_html_unavailable).unwrap_err();
        assert!(err_html.contains("WeCom"), "unexpected error: {err_html}");

        let plain_zh = "网页版微信暂不对该账号开放";
        let err_plain_zh = parse_newloginpage_xml(plain_zh).unwrap_err();
        assert!(err_plain_zh.contains("WeCom"), "unexpected error: {err_plain_zh}");
    }

    #[test]
    fn generic_503_service_unavailable_not_misclassified_as_account_block() {
        let generic_503 = format_tencent_error(503, "503 Service is unavailable");
        assert!(
            !generic_503.contains("unavailable for your account"),
            "generic 503 should not be misclassified as account block: {generic_503}"
        );
        assert!(
            !generic_503.contains("WeCom"),
            "generic 503 should not point to WeCom: {generic_503}"
        );

        let generic_html = "<html><body><h1>503 Service is unavailable</h1></body></html>";
        let html_err = parse_newloginpage_xml(generic_html).unwrap_err();
        assert!(
            !html_err.contains("unavailable for your account"),
            "generic 503 HTML should not be misclassified: {html_err}"
        );

        let account_block = format_tencent_error(1203, "The service is unavailable for your account");
        assert!(
            account_block.contains("unavailable for your account"),
            "account block should be matched: {account_block}"
        );
        assert!(
            account_block.contains("WeCom"),
            "account block should point to WeCom: {account_block}"
        );
    }

    #[test]
    fn derive_api_base_blocks_non_tencent_hosts_in_production_mode() {
        let (base, sync) = derive_api_base_and_sync_host(
            "https://wx2.qq.com/cgi-bin/mmwebwx-bin/webwxnewloginpage?ticket=1",
            false,
        )
        .unwrap();
        assert_eq!(base, "https://wx2.qq.com/cgi-bin/mmwebwx-bin");
        assert_eq!(sync, "https://webpush.wx2.qq.com");

        assert!(
            derive_api_base_and_sync_host("http://169.254.169.254/latest/meta-data", false).is_err()
        );
        assert!(derive_api_base_and_sync_host("https://evil.example/login", false).is_err());
        assert!(derive_api_base_and_sync_host("http://127.0.0.1:8080/login", false).is_err());
        assert!(derive_api_base_and_sync_host("http://127.0.0.1:8080/login", true).is_ok());
    }

    #[test]
    fn parses_add_msg_list_for_dm_and_group_and_skips_status_notify() {
        let mut contacts = HashMap::new();
        contacts.insert(
            "@alice".into(),
            ContactInfo {
                user_name: "@alice".into(),
                nick_name: "Alice".into(),
                remark_name: "Alice W.".into(),
            },
        );
        contacts.insert(
            "@@ops@chatroom".into(),
            ContactInfo {
                user_name: "@@ops@chatroom".into(),
                nick_name: "Ops Team".into(),
                remark_name: "".into(),
            },
        );
        let items = vec![
            json!({
                "MsgId": "m_status",
                "MsgType": 51,
                "FromUserName": "@me",
                "ToUserName": "@alice",
                "Content": "",
                "CreateTime": 1700000000
            }),
            json!({
                "MsgId": "m_dm",
                "MsgType": 1,
                "FromUserName": "@alice",
                "ToUserName": "@me",
                "Content": "Hello &amp; welcome<br/>Line 2",
                "CreateTime": 1700000010
            }),
            json!({
                "MsgId": "m_grp",
                "MsgType": 1,
                "FromUserName": "@@ops@chatroom",
                "ToUserName": "@me",
                "Content": "@alice:<br/>\nDeploy is green",
                "CreateTime": 1700000020
            }),
        ];
        let parsed = parse_add_msg_list(&items, "@me", &contacts);
        assert_eq!(parsed.len(), 2);

        assert_eq!(parsed[0]["id"], "m_dm");
        assert_eq!(parsed[0]["chat_id"], "@alice");
        assert_eq!(parsed[0]["chat_title"], "Alice W.");
        assert_eq!(parsed[0]["is_group"], false);
        assert_eq!(parsed[0]["body"], "Hello & welcome\nLine 2");

        assert_eq!(parsed[1]["id"], "m_grp");
        assert_eq!(parsed[1]["chat_id"], "@@ops@chatroom");
        assert_eq!(parsed[1]["chat_title"], "Ops Team");
        assert_eq!(parsed[1]["is_group"], true);
        assert_eq!(parsed[1]["sender_id"], "@alice");
        assert_eq!(parsed[1]["sender_name"], "Alice W.");
        assert_eq!(parsed[1]["body"], "Deploy is green");
    }

    #[test]
    fn persisted_session_roundtrips_encrypted_with_0600_permissions() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");
        let mut cookies = HashMap::new();
        cookies.insert("wxsid".into(), "secret_sid_value".into());
        let session = ActiveSession {
            base_uri: "https://wx2.qq.com/cgi-bin/mmwebwx-bin".into(),
            sync_host: "https://webpush.wx2.qq.com".into(),
            skey: "@crypt_secret_skey".into(),
            wxsid: "secret_sid_value".into(),
            wxuin: "123456789".into(),
            pass_ticket: "secret_ticket".into(),
            device_id: "e000000000000001".into(),
            cookies,
            sync_key: json!({ "Count": 1, "List": [{ "Key": 1, "Val": 42 }] }),
            user_name: "@me_user".into(),
            nick_name: "Konrad".into(),
            contacts: HashMap::new(),
        };

        save_persisted_session(&secrets_dir, "wc_acct_1", &session).unwrap();
        let enc_path = session_file_path(&secrets_dir, "wc_acct_1").unwrap();
        let raw_disk = fs::read(&enc_path).unwrap();
        let raw_lossy = String::from_utf8_lossy(&raw_disk);
        assert!(!raw_lossy.contains("secret_sid_value"));
        assert!(!raw_lossy.contains("@crypt_secret_skey"));
        let mode = fs::metadata(&enc_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = load_persisted_session(&secrets_dir, "wc_acct_1")
            .unwrap()
            .unwrap();
        assert_eq!(loaded.skey, "@crypt_secret_skey");
        assert_eq!(loaded.nick_name, "Konrad");
        assert_eq!(loaded.cookies.get("wxsid").map(String::as_str), Some("secret_sid_value"));

        delete_persisted_session(&secrets_dir, "wc_acct_1");
        assert!(load_persisted_session(&secrets_dir, "wc_acct_1").unwrap().is_none());
    }

    #[tokio::test]
    async fn builtin_bridge_enforces_bearer_token_and_completes_full_qr_pairing_sync_send_logout() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");

        let poll_hits = Arc::new(AtomicUsize::new(0));
        let sent_payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let logout_hits = Arc::new(AtomicUsize::new(0));

        let mock_base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let mbh = Arc::clone(&mock_base_holder);
        let ph = Arc::clone(&poll_hits);
        let sp = Arc::clone(&sent_payloads);
        let lh = Arc::clone(&logout_hits);

        let app = Router::new()
            .route(
                "/jslogin",
                axum_get(|| async {
                    r#"window.QRLogin.code = 200; window.QRLogin.uuid = "MOCK_UUID_1234";"#
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(move |AxumQuery(_q): AxumQuery<HashMap<String, String>>| {
                    let ph = Arc::clone(&ph);
                    let mbh = Arc::clone(&mbh);
                    async move {
                        let step = ph.fetch_add(1, Ordering::SeqCst);
                        match step {
                            0 => "window.code=408;".to_owned(),
                            1 => "window.code=201;".to_owned(),
                            _ => {
                                let base = mbh.lock().unwrap().clone();
                                format!(
                                    r#"window.code=200;window.redirect_uri="{base}/cgi-bin/mmwebwx-bin/webwxnewloginpage?ticket=t1";"#
                                )
                            }
                        }
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxnewloginpage",
                axum_get(|| async {
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        axum_header::SET_COOKIE,
                        HeaderValue::from_static("wxsid=sid_mock_1; Path=/"),
                    );
                    (
                        headers,
                        r#"<error><ret>0</ret><message></message><skey>@crypt_mock</skey><wxsid>sid_mock_1</wxsid><wxuin>424242</wxuin><pass_ticket>pt_mock</pass_ticket></error>"#,
                    )
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxinit",
                axum_post(|| async {
                    Json(json!({
                        "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                        "User": { "UserName": "@me_mock", "NickName": "Mock User" },
                        "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 100 }] },
                        "ContactList": [
                            { "UserName": "@peer_1", "NickName": "Alice", "RemarkName": "" }
                        ]
                    }))
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxstatusnotify",
                axum_post(|| async { Json(json!({ "BaseResponse": { "Ret": 0 } })) }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxgetcontact",
                axum_get(|| async {
                    Json(json!({
                        "BaseResponse": { "Ret": 0 },
                        "MemberList": [
                            { "UserName": "@peer_1", "NickName": "Alice", "RemarkName": "Alice Dev" }
                        ]
                    }))
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsync",
                axum_post(|| async {
                    Json(json!({
                        "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                        "SyncCheckKey": { "Count": 1, "List": [{ "Key": 1, "Val": 101 }] },
                        "AddMsgList": [
                            {
                                "MsgId": "wx_msg_99",
                                "MsgType": 1,
                                "FromUserName": "@peer_1",
                                "ToUserName": "@me_mock",
                                "Content": "Ping from WeChat",
                                "CreateTime": 1700000100
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsendmsg",
                axum_post(move |Json(val): Json<Value>| {
                    let sp = Arc::clone(&sp);
                    async move {
                        sp.lock().unwrap().push(val);
                        Json(json!({
                            "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                            "MsgID": "wx_sent_777"
                        }))
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxlogout",
                axum_post(move || {
                    let lh = Arc::clone(&lh);
                    async move {
                        lh.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "ok": true }))
                    }
                }),
            );

        let mock_base = spawn_mock_wechat(app).await;
        *mock_base_holder.lock().unwrap() = mock_base.clone();

        let bridge = BuiltInWeChatBridge::start(
            secrets_dir.clone(),
            WeChatUpstreamConfig::for_mock(&mock_base),
        )
        .await
        .unwrap();

        assert!(bridge.base_url().starts_with("http://127.0.0.1:"));
        assert_eq!(bridge.bearer_token().len(), 64);

        let client = reqwest::Client::new();

        // 1. Auth token enforcement: missing or wrong bearer token -> 401
        let unauth = client
            .get(format!("{}/sessions/wc_test/status", bridge.base_url()))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let wrong_auth = client
            .post(format!("{}/sessions/wc_test/start", bridge.base_url()))
            .bearer_auth("wrong-token")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 2. Start session -> immediately returns pairing + live QR URL
        let start_resp = client
            .post(format!("{}/sessions/wc_test/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(r#"{"session_mode":"browser_box"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(start_resp.status(), reqwest::StatusCode::OK);
        let start_val: Value = serde_json::from_str(&start_resp.text().await.unwrap()).unwrap();
        assert_eq!(start_val["status"], "pairing");
        assert_eq!(
            start_val["qr"],
            "https://login.weixin.qq.com/l/MOCK_UUID_1234"
        );
        assert!(start_val["qr_expires_ms"].as_i64().unwrap_or(0) > 0);

        // 3. Background poller advances 408 -> 201 -> 200 -> webwxinit -> connected
        let mut connected_val = Value::Null;
        for _ in 0..40 {
            let st_resp = client
                .get(format!("{}/sessions/wc_test/status", bridge.base_url()))
                .bearer_auth(bridge.bearer_token())
                .send()
                .await
                .unwrap();
            let val: Value = serde_json::from_str(&st_resp.text().await.unwrap()).unwrap();
            if val["status"] == "connected" {
                connected_val = val;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(connected_val["status"], "connected");
        assert_eq!(connected_val["display_name"], "Mock User");
        assert_eq!(connected_val["account_handle"], "@me_mock");

        // Session is persisted encrypted on disk
        assert!(
            load_persisted_session(&secrets_dir, "wc_test")
                .unwrap()
                .is_some()
        );

        // 4. Sync returns parsed WeChat messages with contact display name
        let sync_resp = client
            .post(format!("{}/sessions/wc_test/sync", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(sync_resp.status(), reqwest::StatusCode::OK);
        let sync_val: Value = serde_json::from_str(&sync_resp.text().await.unwrap()).unwrap();
        let msgs = sync_val["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["id"], "wx_msg_99");
        assert_eq!(msgs[0]["chat_title"], "Alice Dev");
        assert_eq!(msgs[0]["body"], "Ping from WeChat");

        // 5. Send message hits webwxsendmsg and returns provider MsgID
        let send_resp = client
            .post(format!("{}/sessions/wc_test/send", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(r#"{"chat_id":"@peer_1","text":"Hello from SwarmHub"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(send_resp.status(), reqwest::StatusCode::OK);
        let send_val: Value = serde_json::from_str(&send_resp.text().await.unwrap()).unwrap();
        assert_eq!(send_val["message_id"], "wx_sent_777");
        {
            let recorded = sent_payloads.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0]["Msg"]["ToUserName"], "@peer_1");
            assert_eq!(recorded[0]["Msg"]["Content"], "Hello from SwarmHub");
        }

        // 6. Logout invokes webwxlogout and deletes encrypted session on disk
        let logout_resp = client
            .post(format!("{}/sessions/wc_test/logout", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(logout_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(logout_hits.load(Ordering::SeqCst), 1);
        assert!(
            load_persisted_session(&secrets_dir, "wc_test")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn builtin_bridge_surfaces_actionable_error_when_tencent_rejects_with_1205() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");
        let mock_base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let mbh = Arc::clone(&mock_base_holder);

        let app = Router::new()
            .route(
                "/jslogin",
                axum_get(|| async {
                    r#"window.QRLogin.code = 200; window.QRLogin.uuid = "UUID_BLOCKED";"#
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(move || {
                    let mbh = Arc::clone(&mbh);
                    async move {
                        let base = mbh.lock().unwrap().clone();
                        format!(
                            r#"window.code=200;window.redirect_uri="{base}/cgi-bin/mmwebwx-bin/webwxnewloginpage?ticket=blocked";"#
                        )
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxnewloginpage",
                axum_get(|| async {
                    r#"<error><ret>1205</ret><message>为了你的帐号安全，此微信号不能登录网页微信。</message></error>"#
                }),
            );

        let mock_base = spawn_mock_wechat(app).await;
        *mock_base_holder.lock().unwrap() = mock_base.clone();

        let bridge = BuiltInWeChatBridge::start(
            secrets_dir,
            WeChatUpstreamConfig::for_mock(&mock_base),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let start_resp = client
            .post(format!("{}/sessions/wc_blk/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(start_resp.status(), reqwest::StatusCode::OK);

        let mut err_val = Value::Null;
        for _ in 0..40 {
            let st_text = client
                .get(format!("{}/sessions/wc_blk/status", bridge.base_url()))
                .bearer_auth(bridge.bearer_token())
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let st: Value = serde_json::from_str(&st_text).unwrap();
            if st["status"] == "error" {
                err_val = st;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(err_val["status"], "error");
        let err_msg = err_val["error"].as_str().unwrap_or("");
        assert!(err_msg.contains("1205"), "unexpected error: {err_msg}");
        assert!(
            err_msg.contains("WeChat Desktop/Mobile"),
            "missing guidance: {err_msg}"
        );
    }

    fn sample_active_session(base_url: &str, sync_val: i64) -> ActiveSession {
        let mut cookies = HashMap::new();
        cookies.insert("wxsid".into(), "sid_orig".into());
        ActiveSession {
            base_uri: format!("{}/cgi-bin/mmwebwx-bin", base_url.trim_end_matches('/')),
            sync_host: base_url.trim_end_matches('/').to_owned(),
            skey: "@crypt_orig".into(),
            wxsid: "sid_orig".into(),
            wxuin: "424242".into(),
            pass_ticket: "pt_orig".into(),
            device_id: "e000000000000001".into(),
            cookies,
            sync_key: json!({ "Count": 1, "List": [{ "Key": 1, "Val": sync_val }] }),
            user_name: "@me_mock".into(),
            nick_name: "Mock User".into(),
            contacts: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn logout_during_sync_does_not_resurrect_session_or_rewrite_disk() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");

        let sync_started = Arc::new(tokio::sync::Notify::new());
        let sync_release = Arc::new(tokio::sync::Notify::new());
        let ss = Arc::clone(&sync_started);
        let sr = Arc::clone(&sync_release);

        let app = Router::new()
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsync",
                axum_post(move || {
                    let ss = Arc::clone(&ss);
                    let sr = Arc::clone(&sr);
                    async move {
                        ss.notify_one();
                        sr.notified().await;
                        Json(json!({
                            "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                            "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 200 }] },
                            "AddMsgList": []
                        }))
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxlogout",
                axum_post(|| async { Json(json!({ "ok": true })) }),
            );

        let mock_base = spawn_mock_wechat(app).await;
        save_persisted_session(&secrets_dir, "wc_sync_lo", &sample_active_session(&mock_base, 100))
            .unwrap();

        let bridge = BuiltInWeChatBridge::start(
            secrets_dir.clone(),
            WeChatUpstreamConfig::for_mock(&mock_base),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let sync_url = format!("{}/sessions/wc_sync_lo/sync", bridge.base_url());
        let token = bridge.bearer_token().to_owned();
        let sync_client = client.clone();
        let sync_handle = tokio::spawn(async move {
            sync_client
                .post(sync_url)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
        });

        sync_started.notified().await;

        let logout_resp = client
            .post(format!("{}/sessions/wc_sync_lo/logout", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(logout_resp.status(), reqwest::StatusCode::OK);
        assert!(
            load_persisted_session(&secrets_dir, "wc_sync_lo")
                .unwrap()
                .is_none()
        );

        sync_release.notify_one();
        let sync_resp = sync_handle.await.unwrap();
        assert_eq!(sync_resp.status(), reqwest::StatusCode::CONFLICT);

        // Neither in-memory state nor disk file was resurrected.
        assert!(
            load_persisted_session(&secrets_dir, "wc_sync_lo")
                .unwrap()
                .is_none()
        );
        let st_text = client
            .get(format!("{}/sessions/wc_sync_lo/status", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let st: Value = serde_json::from_str(&st_text).unwrap();
        assert_eq!(st["status"], "disconnected");
    }

    #[tokio::test]
    async fn logout_during_send_does_not_resurrect_session_or_rewrite_disk() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");

        let send_started = Arc::new(tokio::sync::Notify::new());
        let send_release = Arc::new(tokio::sync::Notify::new());
        let ss = Arc::clone(&send_started);
        let sr = Arc::clone(&send_release);

        let app = Router::new()
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsendmsg",
                axum_post(move || {
                    let ss = Arc::clone(&ss);
                    let sr = Arc::clone(&sr);
                    async move {
                        ss.notify_one();
                        sr.notified().await;
                        let mut headers = HeaderMap::new();
                        headers.insert(
                            axum_header::SET_COOKIE,
                            HeaderValue::from_static("rotated=yes; Path=/"),
                        );
                        (
                            headers,
                            Json(json!({
                                "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                                "MsgID": "wx_sent_1"
                            })),
                        )
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxlogout",
                axum_post(|| async { Json(json!({ "ok": true })) }),
            );

        let mock_base = spawn_mock_wechat(app).await;
        save_persisted_session(&secrets_dir, "wc_send_lo", &sample_active_session(&mock_base, 100))
            .unwrap();

        let bridge = BuiltInWeChatBridge::start(
            secrets_dir.clone(),
            WeChatUpstreamConfig::for_mock(&mock_base),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let send_url = format!("{}/sessions/wc_send_lo/send", bridge.base_url());
        let token = bridge.bearer_token().to_owned();
        let send_client = client.clone();
        let send_handle = tokio::spawn(async move {
            send_client
                .post(send_url)
                .bearer_auth(token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(r#"{"chat_id":"@peer_1","text":"hi"}"#)
                .send()
                .await
                .unwrap()
        });

        send_started.notified().await;

        let logout_resp = client
            .post(format!("{}/sessions/wc_send_lo/logout", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(logout_resp.status(), reqwest::StatusCode::OK);

        send_release.notify_one();
        let send_resp = send_handle.await.unwrap();
        assert_eq!(send_resp.status(), reqwest::StatusCode::OK);

        assert!(
            load_persisted_session(&secrets_dir, "wc_send_lo")
                .unwrap()
                .is_none()
        );
        let st_text = client
            .get(format!("{}/sessions/wc_send_lo/status", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let st: Value = serde_json::from_str(&st_text).unwrap();
        assert_eq!(st["status"], "disconnected");
    }

    #[tokio::test]
    async fn stale_sync_and_send_rejections_do_not_overwrite_new_pairing_session() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");

        let sync_started = Arc::new(tokio::sync::Notify::new());
        let sync_release = Arc::new(tokio::sync::Notify::new());
        let send_started = Arc::new(tokio::sync::Notify::new());
        let send_release = Arc::new(tokio::sync::Notify::new());
        let sy_s = Arc::clone(&sync_started);
        let sy_r = Arc::clone(&sync_release);
        let se_s = Arc::clone(&send_started);
        let se_r = Arc::clone(&send_release);

        let app = Router::new()
            .route(
                "/jslogin",
                axum_get(|| async {
                    r#"window.QRLogin.code = 200; window.QRLogin.uuid = "UUID_NEW_PAIR";"#
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(|| async {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    "window.code=408;"
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsync",
                axum_post(move || {
                    let sy_s = Arc::clone(&sy_s);
                    let sy_r = Arc::clone(&sy_r);
                    async move {
                        sy_s.notify_one();
                        sy_r.notified().await;
                        Json(json!({
                            "BaseResponse": { "Ret": 1101, "ErrMsg": "Session invalid" }
                        }))
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsendmsg",
                axum_post(move || {
                    let se_s = Arc::clone(&se_s);
                    let se_r = Arc::clone(&se_r);
                    async move {
                        se_s.notify_one();
                        se_r.notified().await;
                        Json(json!({
                            "BaseResponse": { "Ret": 1205, "ErrMsg": "Restricted" }
                        }))
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxlogout",
                axum_post(|| async { Json(json!({ "ok": true })) }),
            );

        let mock_base = spawn_mock_wechat(app).await;
        save_persisted_session(&secrets_dir, "wc_stale", &sample_active_session(&mock_base, 100))
            .unwrap();

        let bridge = BuiltInWeChatBridge::start(
            secrets_dir.clone(),
            WeChatUpstreamConfig::for_mock(&mock_base),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let tok1 = bridge.bearer_token().to_owned();
        let tok2 = tok1.clone();
        let c1 = client.clone();
        let c2 = client.clone();
        let sync_url = format!("{}/sessions/wc_stale/sync", bridge.base_url());
        let send_url = format!("{}/sessions/wc_stale/send", bridge.base_url());

        let sync_handle = tokio::spawn(async move {
            c1.post(sync_url).bearer_auth(tok1).send().await.unwrap()
        });
        let send_handle = tokio::spawn(async move {
            c2.post(send_url)
                .bearer_auth(tok2)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(r#"{"chat_id":"@peer_1","text":"hi"}"#)
                .send()
                .await
                .unwrap()
        });

        sync_started.notified().await;
        send_started.notified().await;

        // Logout and immediately start a brand-new Pairing session.
        let lo = client
            .post(format!("{}/sessions/wc_stale/logout", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(lo.status(), reqwest::StatusCode::OK);

        let st_start = client
            .post(format!("{}/sessions/wc_stale/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(st_start.status(), reqwest::StatusCode::OK);
        let start_val: Value = serde_json::from_str(&st_start.text().await.unwrap()).unwrap();
        assert_eq!(start_val["status"], "pairing");
        assert_eq!(
            start_val["qr"],
            "https://login.weixin.qq.com/l/UUID_NEW_PAIR"
        );

        // Release stale sync (1101) and stale send (1205).
        sync_release.notify_one();
        send_release.notify_one();
        assert_eq!(
            sync_handle.await.unwrap().status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_handle.await.unwrap().status(),
            reqwest::StatusCode::FORBIDDEN
        );

        // Live session must STILL be the new Pairing session, never overwritten by Error.
        let status_text = client
            .get(format!("{}/sessions/wc_stale/status", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let status_val: Value = serde_json::from_str(&status_text).unwrap();
        assert_eq!(status_val["status"], "pairing");
        assert_eq!(
            status_val["qr"],
            "https://login.weixin.qq.com/l/UUID_NEW_PAIR"
        );
    }

    #[tokio::test]
    async fn concurrent_send_merges_cookies_without_clobbering_sync_key_or_contacts() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");

        let send_started = Arc::new(tokio::sync::Notify::new());
        let send_release = Arc::new(tokio::sync::Notify::new());
        let ss = Arc::clone(&send_started);
        let sr = Arc::clone(&send_release);

        let seen_sync_keys: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let ssk = Arc::clone(&seen_sync_keys);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&sync_calls);

        let app = Router::new()
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsendmsg",
                axum_post(move || {
                    let ss = Arc::clone(&ss);
                    let sr = Arc::clone(&sr);
                    async move {
                        ss.notify_one();
                        sr.notified().await;
                        let mut headers = HeaderMap::new();
                        headers.insert(
                            axum_header::SET_COOKIE,
                            HeaderValue::from_static("send_cookie=from_send; Path=/"),
                        );
                        (
                            headers,
                            Json(json!({
                                "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                                "MsgID": "wx_concurrent_send"
                            })),
                        )
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsync",
                axum_post(move |Json(body): Json<Value>| {
                    let ssk = Arc::clone(&ssk);
                    let sc = Arc::clone(&sc);
                    async move {
                        ssk.lock().unwrap().push(body["SyncKey"].clone());
                        let call = sc.fetch_add(1, Ordering::SeqCst);
                        let mut headers = HeaderMap::new();
                        if call == 0 {
                            headers.insert(
                                axum_header::SET_COOKIE,
                                HeaderValue::from_static("sync_cookie=from_sync; Path=/"),
                            );
                            (
                                headers,
                                Json(json!({
                                    "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                                    "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 250 }] },
                                    "ModContactList": [
                                        { "UserName": "@bob", "NickName": "Bob", "RemarkName": "Bob Remark" }
                                    ],
                                    "AddMsgList": []
                                })),
                            )
                        } else {
                            (
                                headers,
                                Json(json!({
                                    "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                                    "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 251 }] },
                                    "AddMsgList": []
                                })),
                            )
                        }
                    }
                }),
            );

        let mock_base = spawn_mock_wechat(app).await;
        save_persisted_session(&secrets_dir, "wc_conc", &sample_active_session(&mock_base, 100))
            .unwrap();

        let bridge = BuiltInWeChatBridge::start(
            secrets_dir.clone(),
            WeChatUpstreamConfig::for_mock(&mock_base),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let send_url = format!("{}/sessions/wc_conc/send", bridge.base_url());
        let token = bridge.bearer_token().to_owned();
        let send_client = client.clone();
        let send_handle = tokio::spawn(async move {
            send_client
                .post(send_url)
                .bearer_auth(token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(r#"{"chat_id":"@bob","text":"hello"}"#)
                .send()
                .await
                .unwrap()
        });

        // Wait until send has captured the older SyncKey=100 session and is in-flight.
        send_started.notified().await;

        // Run a concurrent sync to completion (advances SyncKey -> 250, adds @bob contact + sync_cookie).
        let sync1 = client
            .post(format!("{}/sessions/wc_conc/sync", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(sync1.status(), reqwest::StatusCode::OK);

        // Now release send; it must merge send_cookie without clobbering SyncKey=250 or @bob.
        send_release.notify_one();
        let send_resp = send_handle.await.unwrap();
        assert_eq!(send_resp.status(), reqwest::StatusCode::OK);

        // Verify persisted session on disk has advanced SyncKey, @bob contact, AND all cookies.
        let persisted = load_persisted_session(&secrets_dir, "wc_conc")
            .unwrap()
            .unwrap();
        assert_eq!(persisted.sync_key["List"][0]["Val"], 250);
        assert_eq!(
            persisted.contacts.get("@bob").map(ContactInfo::display_name),
            Some("Bob Remark")
        );
        assert_eq!(
            persisted.cookies.get("wxsid").map(String::as_str),
            Some("sid_orig")
        );
        assert_eq!(
            persisted.cookies.get("sync_cookie").map(String::as_str),
            Some("from_sync")
        );
        assert_eq!(
            persisted.cookies.get("send_cookie").map(String::as_str),
            Some("from_send")
        );

        // Also verify the live in-memory session sends SyncKey=250 on the next sync.
        let sync2 = client
            .post(format!("{}/sessions/wc_conc/sync", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(sync2.status(), reqwest::StatusCode::OK);
        let keys = seen_sync_keys.lock().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0]["List"][0]["Val"], 100);
        assert_eq!(keys[1]["List"][0]["Val"], 250);
    }

    #[tokio::test]
    async fn cancelled_pairing_task_does_not_persist_credentials_or_clobber_refreshed_pairing() {
        // Part A: Cancelled during Confirmed (complete_web_login) by a Refresh QR (/start).
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");

        let mock_base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let mbh = Arc::clone(&mock_base_holder);
        let jslogin_hits = Arc::new(AtomicUsize::new(0));
        let jh = Arc::clone(&jslogin_hits);
        let confirm_started = Arc::new(tokio::sync::Notify::new());
        let confirm_release = Arc::new(tokio::sync::Notify::new());
        let cs = Arc::clone(&confirm_started);
        let cr = Arc::clone(&confirm_release);

        let app_a = Router::new()
            .route(
                "/jslogin",
                axum_get(move || {
                    let jh = Arc::clone(&jh);
                    async move {
                        let n = jh.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            r#"window.QRLogin.code = 200; window.QRLogin.uuid = "UUID_OLD";"#
                        } else {
                            r#"window.QRLogin.code = 200; window.QRLogin.uuid = "UUID_REFRESHED";"#
                        }
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(move |AxumQuery(q): AxumQuery<HashMap<String, String>>| {
                    let mbh = Arc::clone(&mbh);
                    async move {
                        if q.get("uuid").map(String::as_str) == Some("UUID_OLD") {
                            let base = mbh.lock().unwrap().clone();
                            format!(
                                r#"window.code=200;window.redirect_uri="{base}/cgi-bin/mmwebwx-bin/webwxnewloginpage?ticket=old";"#
                            )
                        } else {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            "window.code=408;".to_owned()
                        }
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxnewloginpage",
                axum_get(move || {
                    let cs = Arc::clone(&cs);
                    let cr = Arc::clone(&cr);
                    async move {
                        cs.notify_one();
                        cr.notified().await;
                        r#"<error><ret>0</ret><message></message><skey>@crypt_old</skey><wxsid>sid_old</wxsid><wxuin>111</wxuin><pass_ticket>pt_old</pass_ticket></error>"#
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxinit",
                axum_post(|| async {
                    Json(json!({
                        "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                        "User": { "UserName": "@old_user", "NickName": "Old User" },
                        "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 1 }] },
                        "ContactList": []
                    }))
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxstatusnotify",
                axum_post(|| async { Json(json!({ "BaseResponse": { "Ret": 0 } })) }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxgetcontact",
                axum_get(|| async { Json(json!({ "BaseResponse": { "Ret": 0 }, "MemberList": [] })) }),
            );

        let mock_base_a = spawn_mock_wechat(app_a).await;
        *mock_base_holder.lock().unwrap() = mock_base_a.clone();
        let bridge_a = BuiltInWeChatBridge::start(
            secrets_dir.clone(),
            WeChatUpstreamConfig::for_mock(&mock_base_a),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let s1 = client
            .post(format!("{}/sessions/wc_pair/start", bridge_a.base_url()))
            .bearer_auth(bridge_a.bearer_token())
            .send()
            .await
            .unwrap();
        let s1_val: Value = serde_json::from_str(&s1.text().await.unwrap()).unwrap();
        assert_eq!(s1_val["qr"], "https://login.weixin.qq.com/l/UUID_OLD");

        // Wait until old pairing task is inside complete_web_login.
        confirm_started.notified().await;

        // User clicks Refresh QR -> spawns new pairing generation & cancels old task.
        let s2 = client
            .post(format!("{}/sessions/wc_pair/start", bridge_a.base_url()))
            .bearer_auth(bridge_a.bearer_token())
            .send()
            .await
            .unwrap();
        let s2_val: Value = serde_json::from_str(&s2.text().await.unwrap()).unwrap();
        assert_eq!(s2_val["status"], "pairing");
        assert_eq!(
            s2_val["qr"],
            "https://login.weixin.qq.com/l/UUID_REFRESHED"
        );

        // Release old task's HTTP response; it must not persist credentials or clobber refreshed pairing.
        confirm_release.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;

        assert!(
            load_persisted_session(&secrets_dir, "wc_pair")
                .unwrap()
                .is_none()
        );
        let st_text = client
            .get(format!("{}/sessions/wc_pair/status", bridge_a.base_url()))
            .bearer_auth(bridge_a.bearer_token())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let st_val: Value = serde_json::from_str(&st_text).unwrap();
        assert_eq!(st_val["status"], "pairing");
        assert_eq!(
            st_val["qr"],
            "https://login.weixin.qq.com/l/UUID_REFRESHED"
        );

        // Part B: Cancelled during Expired's fetch_login_uuid refresh.
        let exp_hits = Arc::new(AtomicUsize::new(0));
        let eh = Arc::clone(&exp_hits);
        let refresh_started = Arc::new(tokio::sync::Notify::new());
        let refresh_release = Arc::new(tokio::sync::Notify::new());
        let rs = Arc::clone(&refresh_started);
        let rr = Arc::clone(&refresh_release);

        let app_b = Router::new()
            .route(
                "/jslogin",
                axum_get(move || {
                    let eh = Arc::clone(&eh);
                    let rs = Arc::clone(&rs);
                    let rr = Arc::clone(&rr);
                    async move {
                        let n = eh.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            r#"window.QRLogin.code = 200; window.QRLogin.uuid = "UUID_EXP_1";"#
                        } else {
                            rs.notify_one();
                            rr.notified().await;
                            r#"window.QRLogin.code = 200; window.QRLogin.uuid = "UUID_STALE_REFRESH";"#
                        }
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(|| async { "window.code=400;" }),
            );

        let mock_base_b = spawn_mock_wechat(app_b).await;
        let bridge_b = BuiltInWeChatBridge::start(
            secrets_dir.clone(),
            WeChatUpstreamConfig::for_mock(&mock_base_b),
        )
        .await
        .unwrap();

        let _ = client
            .post(format!("{}/sessions/wc_exp/start", bridge_b.base_url()))
            .bearer_auth(bridge_b.bearer_token())
            .send()
            .await
            .unwrap();

        // Wait until Expired branch enters fetch_login_uuid.
        refresh_started.notified().await;

        // Logout cancels the pairing task while fetch_login_uuid is in-flight.
        let lo = client
            .post(format!("{}/sessions/wc_exp/logout", bridge_b.base_url()))
            .bearer_auth(bridge_b.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(lo.status(), reqwest::StatusCode::OK);

        refresh_release.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;

        let st_b_text = client
            .get(format!("{}/sessions/wc_exp/status", bridge_b.base_url()))
            .bearer_auth(bridge_b.bearer_token())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let st_b: Value = serde_json::from_str(&st_b_text).unwrap();
        assert_eq!(st_b["status"], "disconnected");
    }

    #[tokio::test]
    async fn transient_start_sync_error_preserves_disk_session_for_subsequent_reconnect() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");

        let sync_attempts = Arc::new(AtomicUsize::new(0));
        let sa = Arc::clone(&sync_attempts);

        let app = Router::new()
            .route(
                "/jslogin",
                axum_get(|| async {
                    r#"window.QRLogin.code = 200; window.QRLogin.uuid = "UUID_SHOULD_ONLY_ON_REJECT";"#
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(|| async {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    "window.code=408;"
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxsync",
                axum_post(move || {
                    let sa = Arc::clone(&sa);
                    async move {
                        let attempt = sa.fetch_add(1, Ordering::SeqCst);
                        match attempt {
                            // 1st attempt: transient HTTP 502 -> must preserve disk session!
                            0 => (
                                StatusCode::BAD_GATEWAY,
                                Json(json!({ "error": "upstream gateway blip" })),
                            )
                                .into_response(),
                            // 2nd attempt: transient error cleared -> reconnect succeeds!
                            1 => Json(json!({
                                "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                                "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 102 }] },
                                "AddMsgList": []
                            }))
                            .into_response(),
                            // 3rd attempt (different account): definitive LoggedOut 1101 -> deletes disk session & starts QR pairing.
                            _ => Json(json!({
                                "BaseResponse": { "Ret": 1101, "ErrMsg": "Logged out" }
                            }))
                            .into_response(),
                        }
                    }
                }),
            );

        let mock_base = spawn_mock_wechat(app).await;
        save_persisted_session(&secrets_dir, "wc_retry", &sample_active_session(&mock_base, 100))
            .unwrap();
        save_persisted_session(&secrets_dir, "wc_rejected", &sample_active_session(&mock_base, 100))
            .unwrap();

        let bridge = BuiltInWeChatBridge::start(
            secrets_dir.clone(),
            WeChatUpstreamConfig::for_mock(&mock_base),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();

        // 1. First start hits transient HTTP 502 -> returns error, disk session MUST remain intact.
        let r1 = client
            .post(format!("{}/sessions/wc_retry/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), reqwest::StatusCode::OK);
        let v1: Value = serde_json::from_str(&r1.text().await.unwrap()).unwrap();
        assert_eq!(v1["status"], "error");
        assert!(
            load_persisted_session(&secrets_dir, "wc_retry")
                .unwrap()
                .is_some(),
            "transient network/HTTP failure must NOT delete persisted session"
        );

        // 2. Second start once transient error clears -> reconnects directly from preserved disk session!
        let r2 = client
            .post(format!("{}/sessions/wc_retry/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        let v2: Value = serde_json::from_str(&r2.text().await.unwrap()).unwrap();
        assert_eq!(v2["status"], "connected");

        // 3. Definitive LoggedOut (1101) rejection DOES delete disk session and falls through to QR pairing.
        let r3 = client
            .post(format!("{}/sessions/wc_rejected/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        let v3: Value = serde_json::from_str(&r3.text().await.unwrap()).unwrap();
        assert_eq!(v3["status"], "pairing");
        assert!(
            load_persisted_session(&secrets_dir, "wc_rejected")
                .unwrap()
                .is_none(),
            "definitive LoggedOut rejection should clear persisted session"
        );
    }

    #[tokio::test]
    async fn fallback_login_host_is_used_for_subsequent_login_polling() {
        let tmp = TempDir::new().unwrap();
        let secrets_dir = tmp.path().join("wechat-secrets");

        let primary_poll_hits = Arc::new(AtomicUsize::new(0));
        let pph = Arc::clone(&primary_poll_hits);
        let primary_app = Router::new()
            .route(
                "/jslogin",
                axum_get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "primary down") }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(move || {
                    let pph = Arc::clone(&pph);
                    async move {
                        pph.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::INTERNAL_SERVER_ERROR, "wrong host")
                    }
                }),
            );
        let primary_base = spawn_mock_wechat(primary_app).await;

        let fallback_poll_hits = Arc::new(AtomicUsize::new(0));
        let fph = Arc::clone(&fallback_poll_hits);
        let fallback_base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let fbh = Arc::clone(&fallback_base_holder);

        let fallback_app = Router::new()
            .route(
                "/jslogin",
                axum_get(|| async {
                    r#"window.QRLogin.code = 200; window.QRLogin.uuid = "UUID_FROM_FALLBACK";"#
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/login",
                axum_get(move |AxumQuery(q): AxumQuery<HashMap<String, String>>| {
                    let fph = Arc::clone(&fph);
                    let fbh = Arc::clone(&fbh);
                    async move {
                        fph.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(q.get("uuid").map(String::as_str), Some("UUID_FROM_FALLBACK"));
                        let base = fbh.lock().unwrap().clone();
                        format!(
                            r#"window.code=200;window.redirect_uri="{base}/cgi-bin/mmwebwx-bin/webwxnewloginpage?ticket=fb";"#
                        )
                    }
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxnewloginpage",
                axum_get(|| async {
                    r#"<error><ret>0</ret><message></message><skey>@crypt_fb</skey><wxsid>sid_fb</wxsid><wxuin>777</wxuin><pass_ticket>pt_fb</pass_ticket></error>"#
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxinit",
                axum_post(|| async {
                    Json(json!({
                        "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                        "User": { "UserName": "@fb_user", "NickName": "Fallback User" },
                        "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 1 }] },
                        "ContactList": []
                    }))
                }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxstatusnotify",
                axum_post(|| async { Json(json!({ "BaseResponse": { "Ret": 0 } })) }),
            )
            .route(
                "/cgi-bin/mmwebwx-bin/webwxgetcontact",
                axum_get(|| async { Json(json!({ "BaseResponse": { "Ret": 0 }, "MemberList": [] })) }),
            );
        let fallback_base = spawn_mock_wechat(fallback_app).await;
        *fallback_base_holder.lock().unwrap() = fallback_base.clone();

        let mut upstream = WeChatUpstreamConfig::for_mock(&primary_base);
        upstream.fallback_login_base = Some(fallback_base.clone());

        let bridge = BuiltInWeChatBridge::start(secrets_dir, upstream)
            .await
            .unwrap();

        let client = reqwest::Client::new();
        let start = client
            .post(format!("{}/sessions/wc_fb/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        let start_val: Value = serde_json::from_str(&start.text().await.unwrap()).unwrap();
        assert_eq!(
            start_val["qr"],
            "https://login.weixin.qq.com/l/UUID_FROM_FALLBACK"
        );

        let mut connected = false;
        for _ in 0..40 {
            let st_text = client
                .get(format!("{}/sessions/wc_fb/status", bridge.base_url()))
                .bearer_auth(bridge.bearer_token())
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let st: Value = serde_json::from_str(&st_text).unwrap();
            if st["status"] == "connected" {
                assert_eq!(st["display_name"], "Fallback User");
                connected = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(connected, "expected fallback login host polling to connect");
        assert_eq!(primary_poll_hits.load(Ordering::SeqCst), 0);
        assert!(fallback_poll_hits.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn sync_prefers_sync_key_over_sync_check_key_and_falls_back_when_empty() {
        let step = Arc::new(AtomicUsize::new(0));
        let st = Arc::clone(&step);

        let app = Router::new().route(
            "/cgi-bin/mmwebwx-bin/webwxsync",
            axum_post(move || {
                let st = Arc::clone(&st);
                async move {
                    match st.fetch_add(1, Ordering::SeqCst) {
                        // Both present: must prefer SyncKey (200) over SyncCheckKey (199).
                        0 => Json(json!({
                            "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                            "SyncKey": { "Count": 1, "List": [{ "Key": 1, "Val": 200 }] },
                            "SyncCheckKey": { "Count": 1, "List": [{ "Key": 1, "Val": 199 }] },
                            "AddMsgList": []
                        })),
                        // SyncKey empty: must fall back to SyncCheckKey (205).
                        1 => Json(json!({
                            "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                            "SyncKey": { "Count": 0, "List": [] },
                            "SyncCheckKey": { "Count": 1, "List": [{ "Key": 1, "Val": 205 }] },
                            "AddMsgList": []
                        })),
                        // SyncKey missing: must fall back to SyncCheckKey (210).
                        _ => Json(json!({
                            "BaseResponse": { "Ret": 0, "ErrMsg": "" },
                            "SyncCheckKey": { "Count": 1, "List": [{ "Key": 1, "Val": 210 }] },
                            "AddMsgList": []
                        })),
                    }
                }
            }),
        );

        let mock_base = spawn_mock_wechat(app).await;
        let http = reqwest::Client::new();
        let mut session = sample_active_session(&mock_base, 100);

        let out1 = sync_active_session(&http, &mut session).await.ok().unwrap();
        assert_eq!(session.sync_key["List"][0]["Val"], 200);
        assert_eq!(out1.new_sync_key.unwrap()["List"][0]["Val"], 200);

        let out2 = sync_active_session(&http, &mut session).await.ok().unwrap();
        assert_eq!(session.sync_key["List"][0]["Val"], 205);
        assert_eq!(out2.new_sync_key.unwrap()["List"][0]["Val"], 205);

        let out3 = sync_active_session(&http, &mut session).await.ok().unwrap();
        assert_eq!(session.sync_key["List"][0]["Val"], 210);
        assert_eq!(out3.new_sync_key.unwrap()["List"][0]["Val"], 210);
    }
}
