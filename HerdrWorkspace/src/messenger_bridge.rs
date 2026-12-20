//! Built-in zero-config Personal Facebook Messenger Browser Box CDP bridge managed by `HerdrWorkspace`.
//!
//! Binds strictly to `127.0.0.1:0` (ephemeral loopback port) with an ephemeral per-process
//! 256-bit bearer token verified in constant time on every request. Implements the exact
//! 5-endpoint HTTP/JSON `browser_bridge` contract expected by `MessengerManager`:
//! - `POST /sessions/{id}/start`
//! - `GET  /sessions/{id}/status`
//! - `POST /sessions/{id}/sync`
//! - `POST /sessions/{id}/send`
//! - `POST /sessions/{id}/logout`
//!
//! Connects to the configured Browser Box holder's Chrome DevTools Protocol (or a direct CDP
//! WebSocket URL if supplied) to manage a `https://www.facebook.com/messages/` tab:
//! - Detects `needs_login`, `needs_pin` (Messenger E2EE Secure Storage PIN), and `connected`
//!   states cleanly so the user can authenticate once via Browser Box "Take Control" without
//!   storing plaintext Facebook passwords.
//! - Syncs thread list & visible messages via resilient ARIA/role DOM selectors (never fragile
//!   obfuscated CSS class names) with serialized, gentle pacing.
//! - Sends messages into a target thread using CDP `Input.insertText` + Enter/Send submission,
//!   returning clear structured errors when logged out, PIN-locked, or thread not found.

use crate::{
    browser_box::{self, keys::CdpStream},
    history::now,
    messenger_runtime::{constant_time_eq, load_or_create_local_key, random_hex_id},
};
use axum::{
    Json, Router,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ring::{
    aead::{Aad, NONCE_LEN, Nonce},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;

const BRIDGE_SESSIONS_DIR: &str = "bridge-sessions";
pub(crate) const MESSENGER_HOME_URL: &str = "https://www.facebook.com/messages/";
const CDP_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_SETTLE_DELAY: Duration = Duration::from_millis(350);
#[cfg(not(test))]
const NAV_POLL_INTERVAL: Duration = Duration::from_millis(250);
#[cfg(test)]
const NAV_POLL_INTERVAL: Duration = Duration::from_millis(30);
const NAV_POLL_ATTEMPTS: usize = 8;
const COMPOSER_FOCUS_ATTEMPTS: usize = 3;
const MAX_SYNC_CHATS: usize = 30;
const MAX_SYNC_MESSAGES: usize = 50;

// ---------------------------------------------------------------------------
// Resilient ARIA / role-based DOM scripts for facebook.com/messages
// ---------------------------------------------------------------------------

/// Detects authentication / E2EE PIN / connected state on `facebook.com/messages`.
/// Uses semantic ARIA roles, URL paths, and form controls — never obfuscated CSS classes.
const PROBE_STATE_JS: &str = r#"(function() {
  const url = String(window.location.href || '');
  const lowerUrl = url.toLowerCase();
  const bodyText = String((document.body && document.body.innerText) || '').slice(0, 6000);
  const lowerBody = bodyText.toLowerCase();

  // 1. Login / checkpoint detection
  const hasLoginInput = !!(
    document.querySelector('input[name="email"], input[name="pass"], input[type="email"], form[action*="login"]')
  );
  if (
    lowerUrl.includes('/login') ||
    lowerUrl.includes('/checkpoint') ||
    lowerUrl.includes('/two_step_verification') ||
    hasLoginInput
  ) {
    return {
      state: 'needs_login',
      url,
      display_name: null,
      account_handle: null,
      message: 'Sign in to Facebook in Browser Box (Take Control) to connect Messenger.'
    };
  }

  // 2. E2EE Secure Storage PIN detection
  const pinInputs = document.querySelectorAll(
    'input[aria-label*="PIN" i], input[placeholder*="PIN" i], input[autocomplete="one-time-code"], input[inputmode="numeric"][maxlength="1"], [role="dialog"] input[type="password"]'
  );
  const dialogText = Array.from(document.querySelectorAll('[role="dialog"]'))
    .map(el => String(el.innerText || ''))
    .join('\n')
    .toLowerCase();
  const hasPinPrompt =
    pinInputs.length > 0 ||
    dialogText.includes('enter your pin') ||
    dialogText.includes('restore chat history') ||
    dialogText.includes('secure storage') ||
    dialogText.includes('6-digit pin') ||
    lowerBody.includes('enter your pin to restore');

  if (hasPinPrompt) {
    return {
      state: 'needs_pin',
      url,
      display_name: null,
      account_handle: null,
      message: 'Enter your Facebook Messenger Secure Storage PIN in Browser Box (Take Control) to unlock end-to-end encrypted chats.'
    };
  }

  // 3. Connected Messenger workspace detection
  const hasThreadLinks = !!document.querySelector('a[href*="/messages/t/"], a[href*="/messages/e2ee/t/"]');
  const hasComposer = !!document.querySelector('[role="main"] [role="textbox"][contenteditable="true"], [role="textbox"][aria-label*="Message" i]');
  const hasNavGrid = !!document.querySelector('[role="navigation"] [role="grid"], [role="navigation"] [role="list"], [aria-label*="Chats" i]');

  if (lowerUrl.includes('/messages') && (hasThreadLinks || hasComposer || hasNavGrid)) {
    let displayName = null;
    const profileEl = document.querySelector(
      '[aria-label="Your profile"] img[alt], [aria-label*="Account" i] img[alt], a[aria-label*="Profile" i]'
    );
    if (profileEl) {
      const candidate = (profileEl.getAttribute('alt') || profileEl.textContent || '').trim();
      if (candidate && candidate.length <= 80 && !candidate.toLowerCase().includes('profile')) {
        displayName = candidate;
      }
    }
    return {
      state: 'connected',
      url,
      display_name: displayName,
      account_handle: null,
      message: 'Connected to Facebook Messenger.'
    };
  }

  return {
    state: 'needs_login',
    url,
    display_name: null,
    account_handle: null,
    message: 'Open Facebook Messenger in Browser Box (Take Control) and sign in to finish connecting.'
  };
})()"#;

/// Extracts visible thread list and active thread messages using resilient ARIA/role selectors.
const SYNC_MESSAGES_JS: &str = r#"(function() {
  const MAX_CHATS = 30;
  const MAX_MESSAGES = 50;
  const url = String(window.location.href || '');
  const nowMs = Date.now();

  function extractThreadId(href) {
    if (!href) return null;
    const m = String(href).match(/\/messages\/(?:e2ee\/)?t\/([^/?#]+)/i);
    return m ? decodeURIComponent(m[1]) : null;
  }

  function cleanText(raw) {
    return String(raw || '').replace(/\s+/g, ' ').trim();
  }

  const chats = [];
  const seenChats = new Set();
  const threadLinks = document.querySelectorAll('a[href*="/messages/t/"], a[href*="/messages/e2ee/t/"]');
  for (const link of threadLinks) {
    if (chats.length >= MAX_CHATS) break;
    const href = link.getAttribute('href') || '';
    const chatId = extractThreadId(href);
    if (!chatId || seenChats.has(chatId)) continue;
    seenChats.add(chatId);

    const row = link.closest('[role="row"], [role="listitem"]') || link;
    const rawLines = String(row.innerText || '')
      .split('\n')
      .map(s => s.trim())
      .filter(Boolean);
    const title = cleanText(
      link.getAttribute('aria-label') ||
      (rawLines.length > 0 ? rawLines[0] : '') ||
      chatId
    );
    const preview = rawLines.length > 1 ? cleanText(rawLines[1]) : '';
    const ariaCombined = (
      String(link.getAttribute('aria-label') || '') + ' ' +
      String(row.getAttribute('aria-label') || '')
    ).toLowerCase();
    const isUnread =
      ariaCombined.includes('unread') ||
      !!row.querySelector('[aria-label*="unread" i], [data-unread="true"]');
    const isGroup =
      ariaCombined.includes('group') ||
      title.includes(', ') ||
      row.querySelectorAll('img[alt]').length > 1;

    chats.push({
      chat_id: chatId,
      title: title || chatId,
      is_group: Boolean(isGroup),
      unread_count: isUnread ? 1 : 0,
      preview,
      e2ee: href.includes('/e2ee/'),
      timestamp_ms: nowMs
    });
  }

  // Extract visible messages from the currently open thread ([role="main"]).
  const messages = [];
  const activeChatId = extractThreadId(url) || (chats.length > 0 ? chats[0].chat_id : null);
  const mainEl = document.querySelector('[role="main"]');
  if (mainEl && activeChatId) {
    const activeChat = chats.find(c => c.chat_id === activeChatId);
    let activeTitle = activeChat ? activeChat.title : activeChatId;
    const heading = mainEl.querySelector('h1, h2, [role="heading"]');
    if (heading && cleanText(heading.innerText)) {
      activeTitle = cleanText(heading.innerText);
    }
    const isGroup = activeChat ? activeChat.is_group : false;

    const msgRows = mainEl.querySelectorAll('[role="row"], [data-testid="message-container"], [role="listitem"]');
    const recentRows = Array.from(msgRows).slice(-MAX_MESSAGES);
    for (let idx = 0; idx < recentRows.length; idx++) {
      const row = recentRows[idx];
      const textEls = row.querySelectorAll('[dir="auto"]');
      const bodyParts = [];
      for (const el of textEls) {
        if (el.closest('button, [role="button"], [role="tooltip"]')) continue;
        const txt = cleanText(el.innerText);
        if (txt) bodyParts.push(txt);
      }
      const body = cleanText(bodyParts.join('\n'));
      if (!body) continue;

      const rowAria = String(row.getAttribute('aria-label') || '').toLowerCase();
      const hasYouLabel =
        rowAria.includes('you sent') ||
        !!row.querySelector('[aria-label*="You sent" i], [data-from-me="true"]');
      const fromMe = Boolean(hasYouLabel);

      let senderName = fromMe ? 'You' : activeTitle;
      const senderHeading = row.querySelector('h4, h5, [role="heading"], img[alt]');
      if (!fromMe && senderHeading) {
        const candidate = cleanText(senderHeading.getAttribute('alt') || senderHeading.innerText);
        if (candidate && candidate.length <= 80) {
          senderName = candidate;
        }
      }

      const domId =
        row.getAttribute('data-id') ||
        row.getAttribute('data-message-id') ||
        row.getAttribute('id') ||
        '';

      messages.push({
        id: domId,
        chat_id: activeChatId,
        chat_title: activeTitle,
        chat_type: isGroup ? 'group' : 'user',
        is_group: isGroup,
        sender_id: fromMe ? 'me' : activeChatId,
        sender_name: senderName,
        from_me: fromMe,
        body,
        timestamp_ms: nowMs - (recentRows.length - 1 - idx) * 1000
      });
    }
  }

  return {
    url,
    chats,
    messages
  };
})()"#;

// ---------------------------------------------------------------------------
// Thread ID & URL helpers
// ---------------------------------------------------------------------------

pub(crate) fn normalize_thread_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Messenger chat_id cannot be empty.".to_owned());
    }
    let clean = if let Some(idx) = trimmed.find("/messages/e2ee/t/") {
        trimmed[idx + "/messages/e2ee/t/".len()..]
            .split(['?', '#', '/'])
            .next()
            .unwrap_or("")
            .trim()
    } else if let Some(idx) = trimmed.find("/messages/t/") {
        trimmed[idx + "/messages/t/".len()..]
            .split(['?', '#', '/'])
            .next()
            .unwrap_or("")
            .trim()
    } else {
        trimmed
    };
    if clean.is_empty()
        || clean.len() > 128
        || clean == "."
        || clean == ".."
        || clean.contains("..")
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(
            "Messenger chat_id must be a valid thread ID (alphanumeric, `_`, `-`, or `.`)."
                .to_owned(),
        );
    }
    Ok(clean.to_owned())
}

/// Verifies that a Messenger page URL actually points to `chat_id` under either
/// `/messages/t/{chat_id}` or `/messages/e2ee/t/{chat_id}` (rejecting query-param
/// decoys, wrong threads, non-Facebook hosts, or extra path suffixes).
pub(crate) fn thread_url_matches_chat_id(url: &str, chat_id: &str) -> bool {
    let wanted = chat_id.trim();
    if wanted.is_empty() {
        return false;
    }
    let trimmed = url.trim();
    let path = if let Ok(parsed) = reqwest::Url::parse(trimmed) {
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let host_lower = host.to_ascii_lowercase();
        let is_fb_host = host_lower == "facebook.com"
            || host_lower.ends_with(".facebook.com")
            || host_lower == "messenger.com"
            || host_lower.ends_with(".messenger.com");
        if !is_fb_host {
            return false;
        }
        parsed.path().to_owned()
    } else if trimmed.starts_with('/') {
        trimmed.split(['?', '#']).next().unwrap_or("").to_owned()
    } else {
        return false;
    };

    let path_lower = path.to_ascii_lowercase();
    let prefix_len = if path_lower.starts_with("/messages/e2ee/t/") {
        "/messages/e2ee/t/".len()
    } else if path_lower.starts_with("/messages/t/") {
        "/messages/t/".len()
    } else {
        return false;
    };
    let rest = path[prefix_len..].trim_end_matches('/');
    if rest.is_empty() || rest.contains('/') {
        return false;
    }
    rest == wanted
}

pub(crate) fn deterministic_message_id(
    chat_id: &str,
    sender_name: &str,
    from_me: bool,
    body: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"swarmhub-messenger-msg-v1\0");
    hasher.update(chat_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(sender_name.trim().to_ascii_lowercase().as_bytes());
    hasher.update(if from_me { b"\x01" } else { b"\x00" });
    hasher.update(body.trim().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(28);
    hex.push_str("fbm_");
    for b in &digest[..12] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

// ---------------------------------------------------------------------------
// CDP RPC client over `browser_box::keys::CdpStream`
// ---------------------------------------------------------------------------

pub(crate) type CustomCdpConnector = Arc<
    dyn Fn(
            Option<String>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<CdpStream, String>> + Send>,
        > + Send
        + Sync,
>;

#[derive(Clone)]
pub(crate) struct MessengerBridgeConfig {
    pub data_dir: PathBuf,
    pub default_cdp_url: Option<String>,
    pub custom_connector: Option<CustomCdpConnector>,
}

impl MessengerBridgeConfig {
    pub(crate) fn production(data_dir: PathBuf) -> Self {
        let default_cdp_url = std::env::var("SWARMHUB_MESSENGER_CDP_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty());
        Self {
            data_dir,
            default_cdp_url,
            custom_connector: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_cdp_url(data_dir: PathBuf, cdp_url: impl Into<String>) -> Self {
        Self {
            data_dir,
            default_cdp_url: Some(cdp_url.into().trim_end_matches('/').to_owned()),
            custom_connector: None,
        }
    }
}

struct CdpRpcClient {
    stream: CdpStream,
    next_id: u64,
}

impl CdpRpcClient {
    async fn connect(
        config: &MessengerBridgeConfig,
        cdp_url_override: Option<&str>,
        browser_bot_id: Option<&str>,
    ) -> Result<Self, String> {
        let stream = if let Some(ref custom) = config.custom_connector {
            custom(browser_bot_id.map(str::to_owned)).await?
        } else if let Some(url) = cdp_url_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(config.default_cdp_url.as_deref())
        {
            browser_box::keys::connect_via_websocket(url).await?
        } else if let Some(bot_id) = browser_bot_id.map(str::trim).filter(|s| !s.is_empty()) {
            browser_box::connect_cdp_for_bot(&config.data_dir, bot_id).await?
        } else {
            return Err(
                "No Browser Box holder bot or CDP URL configured. Assign a Browser Box holder in Settings (or pass browser_bot_id) first."
                    .to_owned(),
            );
        };
        Ok(Self { stream, next_id: 1 })
    }

    async fn call(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let mut req = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            req["sessionId"] = Value::String(sid.to_owned());
        }
        self.stream
            .tx
            .send(req)
            .map_err(|_| "CDP connection closed before sending command.".to_owned())?;

        let deadline = tokio::time::Instant::now() + CDP_CALL_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!("CDP command `{method}` timed out."));
            }
            let msg = tokio::time::timeout(remaining, self.stream.rx.recv())
                .await
                .map_err(|_| format!("CDP command `{method}` timed out."))?
                .ok_or_else(|| "CDP connection closed while waiting for response.".to_owned())?;
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                let detail = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown CDP error");
                return Err(format!("CDP `{method}` error: {detail}"));
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn ensure_messenger_tab(&mut self, preferred_target_id: Option<&str>) -> Result<(String, String), String> {
        let targets_res = self.call(None, "Target.getTargets", json!({})).await?;
        let infos = targets_res
            .get("targetInfos")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let existing = preferred_target_id
            .and_then(|wanted| {
                infos.iter().find(|t| {
                    t["type"].as_str() == Some("page") && t["targetId"].as_str() == Some(wanted)
                })
            })
            .or_else(|| {
                infos.iter().find(|t| {
                    t["type"].as_str() == Some("page")
                        && t["url"]
                            .as_str()
                            .is_some_and(|u| {
                                u.contains("facebook.com/messages")
                                    || u.contains("messenger.com")
                            })
                })
            });

        let target_id = if let Some(found) = existing {
            found["targetId"]
                .as_str()
                .ok_or_else(|| "CDP target missing targetId.".to_owned())?
                .to_owned()
        } else {
            let created = self
                .call(
                    None,
                    "Target.createTarget",
                    json!({ "url": MESSENGER_HOME_URL }),
                )
                .await?;
            created["targetId"]
                .as_str()
                .ok_or_else(|| "CDP Target.createTarget missing targetId.".to_owned())?
                .to_owned()
        };

        let attached = self
            .call(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await?;
        let session_id = attached["sessionId"]
            .as_str()
            .ok_or_else(|| "CDP Target.attachToTarget missing sessionId.".to_owned())?
            .to_owned();
        Ok((target_id, session_id))
    }

    async fn eval_value(&mut self, session_id: &str, expression: &str) -> Result<Value, String> {
        let res = self
            .call(
                Some(session_id),
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc["exception"]["description"]
                .as_str()
                .or_else(|| exc["text"].as_str())
                .unwrap_or("JavaScript evaluation exception");
            return Err(format!("Messenger page evaluation error: {desc}"));
        }
        Ok(res["result"]["value"].clone())
    }
}

// ---------------------------------------------------------------------------
// Session persistence (AES-256-GCM, non-credential metadata only)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedSessionMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browser_bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cdp_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_handle: Option<String>,
    #[serde(default)]
    last_state: String,
    #[serde(default)]
    updated_ms: i64,
}

fn validate_session_id(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 80
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("Invalid Messenger session ID.".to_owned());
    }
    Ok(trimmed)
}

fn session_file_path(secrets_dir: &Path, account_id: &str) -> Result<PathBuf, String> {
    let id = validate_session_id(account_id)?;
    Ok(secrets_dir.join(BRIDGE_SESSIONS_DIR).join(format!("{id}.enc")))
}

fn ensure_bridge_sessions_dir(secrets_dir: &Path) -> Result<PathBuf, String> {
    let dir = secrets_dir.join(BRIDGE_SESSIONS_DIR);
    if !dir.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|_| "Could not create Messenger bridge sessions directory.".to_owned())?;
    }
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    Ok(dir)
}

fn save_persisted_session(
    secrets_dir: &Path,
    account_id: &str,
    meta: &PersistedSessionMeta,
) -> Result<(), String> {
    let dir = ensure_bridge_sessions_dir(secrets_dir)?;
    let key = load_or_create_local_key(secrets_dir)?;
    let path = session_file_path(secrets_dir, account_id)?;
    let serialized = serde_json::to_vec(meta)
        .map_err(|_| "Could not serialize Messenger bridge session metadata.".to_owned())?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| "Could not generate Messenger session nonce.".to_owned())?;
    let mut buffer = serialized;
    let aad_str = format!("messenger-bridge-session:{account_id}");
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad_str.as_bytes()),
        &mut buffer,
    )
    .map_err(|_| "Could not encrypt Messenger bridge session metadata.".to_owned())?;
    let mut out = Vec::with_capacity(NONCE_LEN + buffer.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&buffer);

    let tmp = dir.join(format!("{account_id}.{}.tmp", random_hex_id()));
    {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| "Could not create Messenger session temp file.".to_owned())?;
        file.write_all(&out)
            .map_err(|_| "Could not write Messenger session temp file.".to_owned())?;
        let _ = file.sync_all();
    }
    fs::rename(&tmp, &path).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "Could not persist Messenger session metadata.".to_owned()
    })?;
    Ok(())
}

fn load_persisted_session(secrets_dir: &Path, account_id: &str) -> Option<PersistedSessionMeta> {
    let path = session_file_path(secrets_dir, account_id).ok()?;
    let bytes = fs::read(&path).ok()?;
    if bytes.len() <= NONCE_LEN {
        return None;
    }
    let key = load_or_create_local_key(secrets_dir).ok()?;
    let nonce = Nonce::try_assume_unique_for_key(&bytes[..NONCE_LEN]).ok()?;
    let mut ciphertext = bytes[NONCE_LEN..].to_vec();
    let aad_str = format!("messenger-bridge-session:{account_id}");
    let plaintext = key
        .open_in_place(nonce, Aad::from(aad_str.as_bytes()), &mut ciphertext)
        .ok()?;
    serde_json::from_slice(plaintext).ok()
}

pub(crate) fn delete_persisted_session(secrets_dir: &Path, account_id: &str) {
    if let Ok(path) = session_file_path(secrets_dir, account_id) {
        let _ = fs::remove_file(path);
    }
}

// ---------------------------------------------------------------------------
// Built-in Loopback HTTP Bridge (`127.0.0.1:0` + 256-bit ephemeral token)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SessionRecord {
    generation: u64,
    browser_bot_id: Option<String>,
    cdp_url: Option<String>,
    target_id: Option<String>,
    status: String,
    display_name: Option<String>,
    account_handle: Option<String>,
    message: Option<String>,
    last_error: Option<String>,
}

struct BridgeState {
    bearer_token: String,
    secrets_dir: PathBuf,
    config: MessengerBridgeConfig,
    sessions: Mutex<HashMap<String, SessionRecord>>,
    session_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    next_generation: AtomicU64,
}

impl BridgeState {
    fn next_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::SeqCst)
    }

    fn lock_for(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .session_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }
}

pub(crate) struct BuiltInMessengerBridge {
    addr: SocketAddr,
    bearer_token: String,
    state: Arc<BridgeState>,
    shutdown_tx: watch::Sender<bool>,
}

impl BuiltInMessengerBridge {
    pub(crate) async fn start(
        secrets_dir: PathBuf,
        config: MessengerBridgeConfig,
    ) -> Result<Arc<Self>, String> {
        let bearer_token = generate_ephemeral_token()?;
        let state = Arc::new(BridgeState {
            bearer_token: bearer_token.clone(),
            secrets_dir,
            config,
            sessions: Mutex::new(HashMap::new()),
            session_locks: Mutex::new(HashMap::new()),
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
            .map_err(|err| format!("Could not bind built-in Messenger bridge on 127.0.0.1: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("Could not inspect built-in Messenger bridge address: {err}"))?;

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

    #[cfg(test)]
    pub(crate) fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for BuiltInMessengerBridge {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut guard) = self.state.sessions.lock() {
            guard.clear();
        }
    }
}

fn generate_ephemeral_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Could not generate Messenger bridge token.".to_owned())?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn verify_bearer(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ").map(str::trim) else {
        return false;
    };
    !token.is_empty() && constant_time_eq(token.as_bytes(), expected.as_bytes())
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Unauthorized Messenger bridge request." })),
    )
        .into_response()
}

fn bridge_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": message.into(),
            "code": code,
        })),
    )
        .into_response()
}

fn deserialize_opt_field<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

fn resolve_override_field(
    req_field: Option<Option<String>>,
    existing: Option<String>,
    persisted: Option<String>,
) -> Option<String> {
    match req_field {
        Some(opt) => opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        None => existing.or(persisted),
    }
}

#[derive(Deserialize, Default)]
struct StartSessionBody {
    #[serde(default, deserialize_with = "deserialize_opt_field")]
    browser_bot_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_field")]
    cdp_url: Option<Option<String>>,
    #[serde(default)]
    #[allow(dead_code)]
    session_mode: Option<String>,
}

#[derive(Deserialize)]
struct SendSessionBody {
    chat_id: String,
    text: String,
    #[serde(default)]
    #[allow(dead_code)]
    reply_to: Option<String>,
}

#[derive(Debug, Clone)]
struct ProbeResult {
    status: String,
    display_name: Option<String>,
    account_handle: Option<String>,
    message: Option<String>,
}

fn parse_probe_value(val: &Value) -> ProbeResult {
    let raw_state = val["state"].as_str().unwrap_or("needs_login");
    let status = match raw_state {
        "connected" => "connected",
        "needs_pin" => "needs_pin",
        "needs_login" => "needs_login",
        _ => "needs_login",
    }
    .to_owned();
    let display_name = val["display_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let account_handle = val["account_handle"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let message = val["message"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    ProbeResult {
        status,
        display_name,
        account_handle,
        message,
    }
}

async fn probe_session_over_cdp(
    config: &MessengerBridgeConfig,
    cdp_url: Option<&str>,
    browser_bot_id: Option<&str>,
    preferred_target_id: Option<&str>,
) -> Result<(String, ProbeResult), String> {
    let mut cdp = CdpRpcClient::connect(config, cdp_url, browser_bot_id).await?;
    let (target_id, session_id) = cdp.ensure_messenger_tab(preferred_target_id).await?;
    let val = cdp.eval_value(&session_id, PROBE_STATE_JS).await?;
    Ok((target_id, parse_probe_value(&val)))
}

fn status_payload(rec: &SessionRecord) -> Value {
    let needs_take_control = matches!(rec.status.as_str(), "needs_login" | "needs_pin");
    json!({
        "ok": rec.status != "error",
        "status": rec.status,
        "display_name": rec.display_name,
        "account_handle": rec.account_handle,
        "browser_bot_id": rec.browser_bot_id,
        "needs_take_control": needs_take_control,
        "message": rec.message,
        "last_error": rec.last_error,
    })
}

async fn start_session_http(
    State(state): State<Arc<BridgeState>>,
    AxumPath(raw_id): AxumPath<String>,
    headers: HeaderMap,
    body: Option<Json<StartSessionBody>>,
) -> Response {
    if !verify_bearer(&headers, &state.bearer_token) {
        return unauthorized();
    }
    let id = match validate_session_id(&raw_id) {
        Ok(v) => v.to_owned(),
        Err(err) => return bridge_error(StatusCode::BAD_REQUEST, "invalid_session_id", err),
    };
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let lock = state.lock_for(&id);
    let _guard = lock.lock().await;

    let persisted = load_persisted_session(&state.secrets_dir, &id);
    let existing = state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();

    let prev_bot_id = existing
        .as_ref()
        .and_then(|e| e.browser_bot_id.clone())
        .or_else(|| persisted.as_ref().and_then(|p| p.browser_bot_id.clone()));
    let prev_cdp_url = existing
        .as_ref()
        .and_then(|e| e.cdp_url.clone())
        .or_else(|| persisted.as_ref().and_then(|p| p.cdp_url.clone()));

    let browser_bot_id = resolve_override_field(
        req.browser_bot_id,
        existing.as_ref().and_then(|e| e.browser_bot_id.clone()),
        persisted.as_ref().and_then(|p| p.browser_bot_id.clone()),
    );
    let cdp_url = resolve_override_field(
        req.cdp_url,
        existing.as_ref().and_then(|e| e.cdp_url.clone()),
        persisted.as_ref().and_then(|p| p.cdp_url.clone()),
    );
    let endpoint_changed = browser_bot_id != prev_bot_id || cdp_url != prev_cdp_url;
    let preferred_target = if endpoint_changed {
        None
    } else {
        existing
            .as_ref()
            .and_then(|e| e.target_id.clone())
            .or_else(|| persisted.as_ref().and_then(|p| p.target_id.clone()))
    };

    let generation = state.next_generation();
    match probe_session_over_cdp(
        &state.config,
        cdp_url.as_deref(),
        browser_bot_id.as_deref(),
        preferred_target.as_deref(),
    )
    .await
    {
        Ok((target_id, probe)) => {
            let rec = SessionRecord {
                generation,
                browser_bot_id: browser_bot_id.clone(),
                cdp_url: cdp_url.clone(),
                target_id: Some(target_id.clone()),
                status: probe.status.clone(),
                display_name: probe
                    .display_name
                    .or_else(|| existing.as_ref().and_then(|e| e.display_name.clone())),
                account_handle: probe
                    .account_handle
                    .or_else(|| existing.as_ref().and_then(|e| e.account_handle.clone())),
                message: probe.message,
                last_error: None,
            };
            let _ = save_persisted_session(
                &state.secrets_dir,
                &id,
                &PersistedSessionMeta {
                    browser_bot_id: rec.browser_bot_id.clone(),
                    cdp_url: rec.cdp_url.clone(),
                    target_id: rec.target_id.clone(),
                    display_name: rec.display_name.clone(),
                    account_handle: rec.account_handle.clone(),
                    last_state: rec.status.clone(),
                    updated_ms: now(),
                },
            );
            state
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, rec.clone());
            (StatusCode::OK, Json(status_payload(&rec))).into_response()
        }
        Err(err) => {
            let rec = SessionRecord {
                generation,
                browser_bot_id: browser_bot_id.clone(),
                cdp_url: cdp_url.clone(),
                target_id: preferred_target.clone(),
                status: "error".to_owned(),
                display_name: existing.as_ref().and_then(|e| e.display_name.clone()),
                account_handle: existing.as_ref().and_then(|e| e.account_handle.clone()),
                message: Some(err.clone()),
                last_error: Some(err.clone()),
            };
            if persisted.is_some() || endpoint_changed {
                let _ = save_persisted_session(
                    &state.secrets_dir,
                    &id,
                    &PersistedSessionMeta {
                        browser_bot_id: rec.browser_bot_id.clone(),
                        cdp_url: rec.cdp_url.clone(),
                        target_id: rec.target_id.clone(),
                        display_name: rec.display_name.clone(),
                        account_handle: rec.account_handle.clone(),
                        last_state: rec.status.clone(),
                        updated_ms: now(),
                    },
                );
            }
            state
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, rec);
            bridge_error(StatusCode::BAD_GATEWAY, "cdp_unavailable", err)
        }
    }
}

async fn status_session_http(
    State(state): State<Arc<BridgeState>>,
    AxumPath(raw_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !verify_bearer(&headers, &state.bearer_token) {
        return unauthorized();
    }
    let id = match validate_session_id(&raw_id) {
        Ok(v) => v.to_owned(),
        Err(err) => return bridge_error(StatusCode::BAD_REQUEST, "invalid_session_id", err),
    };
    let lock = state.lock_for(&id);
    let _guard = lock.lock().await;

    let existing = state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();
    let persisted = load_persisted_session(&state.secrets_dir, &id);

    let (browser_bot_id, cdp_url, target_id, prev_display, prev_handle, generation) =
        if let Some(rec) = existing {
            (
                rec.browser_bot_id,
                rec.cdp_url,
                rec.target_id,
                rec.display_name,
                rec.account_handle,
                rec.generation,
            )
        } else if let Some(p) = persisted {
            (
                p.browser_bot_id,
                p.cdp_url,
                p.target_id,
                p.display_name,
                p.account_handle,
                state.next_generation(),
            )
        } else {
            return (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "status": "disconnected",
                    "display_name": null,
                    "account_handle": null,
                    "browser_bot_id": null,
                    "needs_take_control": false,
                    "message": "Messenger session has not been started.",
                    "last_error": null,
                })),
            )
                .into_response();
        };

    match probe_session_over_cdp(
        &state.config,
        cdp_url.as_deref(),
        browser_bot_id.as_deref(),
        target_id.as_deref(),
    )
    .await
    {
        Ok((new_target_id, probe)) => {
            let rec = SessionRecord {
                generation,
                browser_bot_id,
                cdp_url,
                target_id: Some(new_target_id),
                status: probe.status,
                display_name: probe.display_name.or(prev_display),
                account_handle: probe.account_handle.or(prev_handle),
                message: probe.message,
                last_error: None,
            };
            let _ = save_persisted_session(
                &state.secrets_dir,
                &id,
                &PersistedSessionMeta {
                    browser_bot_id: rec.browser_bot_id.clone(),
                    cdp_url: rec.cdp_url.clone(),
                    target_id: rec.target_id.clone(),
                    display_name: rec.display_name.clone(),
                    account_handle: rec.account_handle.clone(),
                    last_state: rec.status.clone(),
                    updated_ms: now(),
                },
            );
            state
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, rec.clone());
            (StatusCode::OK, Json(status_payload(&rec))).into_response()
        }
        Err(err) => {
            let rec = SessionRecord {
                generation,
                browser_bot_id,
                cdp_url,
                target_id,
                status: "error".to_owned(),
                display_name: prev_display,
                account_handle: prev_handle,
                message: Some(err.clone()),
                last_error: Some(err),
            };
            state
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, rec.clone());
            (StatusCode::OK, Json(status_payload(&rec))).into_response()
        }
    }
}

async fn sync_session_http(
    State(state): State<Arc<BridgeState>>,
    AxumPath(raw_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !verify_bearer(&headers, &state.bearer_token) {
        return unauthorized();
    }
    let id = match validate_session_id(&raw_id) {
        Ok(v) => v.to_owned(),
        Err(err) => return bridge_error(StatusCode::BAD_REQUEST, "invalid_session_id", err),
    };
    let lock = state.lock_for(&id);
    let _guard = lock.lock().await;

    let session_opt = state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
        .or_else(|| {
            load_persisted_session(&state.secrets_dir, &id).map(|p| SessionRecord {
                generation: state.next_generation(),
                browser_bot_id: p.browser_bot_id,
                cdp_url: p.cdp_url,
                target_id: p.target_id,
                status: if p.last_state.is_empty() {
                    "disconnected".to_owned()
                } else {
                    p.last_state
                },
                display_name: p.display_name,
                account_handle: p.account_handle,
                message: None,
                last_error: None,
            })
        });
    let Some(mut rec) = session_opt else {
        return bridge_error(
            StatusCode::CONFLICT,
            "not_started",
            "Messenger bridge session is not started. Call /start first.",
        );
    };

    let mut cdp = match CdpRpcClient::connect(
        &state.config,
        rec.cdp_url.as_deref(),
        rec.browser_bot_id.as_deref(),
    )
    .await
    {
        Ok(c) => c,
        Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "cdp_unavailable", err),
    };
    let (target_id, session_id) = match cdp.ensure_messenger_tab(rec.target_id.as_deref()).await {
        Ok(pair) => pair,
        Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "cdp_tab_error", err),
    };
    rec.target_id = Some(target_id);

    let probe_val = match cdp.eval_value(&session_id, PROBE_STATE_JS).await {
        Ok(v) => v,
        Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "probe_failed", err),
    };
    let probe = parse_probe_value(&probe_val);
    rec.status = probe.status.clone();
    if probe.display_name.is_some() {
        rec.display_name = probe.display_name.clone();
    }
    if probe.account_handle.is_some() {
        rec.account_handle = probe.account_handle.clone();
    }
    rec.message = probe.message.clone();
    rec.last_error = None;
    state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), rec.clone());

    if probe.status != "connected" {
        let msg = probe.message.unwrap_or_else(|| {
            if probe.status == "needs_pin" {
                "Messenger Secure Storage PIN required in Browser Box.".to_owned()
            } else {
                "Facebook Messenger login required in Browser Box.".to_owned()
            }
        });
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": msg,
                "code": probe.status,
                "status": probe.status,
                "needs_take_control": true,
            })),
        )
            .into_response();
    }

    let sync_val = match cdp.eval_value(&session_id, SYNC_MESSAGES_JS).await {
        Ok(v) => v,
        Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "sync_failed", err),
    };

    let mut chats_out = Vec::new();
    if let Some(arr) = sync_val.get("chats").and_then(Value::as_array) {
        for c in arr.iter().take(MAX_SYNC_CHATS) {
            let Ok(chat_id) = normalize_thread_id(c["chat_id"].as_str().unwrap_or("")) else {
                continue;
            };
            chats_out.push(json!({
                "chat_id": chat_id,
                "title": c["title"].as_str().unwrap_or(&chat_id),
                "is_group": c["is_group"].as_bool().unwrap_or(false),
                "unread_count": c["unread_count"].as_i64().unwrap_or(0),
                "preview": c["preview"].as_str().unwrap_or(""),
                "timestamp_ms": c["timestamp_ms"].as_i64().unwrap_or_else(now),
            }));
        }
    }

    let mut messages_out = Vec::new();
    if let Some(arr) = sync_val.get("messages").and_then(Value::as_array) {
        for m in arr.iter().take(MAX_SYNC_MESSAGES) {
            let Ok(chat_id) = normalize_thread_id(m["chat_id"].as_str().unwrap_or("")) else {
                continue;
            };
            let body = m["body"].as_str().unwrap_or("").trim();
            if body.is_empty() {
                continue;
            }
            let from_me = m["from_me"].as_bool().unwrap_or(false);
            let sender_name = m["sender_name"].as_str().unwrap_or("").trim();
            let raw_msg_id = m["id"].as_str().unwrap_or("").trim();
            let msg_id = if !raw_msg_id.is_empty() && raw_msg_id.len() <= 120 {
                raw_msg_id.to_owned()
            } else {
                deterministic_message_id(&chat_id, sender_name, from_me, body)
            };
            let is_group = m["is_group"].as_bool().unwrap_or(false);
            let chat_title = m["chat_title"].as_str().unwrap_or(&chat_id);
            messages_out.push(json!({
                "id": msg_id,
                "chat_id": chat_id,
                "chat_type": if is_group { "group" } else { "user" },
                "chat_title": chat_title,
                "is_group": is_group,
                "sender_id": m["sender_id"].as_str().unwrap_or(if from_me { "me" } else { &chat_id }),
                "sender_name": sender_name,
                "from_me": from_me,
                "body": body,
                "timestamp_ms": m["timestamp_ms"].as_i64().unwrap_or_else(now),
            }));
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "status": "connected",
            "display_name": rec.display_name,
            "chats": chats_out,
            "messages": messages_out,
        })),
    )
        .into_response()
}

fn build_open_thread_js(chat_id: &str) -> String {
    let encoded = serde_json::to_string(chat_id).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        r#"(function() {{
  const targetId = {encoded};
  const url = String(window.location.href || '');
  const currentMatch = url.match(/\/messages\/(?:e2ee\/)?t\/([^/?#]+)/i);
  if (currentMatch && decodeURIComponent(currentMatch[1]) === targetId) {{
    return {{ already_open: true, clicked: false, href: url }};
  }}
  const links = document.querySelectorAll('a[href*="/messages/t/"], a[href*="/messages/e2ee/t/"]');
  for (const link of links) {{
    const href = String(link.getAttribute('href') || '');
    const m = href.match(/\/messages\/(?:e2ee\/)?t\/([^/?#]+)/i);
    if (m && decodeURIComponent(m[1]) === targetId) {{
      link.click();
      return {{ already_open: false, clicked: true, href }};
    }}
  }}
  return {{ already_open: false, clicked: false, href: null }};
}})()"#
    )
}

const READ_LOCATION_JS: &str = r#"(function() {
  return { href: String(window.location.href || '') };
})()"#;

const FOCUS_COMPOSER_JS: &str = r#"(function() {
  const href = String(window.location.href || '');
  const composer =
    document.querySelector('[role="main"] [role="textbox"][contenteditable="true"]') ||
    document.querySelector('[role="textbox"][aria-label*="Message" i][contenteditable="true"]') ||
    document.querySelector('[role="textbox"][contenteditable="true"]');
  if (!composer) {
    return { found: false, href };
  }
  composer.focus();
  return { found: true, href };
})()"#;

const CHECK_COMPOSER_TEXT_JS: &str = r#"(function() {
  const composer =
    document.querySelector('[role="main"] [role="textbox"][contenteditable="true"]') ||
    document.querySelector('[role="textbox"][aria-label*="Message" i][contenteditable="true"]') ||
    document.querySelector('[role="textbox"][contenteditable="true"]');
  if (!composer) {
    return { has_text: false, text_len: 0 };
  }
  const txt = String(composer.innerText || composer.textContent || '')
    .replace(/\u200b/g, '')
    .trim();
  return { has_text: txt.length > 0, text_len: txt.length };
})()"#;

const CLICK_SEND_FALLBACK_JS: &str = r#"(function() {
  const composer =
    document.querySelector('[role="main"] [role="textbox"][contenteditable="true"]') ||
    document.querySelector('[role="textbox"][aria-label*="Message" i][contenteditable="true"]') ||
    document.querySelector('[role="textbox"][contenteditable="true"]');
  const unsent = composer
    ? String(composer.innerText || composer.textContent || '').replace(/\u200b/g, '').trim()
    : '';
  if (!unsent) {
    return { clicked: false, reason: 'composer_empty' };
  }
  const candidates = document.querySelectorAll(
    '[role="main"] [role="button"][aria-label], [role="main"] button[aria-label], button[aria-label]'
  );
  for (const btn of candidates) {
    const label = String(btn.getAttribute('aria-label') || '').trim().toLowerCase();
    if (!label) continue;
    if (
      label.includes('like') ||
      label.includes('react') ||
      label.includes('thumb') ||
      label.includes('emoji') ||
      label.includes('voice') ||
      label.includes('sticker') ||
      label.includes('gif')
    ) {
      continue;
    }
    if (label === 'press enter to send' || label === 'send' || label === 'send message') {
      btn.click();
      return { clicked: true, label };
    }
  }
  return { clicked: false, reason: 'no_send_button' };
})()"#;

async fn send_session_http(
    State(state): State<Arc<BridgeState>>,
    AxumPath(raw_id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<SendSessionBody>,
) -> Response {
    if !verify_bearer(&headers, &state.bearer_token) {
        return unauthorized();
    }
    let id = match validate_session_id(&raw_id) {
        Ok(v) => v.to_owned(),
        Err(err) => return bridge_error(StatusCode::BAD_REQUEST, "invalid_session_id", err),
    };
    let chat_id = match normalize_thread_id(&body.chat_id) {
        Ok(v) => v,
        Err(err) => return bridge_error(StatusCode::BAD_REQUEST, "invalid_chat_id", err),
    };
    let text = body.text.trim();
    if text.is_empty() {
        return bridge_error(
            StatusCode::BAD_REQUEST,
            "empty_message",
            "Message text cannot be empty.",
        );
    }

    let lock = state.lock_for(&id);
    let _guard = lock.lock().await;

    let session_opt = state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
        .or_else(|| {
            load_persisted_session(&state.secrets_dir, &id).map(|p| SessionRecord {
                generation: state.next_generation(),
                browser_bot_id: p.browser_bot_id,
                cdp_url: p.cdp_url,
                target_id: p.target_id,
                status: p.last_state,
                display_name: p.display_name,
                account_handle: p.account_handle,
                message: None,
                last_error: None,
            })
        });
    let Some(mut rec) = session_opt else {
        return bridge_error(
            StatusCode::CONFLICT,
            "not_started",
            "Messenger bridge session is not started. Connect the account first.",
        );
    };

    let mut cdp = match CdpRpcClient::connect(
        &state.config,
        rec.cdp_url.as_deref(),
        rec.browser_bot_id.as_deref(),
    )
    .await
    {
        Ok(c) => c,
        Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "cdp_unavailable", err),
    };
    let (target_id, session_id) = match cdp.ensure_messenger_tab(rec.target_id.as_deref()).await {
        Ok(pair) => pair,
        Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "cdp_tab_error", err),
    };
    rec.target_id = Some(target_id);

    // 1. Verify logged in & unlocked before sending
    let probe_val = match cdp.eval_value(&session_id, PROBE_STATE_JS).await {
        Ok(v) => v,
        Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "probe_failed", err),
    };
    let probe = parse_probe_value(&probe_val);
    rec.status = probe.status.clone();
    state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), rec.clone());
    if probe.status != "connected" {
        let msg = match probe.status.as_str() {
            "needs_pin" => "Cannot send: Facebook Messenger is locked waiting for your Secure Storage PIN in Browser Box.",
            _ => "Cannot send: Facebook Messenger is logged out. Sign in via Browser Box first.",
        };
        return bridge_error(StatusCode::CONFLICT, &probe.status, msg);
    }

    // 2. Open target thread (click in sidebar or navigate directly to /messages/t/{chat_id})
    let open_res = match cdp
        .eval_value(&session_id, &build_open_thread_js(&chat_id))
        .await
    {
        Ok(v) => v,
        Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "thread_select_failed", err),
    };
    let already_open = open_res["already_open"].as_bool().unwrap_or(false);
    let clicked = open_res["clicked"].as_bool().unwrap_or(false);
    let mut last_href = open_res["href"].as_str().unwrap_or("").to_owned();
    if already_open {
        if !thread_url_matches_chat_id(&last_href, &chat_id) {
            return bridge_error(
                StatusCode::CONFLICT,
                "thread_url_mismatch",
                format!(
                    "Refusing to send: active Messenger URL `{last_href}` does not match thread `{chat_id}`."
                ),
            );
        }
    } else {
        if !clicked {
            let thread_url = format!("https://www.facebook.com/messages/t/{chat_id}");
            if let Err(err) = cdp
                .call(Some(&session_id), "Page.navigate", json!({ "url": thread_url }))
                .await
            {
                return bridge_error(StatusCode::BAD_GATEWAY, "navigate_failed", err);
            }
        }
        let mut matched_url = false;
        for _ in 0..NAV_POLL_ATTEMPTS {
            tokio::time::sleep(NAV_POLL_INTERVAL).await;
            let loc_val = match cdp.eval_value(&session_id, READ_LOCATION_JS).await {
                Ok(v) => v,
                Err(err) => {
                    return bridge_error(StatusCode::BAD_GATEWAY, "thread_verify_failed", err);
                }
            };
            last_href = loc_val["href"].as_str().unwrap_or("").to_owned();
            if thread_url_matches_chat_id(&last_href, &chat_id) {
                matched_url = true;
                break;
            }
        }
        if !matched_url {
            return bridge_error(
                StatusCode::CONFLICT,
                "thread_url_mismatch",
                format!(
                    "Refusing to send: Messenger navigated to `{last_href}` instead of thread `{chat_id}`. Verify the thread ID or open the conversation in Browser Box."
                ),
            );
        }
    }

    // 3. Focus composer while re-verifying the active URL still matches chat_id
    let mut composer_found = false;
    for attempt in 0..COMPOSER_FOCUS_ATTEMPTS {
        let focus_res = match cdp.eval_value(&session_id, FOCUS_COMPOSER_JS).await {
            Ok(v) => v,
            Err(err) => return bridge_error(StatusCode::BAD_GATEWAY, "composer_probe_failed", err),
        };
        let focus_href = focus_res["href"].as_str().unwrap_or(&last_href).to_owned();
        if !thread_url_matches_chat_id(&focus_href, &chat_id) {
            return bridge_error(
                StatusCode::CONFLICT,
                "thread_url_mismatch",
                format!(
                    "Refusing to send: Messenger redirected to `{focus_href}` instead of thread `{chat_id}` before typing."
                ),
            );
        }
        if focus_res["found"].as_bool().unwrap_or(false) {
            composer_found = true;
            break;
        }
        if attempt + 1 < COMPOSER_FOCUS_ATTEMPTS {
            tokio::time::sleep(NAV_POLL_INTERVAL).await;
        }
    }
    if !composer_found {
        return bridge_error(
            StatusCode::NOT_FOUND,
            "thread_not_found",
            format!("Messenger thread `{chat_id}` could not be opened or its message composer is unavailable."),
        );
    }

    // 4. Insert text via CDP Input.insertText (safe with React/Lexical editors & Unicode)
    if let Err(err) = cdp
        .call(Some(&session_id), "Input.insertText", json!({ "text": text }))
        .await
    {
        return bridge_error(StatusCode::BAD_GATEWAY, "insert_text_failed", err);
    }
    tokio::time::sleep(SEND_SETTLE_DELAY).await;

    // 5. Submit with Enter key; only invoke Send-button fallback if composer still holds unsent text
    if let Err(err) = cdp
        .call(
            Some(&session_id),
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyDown",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )
        .await
    {
        return bridge_error(StatusCode::BAD_GATEWAY, "send_key_failed", err);
    }
    let _ = cdp
        .call(
            Some(&session_id),
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )
        .await;
    tokio::time::sleep(SEND_SETTLE_DELAY).await;
    let still_unsent = cdp
        .eval_value(&session_id, CHECK_COMPOSER_TEXT_JS)
        .await
        .ok()
        .and_then(|v| v["has_text"].as_bool())
        .unwrap_or(false);
    if still_unsent {
        let _ = cdp.eval_value(&session_id, CLICK_SEND_FALLBACK_JS).await;
    }

    let msg_id = format!("fbm_out_{}_{}", now(), &random_hex_id()[..8]);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "message_id": msg_id,
            "chat_id": chat_id,
        })),
    )
        .into_response()
}

async fn logout_session_http(
    State(state): State<Arc<BridgeState>>,
    AxumPath(raw_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !verify_bearer(&headers, &state.bearer_token) {
        return unauthorized();
    }
    let id = match validate_session_id(&raw_id) {
        Ok(v) => v.to_owned(),
        Err(err) => return bridge_error(StatusCode::BAD_REQUEST, "invalid_session_id", err),
    };
    let lock = state.lock_for(&id);
    let _guard = lock.lock().await;

    state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    delete_persisted_session(&state.secrets_dir, &id);

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "status": "disconnected",
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Unit tests (loopback bridge + real mock CDP WebSocket server)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    struct MockCdpBehavior {
        probe_state: String,
        display_name: Option<String>,
        composer_found: bool,
        current_url: String,
        redirect_url: Option<String>,
        composer_has_text_after_enter: bool,
        send_fallback_calls: usize,
        chats: Vec<Value>,
        messages: Vec<Value>,
        inserted_texts: Vec<String>,
        navigated_urls: Vec<String>,
    }

    impl Default for MockCdpBehavior {
        fn default() -> Self {
            Self {
                probe_state: "connected".to_owned(),
                display_name: Some("Konrad S.".to_owned()),
                composer_found: true,
                current_url: "https://www.facebook.com/messages/t/1000012345".to_owned(),
                redirect_url: None,
                composer_has_text_after_enter: false,
                send_fallback_calls: 0,
                chats: vec![json!({
                    "chat_id": "1000012345",
                    "title": "Alice Mercer",
                    "is_group": false,
                    "unread_count": 1,
                    "preview": "Hey, are we still on for 3pm?",
                    "timestamp_ms": 1_735_000_000_000_i64,
                })],
                messages: vec![json!({
                    "id": "mid_alice_1",
                    "chat_id": "1000012345",
                    "chat_title": "Alice Mercer",
                    "chat_type": "user",
                    "is_group": false,
                    "sender_id": "1000012345",
                    "sender_name": "Alice Mercer",
                    "from_me": false,
                    "body": "Hey, are we still on for 3pm?",
                    "timestamp_ms": 1_735_000_000_000_i64,
                })],
                inserted_texts: Vec::new(),
                navigated_urls: Vec::new(),
            }
        }
    }

    async fn spawn_mock_cdp_server(
        behavior: Arc<Mutex<MockCdpBehavior>>,
    ) -> (String, watch::Sender<bool>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, mut stop_rx) = watch::channel(false);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() { break; }
                    }
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break };
                        let behavior = Arc::clone(&behavior);
                        tokio::spawn(async move {
                            let mut peek = [0u8; 512];
                            let n = match stream.peek(&mut peek).await {
                                Ok(n) if n > 0 => n,
                                _ => return,
                            };
                            let head = String::from_utf8_lossy(&peek[..n]);
                            if head.starts_with("GET /json/version") {
                                let mut sink = [0u8; 1024];
                                let _ = stream.read(&mut sink).await;
                                let body = json!({
                                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/mock")
                                }).to_string();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                                return;
                            }
                            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                                return;
                            };
                            let (mut ws_tx, mut ws_rx) = ws.split();
                            while let Some(Ok(frame)) = ws_rx.next().await {
                                let WsMessage::Text(text) = frame else { continue };
                                let Ok(req) = serde_json::from_str::<Value>(text.as_ref()) else { continue };
                                let id = req["id"].as_u64().unwrap_or(0);
                                let method = req["method"].as_str().unwrap_or("");
                                let params = &req["params"];
                                let result = match method {
                                    "Target.getTargets" => json!({
                                        "targetInfos": [{
                                            "targetId": "target-fb-1",
                                            "type": "page",
                                            "url": behavior.lock().unwrap().current_url.clone()
                                        }]
                                    }),
                                    "Target.createTarget" => json!({ "targetId": "target-fb-1" }),
                                    "Target.attachToTarget" => json!({ "sessionId": "cdp-sess-1" }),
                                    "Page.navigate" => {
                                        if let Some(u) = params["url"].as_str() {
                                            let mut b = behavior.lock().unwrap();
                                            b.navigated_urls.push(u.to_owned());
                                            b.current_url = b
                                                .redirect_url
                                                .clone()
                                                .unwrap_or_else(|| u.to_owned());
                                        }
                                        json!({ "frameId": "frame-1" })
                                    }
                                    "Input.insertText" => {
                                        if let Some(t) = params["text"].as_str() {
                                            behavior.lock().unwrap().inserted_texts.push(t.to_owned());
                                        }
                                        json!({})
                                    }
                                    "Input.dispatchKeyEvent" => json!({}),
                                    "Runtime.evaluate" => {
                                        let expr = params["expression"].as_str().unwrap_or("");
                                        let mut b = behavior.lock().unwrap();
                                        let val = if expr.contains("needs_pin") && expr.contains("needs_login") {
                                            json!({
                                                "state": b.probe_state,
                                                "url": b.current_url,
                                                "display_name": b.display_name,
                                                "account_handle": null,
                                                "message": format!("State is {}", b.probe_state),
                                            })
                                        } else if expr.contains("MAX_CHATS") {
                                            json!({
                                                "url": b.current_url,
                                                "chats": b.chats,
                                                "messages": b.messages,
                                            })
                                        } else if expr.contains("already_open") {
                                            json!({ "already_open": false, "clicked": false, "href": null })
                                        } else if expr.contains("composer.focus") {
                                            json!({ "found": b.composer_found, "href": b.current_url })
                                        } else if expr.contains("has_text") {
                                            json!({
                                                "has_text": b.composer_has_text_after_enter,
                                                "text_len": if b.composer_has_text_after_enter { 5 } else { 0 }
                                            })
                                        } else if expr.contains("no_send_button") {
                                            b.send_fallback_calls += 1;
                                            json!({ "clicked": true, "label": "press enter to send" })
                                        } else if expr.contains("window.location.href") {
                                            json!({ "href": b.current_url })
                                        } else {
                                            json!({})
                                        };
                                        json!({ "result": { "type": "object", "value": val } })
                                    }
                                    _ => json!({}),
                                };
                                let reply = json!({ "id": id, "result": result }).to_string();
                                if ws_tx.send(WsMessage::Text(reply.into())).await.is_err() {
                                    break;
                                }
                            }
                        });
                    }
                }
            }
        });

        (format!("http://127.0.0.1:{port}"), stop_tx)
    }

    #[test]
    fn thread_url_matching_accepts_regular_and_e2ee_and_rejects_mismatches() {
        assert!(thread_url_matches_chat_id(
            "https://www.facebook.com/messages/t/1000012345",
            "1000012345"
        ));
        assert!(thread_url_matches_chat_id(
            "https://www.facebook.com/messages/t/1000012345/?foo=bar#top",
            "1000012345"
        ));
        assert!(thread_url_matches_chat_id(
            "https://www.facebook.com/messages/e2ee/t/99887766/",
            "99887766"
        ));
        assert!(thread_url_matches_chat_id(
            "/messages/e2ee/t/99887766?ref=nav",
            "99887766"
        ));

        // Mismatches, prefix collisions, login redirects with query decoys, and wrong hosts
        assert!(!thread_url_matches_chat_id(
            "https://www.facebook.com/messages/t/9999999",
            "1000012345"
        ));
        assert!(!thread_url_matches_chat_id(
            "https://www.facebook.com/messages/t/10000123459",
            "1000012345"
        ));
        assert!(!thread_url_matches_chat_id(
            "https://www.facebook.com/messages/",
            "1000012345"
        ));
        assert!(!thread_url_matches_chat_id(
            "https://www.facebook.com/login/?next=https://www.facebook.com/messages/t/1000012345",
            "1000012345"
        ));
        assert!(!thread_url_matches_chat_id(
            "https://evil.example/messages/t/1000012345",
            "1000012345"
        ));
        assert!(!thread_url_matches_chat_id(
            "https://www.facebook.com/messages/t/1000012345/settings",
            "1000012345"
        ));
    }

    #[test]
    fn send_fallback_js_excludes_like_reaction_and_sync_js_fixes_group_precedence() {
        // Concern 2: CLICK_SEND_FALLBACK_JS must NOT use broad [aria-label*="Send"]
        // and must explicitly exclude "Send a like" / reactions / thumbs / emoji / voice.
        assert!(
            !CLICK_SEND_FALLBACK_JS.contains(r#"aria-label*="Send""#),
            "must not match arbitrary aria-label containing 'Send' such as 'Send a like'"
        );
        for blocked in ["'like'", "'react'", "'thumb'", "'emoji'", "'voice'"] {
            assert!(
                CLICK_SEND_FALLBACK_JS.contains(blocked),
                "CLICK_SEND_FALLBACK_JS should explicitly reject {blocked}"
            );
        }
        assert!(CLICK_SEND_FALLBACK_JS.contains("'press enter to send'"));
        assert!(CLICK_SEND_FALLBACK_JS.contains("label === 'send'"));

        // Verify the exact JS exclusion predicate logic rejects "Send a like" and accepts "Send" / "Press enter to send"
        let js_like_check = |raw: &str| -> bool {
            let label = raw.trim().to_ascii_lowercase();
            if label.is_empty()
                || label.contains("like")
                || label.contains("react")
                || label.contains("thumb")
                || label.contains("emoji")
                || label.contains("voice")
                || label.contains("sticker")
                || label.contains("gif")
            {
                return false;
            }
            label == "press enter to send" || label == "send" || label == "send message"
        };
        assert!(!js_like_check("Send a like"));
        assert!(!js_like_check("Send a 👍"));
        assert!(!js_like_check("Send a voice clip"));
        assert!(!js_like_check("Send emoji"));
        assert!(js_like_check("Press enter to send"));
        assert!(js_like_check("Send"));
        assert!(js_like_check("Send message"));

        // Concern 3: SYNC_MESSAGES_JS must not negate length before comparing > 1.
        assert!(SYNC_MESSAGES_JS.contains("row.querySelectorAll('img[alt]').length > 1"));
        assert!(!SYNC_MESSAGES_JS.contains("!!row.querySelectorAll('img[alt]').length > 1"));
    }

    #[test]
    fn thread_id_normalization_extracts_from_messenger_urls_and_rejects_bad_ids() {
        assert_eq!(normalize_thread_id("1000012345").unwrap(), "1000012345");
        assert_eq!(
            normalize_thread_id("https://www.facebook.com/messages/t/1000012345/?foo=bar").unwrap(),
            "1000012345"
        );
        assert_eq!(
            normalize_thread_id("/messages/e2ee/t/99887766/").unwrap(),
            "99887766"
        );
        assert!(normalize_thread_id("").is_err());
        assert!(normalize_thread_id("bad id with spaces").is_err());
        assert!(normalize_thread_id("../../../etc/passwd").is_err());
    }

    #[test]
    fn deterministic_message_id_is_stable_and_distinct() {
        let a = deterministic_message_id("10001", "Alice", false, "Hello world");
        let b = deterministic_message_id("10001", "alice", false, "Hello world");
        let c = deterministic_message_id("10001", "Alice", true, "Hello world");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("fbm_"));
    }

    #[tokio::test]
    async fn loopback_bridge_round_trip_auth_login_pin_sync_send_logout() {
        let tmp = tempfile::tempdir().unwrap();
        let behavior = Arc::new(Mutex::new(MockCdpBehavior {
            probe_state: "needs_login".to_owned(),
            ..Default::default()
        }));
        let (cdp_url, stop_cdp) = spawn_mock_cdp_server(Arc::clone(&behavior)).await;

        let bridge = BuiltInMessengerBridge::start(
            tmp.path().join("messenger-secrets"),
            MessengerBridgeConfig::for_cdp_url(tmp.path().to_path_buf(), cdp_url),
        )
        .await
        .unwrap();
        assert!(bridge.base_url().starts_with("http://127.0.0.1:"));

        let http = reqwest::Client::new();
        async fn read_json(resp: reqwest::Response) -> Value {
            let bytes = resp.bytes().await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }

        // 1. Missing/wrong bearer token must be rejected with 401.
        let unauth = http
            .get(format!("{}/sessions/fb1/status", bridge.base_url()))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Start session while logged out -> needs_login + needs_take_control.
        let started_resp = http
            .post(format!("{}/sessions/fb1/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&json!({ "browser_bot_id": "bot-1" })).unwrap())
            .send()
            .await
            .unwrap();
        let started: Value = read_json(started_resp).await;
        assert_eq!(started["status"], "needs_login");
        assert_eq!(started["needs_take_control"], true);

        // Sync while logged out -> 409 needs_login.
        let sync_lo = http
            .post(format!("{}/sessions/fb1/sync", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        assert_eq!(sync_lo.status(), StatusCode::CONFLICT);
        let sync_lo_json: Value = read_json(sync_lo).await;
        assert_eq!(sync_lo_json["code"], "needs_login");

        // 3. Transition to E2EE PIN prompt -> status reports needs_pin, send returns 409 needs_pin.
        behavior.lock().unwrap().probe_state = "needs_pin".to_owned();
        let st_pin_resp = http
            .get(format!("{}/sessions/fb1/status", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        let st_pin: Value = read_json(st_pin_resp).await;
        assert_eq!(st_pin["status"], "needs_pin");
        assert_eq!(st_pin["needs_take_control"], true);

        let send_pin = http
            .post(format!("{}/sessions/fb1/send", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&json!({ "chat_id": "1000012345", "text": "Hi!" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(send_pin.status(), StatusCode::CONFLICT);
        let send_pin_json: Value = read_json(send_pin).await;
        assert_eq!(send_pin_json["code"], "needs_pin");

        // 4. Transition to connected -> sync returns chats & messages, send types into composer.
        behavior.lock().unwrap().probe_state = "connected".to_owned();
        let synced_resp = http
            .post(format!("{}/sessions/fb1/sync", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        let synced: Value = read_json(synced_resp).await;
        assert_eq!(synced["status"], "connected");
        assert_eq!(synced["chats"].as_array().unwrap().len(), 1);
        assert_eq!(synced["messages"][0]["id"], "mid_alice_1");
        assert_eq!(synced["messages"][0]["body"], "Hey, are we still on for 3pm?");

        let sent_resp = http
            .post(format!("{}/sessions/fb1/send", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&json!({ "chat_id": "1000012345", "text": "Yes, see you at 3!" }))
                    .unwrap(),
            )
            .send()
            .await
            .unwrap();
        let sent: Value = read_json(sent_resp).await;
        assert_eq!(sent["ok"], true);
        assert!(sent["message_id"].as_str().unwrap().starts_with("fbm_out_"));
        assert_eq!(
            behavior.lock().unwrap().inserted_texts,
            vec!["Yes, see you at 3!"]
        );
        assert_eq!(
            behavior.lock().unwrap().navigated_urls,
            vec!["https://www.facebook.com/messages/t/1000012345"]
        );

        // 5. Missing composer -> 404 thread_not_found.
        behavior.lock().unwrap().composer_found = false;
        let not_found = http
            .post(format!("{}/sessions/fb1/send", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&json!({ "chat_id": "9999999", "text": "Hello?" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
        let nf_json: Value = read_json(not_found).await;
        assert_eq!(nf_json["code"], "thread_not_found");

        // 6. Logout clears session and persisted metadata.
        let logged_out_resp = http
            .post(format!("{}/sessions/fb1/logout", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        let logged_out: Value = read_json(logged_out_resp).await;
        assert_eq!(logged_out["status"], "disconnected");

        let st_after_resp = http
            .get(format!("{}/sessions/fb1/status", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .send()
            .await
            .unwrap();
        let st_after: Value = read_json(st_after_resp).await;
        assert_eq!(st_after["status"], "disconnected");

        bridge.shutdown();
        let _ = stop_cdp.send(true);
    }

    #[tokio::test]
    async fn send_refuses_wrong_thread_redirect_and_only_clicks_fallback_when_composer_unsent() {
        let tmp = tempfile::tempdir().unwrap();
        let behavior = Arc::new(Mutex::new(MockCdpBehavior {
            probe_state: "connected".to_owned(),
            redirect_url: Some("https://www.facebook.com/messages/t/wrong_thread_999".to_owned()),
            ..Default::default()
        }));
        let (cdp_url, stop_cdp) = spawn_mock_cdp_server(Arc::clone(&behavior)).await;

        let bridge = BuiltInMessengerBridge::start(
            tmp.path().join("messenger-secrets"),
            MessengerBridgeConfig::for_cdp_url(tmp.path().to_path_buf(), cdp_url),
        )
        .await
        .unwrap();

        let http = reqwest::Client::new();
        let start_resp = http
            .post(format!("{}/sessions/fb_guard/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&json!({ "browser_bot_id": "bot-1" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(start_resp.status(), StatusCode::OK);

        // 1. Wrong-thread redirect MUST abort before typing/sending.
        let mismatch = http
            .post(format!("{}/sessions/fb_guard/send", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&json!({ "chat_id": "1000012345", "text": "Confidential" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::CONFLICT);
        let mismatch_json: Value = serde_json::from_slice(&mismatch.bytes().await.unwrap()).unwrap();
        assert_eq!(mismatch_json["code"], "thread_url_mismatch");
        assert!(
            behavior.lock().unwrap().inserted_texts.is_empty(),
            "must never type text when navigated URL mismatches target thread"
        );

        // 2. E2EE redirect to /messages/e2ee/t/{chat_id} succeeds, and empty composer after Enter skips fallback click.
        {
            let mut b = behavior.lock().unwrap();
            b.redirect_url = Some("https://www.facebook.com/messages/e2ee/t/1000012345/".to_owned());
            b.composer_has_text_after_enter = false;
            b.send_fallback_calls = 0;
        }
        let e2ee_ok = http
            .post(format!("{}/sessions/fb_guard/send", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&json!({ "chat_id": "1000012345", "text": "Hello E2EE" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(e2ee_ok.status(), StatusCode::OK);
        assert_eq!(behavior.lock().unwrap().inserted_texts, vec!["Hello E2EE"]);
        assert_eq!(
            behavior.lock().unwrap().send_fallback_calls,
            0,
            "fallback send click must be skipped when composer is empty after Enter"
        );

        // 3. When composer still has unsent text after Enter, fallback send click runs once.
        behavior.lock().unwrap().composer_has_text_after_enter = true;
        let fallback_ok = http
            .post(format!("{}/sessions/fb_guard/send", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&json!({ "chat_id": "1000012345", "text": "Needs fallback" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(fallback_ok.status(), StatusCode::OK);
        assert_eq!(behavior.lock().unwrap().send_fallback_calls, 1);

        bridge.shutdown();
        let _ = stop_cdp.send(true);
    }

    #[tokio::test]
    async fn start_session_explicit_empty_or_null_overrides_clear_stale_config() {
        let tmp = tempfile::tempdir().unwrap();
        let behavior = Arc::new(Mutex::new(MockCdpBehavior::default()));
        let (cdp_url, stop_cdp) = spawn_mock_cdp_server(Arc::clone(&behavior)).await;

        let bridge = BuiltInMessengerBridge::start(
            tmp.path().join("messenger-secrets"),
            MessengerBridgeConfig::for_cdp_url(tmp.path().to_path_buf(), cdp_url.clone()),
        )
        .await
        .unwrap();

        let http = reqwest::Client::new();
        // Seed session with explicit browser_bot_id and cdp_url.
        let r1 = http
            .post(format!("{}/sessions/fb_cfg/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "browser_bot_id": "bot-old",
                    "cdp_url": cdp_url,
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let j1: Value = serde_json::from_slice(&r1.bytes().await.unwrap()).unwrap();
        assert_eq!(j1["browser_bot_id"], "bot-old");

        // Omitting fields preserves cached values.
        let r2 = http
            .post(format!("{}/sessions/fb_cfg/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(b"{}".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let j2: Value = serde_json::from_slice(&r2.bytes().await.unwrap()).unwrap();
        assert_eq!(j2["browser_bot_id"], "bot-old");

        // Explicit null / empty string clears stale browser_bot_id & cdp_url instead of falling back.
        let r3 = http
            .post(format!("{}/sessions/fb_cfg/start", bridge.base_url()))
            .bearer_auth(bridge.bearer_token())
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "browser_bot_id": null,
                    "cdp_url": "",
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::OK);
        let j3: Value = serde_json::from_slice(&r3.bytes().await.unwrap()).unwrap();
        assert!(
            j3["browser_bot_id"].is_null(),
            "explicit null must clear stale browser_bot_id, got {j3}"
        );
        let persisted =
            load_persisted_session(&tmp.path().join("messenger-secrets"), "fb_cfg").unwrap();
        assert_eq!(persisted.browser_bot_id, None);
        assert_eq!(persisted.cdp_url, None);

        bridge.shutdown();
        let _ = stop_cdp.send(true);
    }
}
