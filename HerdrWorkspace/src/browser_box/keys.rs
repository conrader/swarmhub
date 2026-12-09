//! Persistent WebAuthn virtual passkeys and RFC 6238 TOTP 2FA keys for Browser Box.
//!
//! Credentials are stored per bot in `<data>/browser-keys/<bot>.json` (mode 0600, dir 0700)
//! on the workspace host, NEVER mounted into or readable by the box container, and removed when
//! the bot is deleted. `privateKey` and raw Base32 TOTP seeds never leave the Rust process
//! except `WebAuthn.addCredential` directly to Chrome's virtual authenticator over CDP.

use super::runtime::{self, Owner, Runtime};
use base64::Engine as _;
#[cfg(test)]
use futures_util::{SinkExt, StreamExt};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    io::Write as _,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};
#[cfg(test)]
use tokio_tungstenite::tungstenite::Message as WsMessage;

const DIR: &str = "browser-keys";
#[allow(dead_code)]
const CDP_BRIDGE: &str = include_str!("cdp_bridge.js");
const RECONNECT_DELAY: Duration = Duration::from_millis(750);
const TYPE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

static STORE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

fn store_lock(data: &Path, bot: &str) -> Arc<Mutex<()>> {
    let key = data.join(DIR).join(bot);
    STORE_LOCKS
        .lock()
        .unwrap()
        .entry(key)
        .or_default()
        .clone()
}

fn default_true() -> bool {
    true
}

fn default_digits() -> u32 {
    6
}

fn default_period() -> u64 {
    30
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// MARK: TOTP (RFC 6238) + Base32 (RFC 4648) + otpauth:// parser

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum TotpAlgorithm {
    #[default]
    Sha1,
    Sha256,
    Sha512,
}

impl TotpAlgorithm {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "" | "SHA1" | "SHA-1" => Ok(Self::Sha1),
            "SHA256" | "SHA-256" => Ok(Self::Sha256),
            "SHA512" | "SHA-512" => Ok(Self::Sha512),
            _ => Err("Unsupported TOTP algorithm (use SHA1, SHA256, or SHA512).".into()),
        }
    }

    fn hmac_algorithm(self) -> hmac::Algorithm {
        match self {
            Self::Sha1 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            Self::Sha256 => hmac::HMAC_SHA256,
            Self::Sha512 => hmac::HMAC_SHA512,
        }
    }
}

/// Decodes RFC 4648 Base32 (case-insensitive, spaces and hyphens ignored, optional trailing `=` padding).
pub(crate) fn base32_decode(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = input
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let unpadded = cleaned.trim_end_matches('=');
    if unpadded.contains('=') {
        return Err("Invalid Base32 secret padding.".into());
    }
    if unpadded.is_empty() {
        return Err("TOTP secret cannot be empty.".into());
    }
    if matches!(unpadded.len() % 8, 1 | 3 | 6) {
        return Err("Invalid Base32 secret length.".into());
    }
    let mut out = Vec::with_capacity((unpadded.len() * 5) / 8);
    let mut buffer: u32 = 0;
    let mut bits_left: u8 = 0;
    for byte in unpadded.bytes() {
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return Err("Invalid character in Base32 TOTP secret.".into()),
        };
        buffer = (buffer << 5) | u32::from(val);
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            out.push(((buffer >> bits_left) & 0xff) as u8);
        }
    }
    if out.is_empty() {
        return Err("TOTP secret cannot be empty.".into());
    }
    Ok(out)
}

pub(crate) fn normalize_base32(input: &str) -> Result<String, String> {
    let _ = base32_decode(input)?;
    let normalized: String = input
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-' && *c != '=')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    Ok(normalized)
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TotpDraft {
    pub issuer: String,
    pub account: String,
    pub secret: String,
    pub digits: u32,
    pub period: u64,
    pub algorithm: TotpAlgorithm,
}

impl std::fmt::Debug for TotpDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TotpDraft")
            .field("issuer", &self.issuer)
            .field("account", &self.account)
            .field("digits", &self.digits)
            .field("period", &self.period)
            .field("algorithm", &self.algorithm)
            .finish_non_exhaustive()
    }
}

pub(crate) fn validate_digits(digits: u32) -> Result<u32, String> {
    if matches!(digits, 6 | 8) {
        Ok(digits)
    } else {
        Err("TOTP digits must be 6 or 8.".into())
    }
}

pub(crate) fn validate_period(period: u64) -> Result<u64, String> {
    if (1..=300).contains(&period) {
        Ok(period)
    } else {
        Err("TOTP period must be between 1 and 300 seconds.".into())
    }
}

/// Parses an `otpauth://totp/...` URI into a validated `TotpDraft` without echoing any secret in errors.
pub(crate) fn parse_otpauth_totp(raw_uri: &str) -> Result<TotpDraft, String> {
    let url = reqwest::Url::parse(raw_uri.trim())
        .map_err(|_| "Could not parse the otpauth:// URI.".to_string())?;
    if !url.scheme().eq_ignore_ascii_case("otpauth") {
        return Err("URI must start with otpauth://totp/.".into());
    }
    match url.host_str().map(|h| h.to_ascii_lowercase()).as_deref() {
        Some("totp") => {}
        Some("hotp") => return Err("Only TOTP (time-based) 2FA URIs are supported, not HOTP.".into()),
        _ => return Err("URI must be an otpauth://totp/ link.".into()),
    }
    let raw_label = url.path().strip_prefix('/').unwrap_or(url.path());
    let decoded_label = percent_encoding::percent_decode_str(raw_label)
        .decode_utf8()
        .map_err(|_| "Invalid label encoding in otpauth:// URI.".to_string())?;
    let (label_issuer, label_account) = match decoded_label.split_once(':') {
        Some((iss, acc)) => (iss.trim().to_string(), acc.trim().to_string()),
        None => (String::new(), decoded_label.trim().to_string()),
    };

    let mut secret: Option<String> = None;
    let mut query_issuer: Option<String> = None;
    let mut digits = 6u32;
    let mut period = 30u64;
    let mut algorithm = TotpAlgorithm::Sha1;

    for (k, v) in url.query_pairs() {
        match k.to_ascii_lowercase().as_str() {
            "secret" => secret = Some(normalize_base32(&v)?),
            "issuer" => {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    query_issuer = Some(trimmed.to_string());
                }
            }
            "digits" => {
                let parsed: u32 = v
                    .trim()
                    .parse()
                    .map_err(|_| "Invalid TOTP digits parameter.".to_string())?;
                digits = validate_digits(parsed)?;
            }
            "period" => {
                let parsed: u64 = v
                    .trim()
                    .parse()
                    .map_err(|_| "Invalid TOTP period parameter.".to_string())?;
                period = validate_period(parsed)?;
            }
            "algorithm" => algorithm = TotpAlgorithm::parse(&v)?,
            _ => {}
        }
    }

    let secret = secret.ok_or_else(|| "otpauth:// URI is missing a secret.".to_string())?;
    let (issuer, account) = match (query_issuer, label_issuer.is_empty(), label_account.is_empty()) {
        (Some(qi), _, _) => (qi, label_account),
        (None, false, _) => (label_issuer, label_account),
        (None, true, false) => (label_account, String::new()),
        (None, true, true) => ("2FA".to_string(), String::new()),
    };
    if issuer.len() > 256 || account.len() > 256 {
        return Err("Issuer or account label is too long.".into());
    }
    Ok(TotpDraft {
        issuer,
        account,
        secret,
        digits,
        period,
        algorithm,
    })
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TotpCode {
    pub code: String,
    pub seconds_remaining: u64,
    pub period: u64,
    pub digits: u32,
}

/// Computes an RFC 6238 TOTP code at `unix_secs`.
pub(crate) fn totp_code_at(
    secret_b32: &str,
    digits: u32,
    period: u64,
    algorithm: TotpAlgorithm,
    unix_secs: u64,
) -> Result<TotpCode, String> {
    let digits = validate_digits(digits)?;
    let period = validate_period(period)?;
    let key_bytes = base32_decode(secret_b32)?;
    let counter = unix_secs / period;
    let key = hmac::Key::new(algorithm.hmac_algorithm(), &key_bytes);
    let tag = hmac::sign(&key, &counter.to_be_bytes());
    let hash = tag.as_ref();
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let bin = u32::from_be_bytes([
        hash[offset] & 0x7f,
        hash[offset + 1],
        hash[offset + 2],
        hash[offset + 3],
    ]);
    let modulo = 10u32.pow(digits);
    let otp = bin % modulo;
    let code = format!("{otp:0width$}", width = digits as usize);
    let seconds_remaining = period - (unix_secs % period);
    Ok(TotpCode {
        code,
        seconds_remaining,
        period,
        digits,
    })
}

pub(crate) fn totp_code_now(entry: &StoredTotp) -> Result<TotpCode, String> {
    totp_code_at(
        &entry.secret,
        entry.digits,
        entry.period,
        entry.algorithm,
        now_secs(),
    )
}

// MARK: Storage (`browser-keys/<bot>.json`)

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredPasskey {
    pub id: String,
    pub rp_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    pub private_key: String,
    #[serde(default = "default_true")]
    pub is_resident_key: bool,
    #[serde(default)]
    pub sign_count: u32,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at_ms: Option<i64>,
}

/// Never prints privateKey or userHandle.
impl std::fmt::Debug for StoredPasskey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredPasskey")
            .field("id", &self.id)
            .field("rp_id", &self.rp_id)
            .field("sign_count", &self.sign_count)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredTotp {
    pub id: String,
    pub issuer: String,
    pub account: String,
    pub secret: String,
    #[serde(default = "default_digits")]
    pub digits: u32,
    #[serde(default = "default_period")]
    pub period: u64,
    #[serde(default)]
    pub algorithm: TotpAlgorithm,
    pub created_at_ms: i64,
}

/// Never prints the TOTP secret.
impl std::fmt::Debug for StoredTotp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredTotp")
            .field("id", &self.id)
            .field("issuer", &self.issuer)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct BotKeysStore {
    pub passkeys: Vec<StoredPasskey>,
    pub totp: Vec<StoredTotp>,
}

/// Public API view of a passkey (never contains `privateKey`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PasskeyView {
    pub id: String,
    pub rp_id: String,
    pub user_name: Option<String>,
    pub sign_count: u32,
    pub created_at_ms: i64,
    pub last_used_at_ms: Option<i64>,
}

/// Public API view of a TOTP entry (never contains `secret`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TotpView {
    pub id: String,
    pub issuer: String,
    pub account: String,
    pub digits: u32,
    pub period: u64,
    pub created_at_ms: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeysView {
    pub passkeys: Vec<PasskeyView>,
    pub totp: Vec<TotpView>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TotpCodeView {
    pub id: String,
    pub issuer: String,
    pub account: String,
    pub code: String,
    pub seconds_remaining: u64,
    pub period: u64,
    pub digits: u32,
}

impl From<&StoredPasskey> for PasskeyView {
    fn from(p: &StoredPasskey) -> Self {
        Self {
            id: p.id.clone(),
            rp_id: p.rp_id.clone(),
            user_name: p.user_name.clone(),
            sign_count: p.sign_count,
            created_at_ms: p.created_at_ms,
            last_used_at_ms: p.last_used_at_ms,
        }
    }
}

impl From<&StoredTotp> for TotpView {
    fn from(t: &StoredTotp) -> Self {
        Self {
            id: t.id.clone(),
            issuer: t.issuer.clone(),
            account: t.account.clone(),
            digits: t.digits,
            period: t.period,
            created_at_ms: t.created_at_ms,
        }
    }
}

pub(crate) fn file_path(data: &Path, bot: &str) -> Result<PathBuf, String> {
    runtime::valid_bot(bot)?;
    Ok(data.join(DIR).join(format!("{bot}.json")))
}

pub(crate) fn load(data: &Path, bot: &str) -> BotKeysStore {
    let Ok(path) = file_path(data, bot) else {
        return BotKeysStore::default();
    };
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_atomic(data: &Path, bot: &str, store: &BotKeysStore) -> io::Result<()> {
    let path = file_path(data, bot).map_err(io::Error::other)?;
    let dir = data.join(DIR);
    match fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let bytes = serde_json::to_vec_pretty(store).map_err(io::Error::other)?;
    // NamedTempFile is created with mode 0600; persisting keeps 0600 atomically.
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn update_store<R>(
    data: &Path,
    bot: &str,
    update: impl FnOnce(&mut BotKeysStore) -> Result<(bool, R), String>,
) -> Result<R, String> {
    runtime::valid_bot(bot)?;
    let lock = store_lock(data, bot);
    let _guard = lock.lock().unwrap();
    let mut store = load(data, bot);
    let (changed, result) = update(&mut store)?;
    if changed {
        write_atomic(data, bot, &store).map_err(|e| format!("Could not save browser keys: {e}"))?;
    }
    Ok(result)
}

pub(crate) fn list_views(data: &Path, bot: &str) -> Result<KeysView, String> {
    runtime::valid_bot(bot)?;
    let store = load(data, bot);
    Ok(KeysView {
        passkeys: store.passkeys.iter().map(PasskeyView::from).collect(),
        totp: store.totp.iter().map(TotpView::from).collect(),
    })
}

/// Inserts or updates a passkey from CDP. Returns `true` if a new passkey was added.
pub(crate) fn upsert_passkey(
    data: &Path,
    bot: &str,
    passkey: StoredPasskey,
) -> Result<bool, String> {
    if passkey.id.is_empty() || passkey.rp_id.is_empty() || passkey.private_key.is_empty() {
        return Err("Passkey credential is missing required fields.".into());
    }
    update_store(data, bot, |store| {
        if let Some(existing) = store.passkeys.iter_mut().find(|p| p.id == passkey.id) {
            let mut changed = false;
            if existing.sign_count < passkey.sign_count {
                existing.sign_count = passkey.sign_count;
                changed = true;
            }
            if existing.user_name.is_none() && passkey.user_name.is_some() {
                existing.user_name = passkey.user_name;
                changed = true;
            }
            return Ok((changed, false));
        }
        store.passkeys.push(passkey);
        Ok((true, true))
    })
}

pub(crate) fn record_passkey_assertion(
    data: &Path,
    bot: &str,
    credential_id: &str,
    sign_count: Option<u32>,
) -> Result<bool, String> {
    update_store(data, bot, |store| {
        let Some(existing) = store
            .passkeys
            .iter_mut()
            .find(|p| credential_ids_match(&p.id, credential_id))
        else {
            return Ok((false, false));
        };
        if let Some(count) = sign_count {
            existing.sign_count = existing.sign_count.max(count);
        } else {
            existing.sign_count = existing.sign_count.saturating_add(1);
        }
        existing.last_used_at_ms = Some(now_ms());
        Ok((true, true))
    })
}

fn decode_any_base64(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed))
        .ok()
}

fn credential_ids_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (decode_any_base64(a), decode_any_base64(b)) {
        (Some(da), Some(db)) => da == db,
        _ => false,
    }
}

/// Deletes a persisted passkey matching `cred_id` (literal or base64/base64url byte-equal).
/// Returns the stored `id` if found and removed.
pub(crate) fn delete_passkey(
    data: &Path,
    bot: &str,
    cred_id: &str,
) -> Result<Option<String>, String> {
    update_store(data, bot, |store| {
        let Some(pos) = store
            .passkeys
            .iter()
            .position(|p| credential_ids_match(&p.id, cred_id))
        else {
            return Ok((false, None));
        };
        let removed = store.passkeys.remove(pos);
        Ok((true, Some(removed.id)))
    })
}

fn random_id() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Could not generate an ID for the TOTP entry.".to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub(crate) fn add_totp(data: &Path, bot: &str, draft: TotpDraft) -> Result<TotpView, String> {
    let secret = normalize_base32(&draft.secret)?;
    let digits = validate_digits(draft.digits)?;
    let period = validate_period(draft.period)?;
    let issuer = draft.issuer.trim().to_string();
    let account = draft.account.trim().to_string();
    if issuer.is_empty() && account.is_empty() {
        return Err("Provide an issuer or account label for the 2FA key.".into());
    }
    if issuer.len() > 256 || account.len() > 256 {
        return Err("Issuer or account label is too long.".into());
    }
    let id = random_id()?;
    let entry = StoredTotp {
        id,
        issuer: if issuer.is_empty() {
            account.clone()
        } else {
            issuer
        },
        account,
        secret,
        digits,
        period,
        algorithm: draft.algorithm,
        created_at_ms: now_ms(),
    };
    let view = TotpView::from(&entry);
    update_store(data, bot, |store| {
        store.totp.push(entry);
        Ok((true, ()))
    })?;
    Ok(view)
}

pub(crate) fn delete_totp(data: &Path, bot: &str, totp_id: &str) -> Result<bool, String> {
    update_store(data, bot, |store| {
        let before = store.totp.len();
        store.totp.retain(|t| t.id != totp_id);
        Ok((store.totp.len() != before, store.totp.len() != before))
    })
}

pub(crate) fn get_totp_code(
    data: &Path,
    bot: &str,
    totp_id: &str,
) -> Result<Option<TotpCodeView>, String> {
    runtime::valid_bot(bot)?;
    let store = load(data, bot);
    let Some(entry) = store.totp.iter().find(|t| t.id == totp_id) else {
        return Ok(None);
    };
    let code = totp_code_now(entry)?;
    Ok(Some(TotpCodeView {
        id: entry.id.clone(),
        issuer: entry.issuer.clone(),
        account: entry.account.clone(),
        code: code.code,
        seconds_remaining: code.seconds_remaining,
        period: code.period,
        digits: code.digits,
    }))
}

pub(crate) enum TotpLookup {
    NoneConfigured,
    Single(TotpCodeView),
    Multiple(Vec<TotpView>),
    NotFound(Vec<TotpView>),
}

/// Safe MCP lookup for the holder bot: returns a current time-limited code without ever exposing raw seeds.
pub(crate) fn lookup_totp_code_for_bot(
    data: &Path,
    bot: &str,
    issuer_or_id: Option<&str>,
) -> Result<TotpLookup, String> {
    runtime::valid_bot(bot)?;
    let store = load(data, bot);
    if store.totp.is_empty() {
        return Ok(TotpLookup::NoneConfigured);
    }
    let query = issuer_or_id.map(str::trim).unwrap_or("");
    let matched: Vec<&StoredTotp> = if query.is_empty() {
        store.totp.iter().collect()
    } else {
        let q = query.to_ascii_lowercase();
        let exact: Vec<&StoredTotp> = store
            .totp
            .iter()
            .filter(|t| {
                t.id.eq_ignore_ascii_case(&q)
                    || t.issuer.eq_ignore_ascii_case(&q)
                    || t.account.eq_ignore_ascii_case(&q)
            })
            .collect();
        if !exact.is_empty() {
            exact
        } else {
            store
                .totp
                .iter()
                .filter(|t| {
                    t.issuer.to_ascii_lowercase().contains(&q)
                        || t.account.to_ascii_lowercase().contains(&q)
                })
                .collect()
        }
    };
    if matched.is_empty() {
        return Ok(TotpLookup::NotFound(
            store.totp.iter().map(TotpView::from).collect(),
        ));
    }
    if matched.len() > 1 {
        return Ok(TotpLookup::Multiple(
            matched.into_iter().map(TotpView::from).collect(),
        ));
    }
    let entry = matched[0];
    let code = totp_code_now(entry)?;
    Ok(TotpLookup::Single(TotpCodeView {
        id: entry.id.clone(),
        issuer: entry.issuer.clone(),
        account: entry.account.clone(),
        code: code.code,
        seconds_remaining: code.seconds_remaining,
        period: code.period,
        digits: code.digits,
    }))
}

/// All raw secret strings (`privateKey` and TOTP Base32 `secret`) for `secrets::redact` defense-in-depth.
pub(crate) fn sensitive_strings(data: &Path, bot: &str) -> Vec<String> {
    let store = load(data, bot);
    let mut out = Vec::new();
    for p in store.passkeys {
        if p.private_key.chars().count() >= 8 {
            out.push(p.private_key);
        }
    }
    for t in store.totp {
        if t.secret.chars().count() >= 8 {
            out.push(t.secret);
        }
    }
    out
}

pub(crate) fn forget(data: &Path, bot: &str) {
    if let Ok(path) = file_path(data, bot) {
        let lock = store_lock(data, bot);
        let _guard = lock.lock().unwrap();
        let _ = fs::remove_file(path);
    }
}

// MARK: WebAuthn CDP Coordinator (pure state machine)

#[derive(Debug, Clone)]
struct PageSession {
    #[allow(dead_code)]
    target_id: String,
    authenticator_id: Option<String>,
    tried_without_ctap2_version: bool,
}

enum PendingRequest {
    AddVirtualAuth { session_id: String },
    TypeTotp(oneshot::Sender<Result<(), String>>),
    ProbeFocus { batch_id: u64, session_id: String },
}

struct FocusProbeBatch {
    code: String,
    reply: oneshot::Sender<Result<(), String>>,
    remaining: usize,
    candidates: Vec<(String, bool, bool)>, // (session_id, visible, focused)
    fallback: String,
}

pub(crate) enum CoordinatorCmd {
    RemovePasskey {
        credential_id: String,
    },
    TypeTotp {
        code: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

pub(crate) struct WebAuthnCoordinator {
    data: PathBuf,
    bot: String,
    next_id: u64,
    next_batch: u64,
    sessions: HashMap<String, PageSession>,
    session_order: Vec<String>,
    pending: HashMap<u64, PendingRequest>,
    probes: HashMap<u64, FocusProbeBatch>,
    known_replayed: HashMap<String, HashSet<String>>, // session_id -> set of credentialIds already added
}

impl WebAuthnCoordinator {
    pub(crate) fn new(data: PathBuf, bot: String) -> Self {
        Self {
            data,
            bot,
            next_id: 1,
            next_batch: 1,
            sessions: HashMap::new(),
            session_order: Vec::new(),
            pending: HashMap::new(),
            probes: HashMap::new(),
            known_replayed: HashMap::new(),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send_cmd(&mut self, session_id: Option<&str>, method: &str, params: Value) -> (u64, Value) {
        let id = self.alloc_id();
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = json!(sid);
        }
        (id, msg)
    }

    /// Initial CDP commands sent right after connecting to Chrome's browser-level WebSocket.
    pub(crate) fn on_connected(&mut self) -> Vec<Value> {
        let (_, msg) = self.send_cmd(
            None,
            "Target.setAutoAttach",
            json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": false,
                "flatten": true,
                "filter": [{"type": "page", "exclude": false}]
            }),
        );
        vec![msg]
    }

    fn add_virtual_auth_params(include_ctap2_version: bool) -> Value {
        let mut options = json!({
            "protocol": "ctap2",
            "transport": "internal",
            "hasResidentKey": true,
            "hasUserVerification": true,
            "isUserVerified": true,
            "automaticPresenceSimulation": true
        });
        if include_ctap2_version {
            options["ctap2Version"] = json!("ctap2_1");
        }
        json!({ "options": options })
    }

    fn add_credential_msg(
        &mut self,
        session_id: &str,
        authenticator_id: &str,
        cred: &StoredPasskey,
    ) -> Value {
        let mut credential = json!({
            "credentialId": cred.id,
            "isResidentCredential": cred.is_resident_key,
            "rpId": cred.rp_id,
            "privateKey": cred.private_key,
            "signCount": cred.sign_count
        });
        if let Some(uh) = cred.user_handle.as_deref().filter(|s| !s.is_empty()) {
            credential["userHandle"] = json!(uh);
        }
        self.known_replayed
            .entry(session_id.to_string())
            .or_default()
            .insert(cred.id.clone());
        let (_, msg) = self.send_cmd(
            Some(session_id),
            "WebAuthn.addCredential",
            json!({
                "authenticatorId": authenticator_id,
                "credential": credential
            }),
        );
        msg
    }

    pub(crate) fn on_cdp_message(&mut self, msg: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        // Response to one of our commands?
        if msg.get("method").is_none()
            && let Some(id) = msg.get("id").and_then(Value::as_u64)
            && let Some(req) = self.pending.remove(&id)
        {
            match req {
                PendingRequest::AddVirtualAuth { session_id } => {
                    if let Some(err) = msg.get("error") {
                        let retry = self
                            .sessions
                            .get_mut(&session_id)
                            .is_some_and(|s| !s.tried_without_ctap2_version);
                        if retry {
                            if let Some(s) = self.sessions.get_mut(&session_id) {
                                s.tried_without_ctap2_version = true;
                            }
                            let (rid, rmsg) = self.send_cmd(
                                Some(&session_id),
                                "WebAuthn.addVirtualAuthenticator",
                                Self::add_virtual_auth_params(false),
                            );
                            self.pending
                                .insert(rid, PendingRequest::AddVirtualAuth { session_id });
                            out.push(rmsg);
                        } else {
                            eprintln!(
                                "Browser Box WebAuthn addVirtualAuthenticator error for {}: {}",
                                self.bot,
                                err["message"].as_str().unwrap_or("unknown")
                            );
                        }
                        return out;
                    }
                    if let Some(auth_id) = msg
                        .pointer("/result/authenticatorId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        && let Some(s) = self.sessions.get_mut(&session_id)
                    {
                        s.authenticator_id = Some(auth_id.clone());
                        let persisted = load(&self.data, &self.bot).passkeys;
                        for cred in &persisted {
                            out.push(self.add_credential_msg(&session_id, &auth_id, cred));
                        }
                    }
                }
                PendingRequest::TypeTotp(reply) => {
                    if let Some(err) = msg.get("error") {
                        let text = err["message"]
                            .as_str()
                            .unwrap_or("Could not type 2FA code into Browser Box.")
                            .to_string();
                        let _ = reply.send(Err(text));
                    } else {
                        let _ = reply.send(Ok(()));
                    }
                }
                PendingRequest::ProbeFocus {
                    batch_id,
                    session_id,
                } => {
                    let val = msg.pointer("/result/result/value");
                    let visible = val
                        .and_then(|v| v.get("visible"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let focused = val
                        .and_then(|v| v.get("focused"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if let Some(mut batch) = self.probes.remove(&batch_id) {
                        batch.candidates.push((session_id, visible, focused));
                        batch.remaining = batch.remaining.saturating_sub(1);
                        if batch.remaining == 0 {
                            self.finalize_focus_probe_batch(batch, &mut out);
                        } else {
                            self.probes.insert(batch_id, batch);
                        }
                    }
                }
            }
            return out;
        }

        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return out;
        };
        let params = msg.get("params").unwrap_or(&Value::Null);
        let session_id = msg.get("sessionId").and_then(Value::as_str);

        match method {
            "Target.attachedToTarget" => {
                let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
                    return out;
                };
                let target_info = &params["targetInfo"];
                let is_page = target_info["type"].as_str() == Some("page");
                let url = target_info["url"].as_str().unwrap_or("");
                if !is_page || url.starts_with("devtools://") {
                    return out;
                }
                let target_id = target_info["targetId"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                self.sessions.insert(
                    sid.to_string(),
                    PageSession {
                        target_id,
                        authenticator_id: None,
                        tried_without_ctap2_version: false,
                    },
                );
                self.session_order.retain(|s| s != sid);
                self.session_order.push(sid.to_string());
                let (_, enable_msg) =
                    self.send_cmd(Some(sid), "WebAuthn.enable", json!({ "enableUI": false }));
                out.push(enable_msg);
                let (add_id, add_msg) = self.send_cmd(
                    Some(sid),
                    "WebAuthn.addVirtualAuthenticator",
                    Self::add_virtual_auth_params(true),
                );
                self.pending.insert(
                    add_id,
                    PendingRequest::AddVirtualAuth {
                        session_id: sid.to_string(),
                    },
                );
                out.push(add_msg);
            }
            "Target.detachedFromTarget" => {
                if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                    self.sessions.remove(sid);
                    self.session_order.retain(|s| s != sid);
                    self.known_replayed.remove(sid);
                    let mut affected_batches = Vec::new();
                    self.pending.retain(|_, req| {
                        if let PendingRequest::ProbeFocus {
                            batch_id,
                            session_id,
                        } = req
                            && session_id == sid
                        {
                            affected_batches.push(*batch_id);
                            return false;
                        }
                        true
                    });
                    for batch_id in affected_batches {
                        if let Some(mut batch) = self.probes.remove(&batch_id) {
                            batch.remaining = batch.remaining.saturating_sub(1);
                            if batch.remaining == 0 {
                                self.finalize_focus_probe_batch(batch, &mut out);
                            } else {
                                self.probes.insert(batch_id, batch);
                            }
                        }
                    }
                }
            }
            "WebAuthn.credentialAdded" => {
                let cred = &params["credential"];
                let Some(cred_id) = cred["credentialId"].as_str() else {
                    return out;
                };
                if let Some(sid) = session_id
                    && self
                        .known_replayed
                        .get(sid)
                        .is_some_and(|set| set.contains(cred_id))
                {
                    return out;
                }
                let Some(rp_id) = cred["rpId"].as_str() else {
                    return out;
                };
                let Some(private_key) = cred["privateKey"].as_str() else {
                    return out;
                };
                let stored = StoredPasskey {
                    id: cred_id.to_string(),
                    rp_id: rp_id.to_string(),
                    user_handle: cred["userHandle"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    user_name: cred["userName"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    private_key: private_key.to_string(),
                    is_resident_key: cred["isResidentCredential"].as_bool().unwrap_or(true),
                    sign_count: cred["signCount"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(0),
                    created_at_ms: now_ms(),
                    last_used_at_ms: None,
                };
                match upsert_passkey(&self.data, &self.bot, stored.clone()) {
                    Ok(true) => {
                        // Sync the newly generated passkey to any other already-open tabs.
                        let targets: Vec<(String, String)> = self
                            .sessions
                            .iter()
                            .filter_map(|(sid, s)| {
                                if Some(sid.as_str()) == session_id {
                                    return None;
                                }
                                s.authenticator_id
                                    .as_ref()
                                    .map(|aid| (sid.clone(), aid.clone()))
                            })
                            .collect();
                        for (other_sid, other_auth) in targets {
                            out.push(self.add_credential_msg(&other_sid, &other_auth, &stored));
                        }
                    }
                    Ok(false) => {}
                    Err(why) => eprintln!("Browser Box WebAuthn save error: {why}"),
                }
            }
            "WebAuthn.credentialAsserted" => {
                let cred = &params["credential"];
                if let Some(cred_id) = cred["credentialId"].as_str() {
                    let sign_count = cred["signCount"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok());
                    if let Err(why) =
                        record_passkey_assertion(&self.data, &self.bot, cred_id, sign_count)
                    {
                        eprintln!("Browser Box WebAuthn assertion update error: {why}");
                    }
                }
            }
            _ => {}
        }
        out
    }

    pub(crate) fn on_command(&mut self, cmd: CoordinatorCmd) -> Vec<Value> {
        let mut out = Vec::new();
        match cmd {
            CoordinatorCmd::RemovePasskey { credential_id } => {
                let targets: Vec<(String, String)> = self
                    .sessions
                    .iter()
                    .filter_map(|(sid, s)| {
                        s.authenticator_id
                            .as_ref()
                            .map(|aid| (sid.clone(), aid.clone()))
                    })
                    .collect();
                for (sid, auth_id) in targets {
                    if let Some(set) = self.known_replayed.get_mut(&sid) {
                        set.remove(&credential_id);
                    }
                    let (_, msg) = self.send_cmd(
                        Some(&sid),
                        "WebAuthn.removeCredential",
                        json!({
                            "authenticatorId": auth_id,
                            "credentialId": credential_id
                        }),
                    );
                    out.push(msg);
                }
            }
            CoordinatorCmd::TypeTotp { code, reply } => {
                let active: Vec<String> = self
                    .session_order
                    .iter()
                    .filter(|sid| self.sessions.contains_key(*sid))
                    .cloned()
                    .collect();
                if active.is_empty() {
                    let _ = reply.send(Err(
                        "No browser tab is currently open in the Browser Box.".into(),
                    ));
                    return out;
                }
                if active.len() == 1 {
                    let sid = &active[0];
                    let (id, msg) = self.send_cmd(
                        Some(sid),
                        "Input.insertText",
                        json!({ "text": code }),
                    );
                    self.pending.insert(id, PendingRequest::TypeTotp(reply));
                    out.push(msg);
                    return out;
                }
                let batch_id = self.next_batch;
                self.next_batch += 1;
                let fallback = active.last().cloned().unwrap_or_default();
                let remaining = active.len();
                self.probes.insert(
                    batch_id,
                    FocusProbeBatch {
                        code,
                        reply,
                        remaining,
                        candidates: Vec::with_capacity(remaining),
                        fallback,
                    },
                );
                for sid in active {
                    let (id, msg) = self.send_cmd(
                        Some(&sid),
                        "Runtime.evaluate",
                        json!({
                            "expression": "({visible: document.visibilityState === 'visible', focused: typeof document.hasFocus === 'function' ? document.hasFocus() : false})",
                            "returnByValue": true
                        }),
                    );
                    self.pending.insert(
                        id,
                        PendingRequest::ProbeFocus {
                            batch_id,
                            session_id: sid,
                        },
                    );
                    out.push(msg);
                }
            }
        }
        out
    }

    fn finalize_focus_probe_batch(&mut self, batch: FocusProbeBatch, out: &mut Vec<Value>) {
        let chosen = batch
            .candidates
            .iter()
            .find(|(sid, vis, foc)| *vis && *foc && self.sessions.contains_key(sid))
            .or_else(|| {
                batch
                    .candidates
                    .iter()
                    .find(|(sid, vis, _)| *vis && self.sessions.contains_key(sid))
            })
            .map(|(sid, _, _)| sid.clone())
            .or_else(|| {
                self.sessions
                    .contains_key(&batch.fallback)
                    .then_some(batch.fallback)
            })
            .or_else(|| {
                batch
                    .candidates
                    .iter()
                    .map(|(sid, _, _)| sid)
                    .find(|sid| self.sessions.contains_key(*sid))
                    .cloned()
            })
            .or_else(|| {
                self.session_order
                    .iter()
                    .rev()
                    .find(|sid| self.sessions.contains_key(*sid))
                    .cloned()
            });
        let Some(chosen) = chosen else {
            let _ = batch
                .reply
                .send(Err("No browser tab is currently open in the Browser Box.".into()));
            return;
        };
        let (tid, tmsg) = self.send_cmd(
            Some(&chosen),
            "Input.insertText",
            json!({ "text": batch.code }),
        );
        self.pending
            .insert(tid, PendingRequest::TypeTotp(batch.reply));
        out.push(tmsg);
    }

    fn fail_pending(&mut self, reason: &str) {
        for (_, req) in self.pending.drain() {
            if let PendingRequest::TypeTotp(reply) = req {
                let _ = reply.send(Err(reason.to_string()));
            }
        }
        for (_, batch) in self.probes.drain() {
            let _ = batch.reply.send(Err(reason.to_string()));
        }
    }
}

// MARK: CDP Transport & Supervisor

pub(crate) struct CdpStream {
    pub tx: mpsc::UnboundedSender<Value>,
    pub rx: mpsc::UnboundedReceiver<Value>,
    pub _guard: Box<dyn Send + Sync>,
}

pub(crate) type CdpConnect = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CdpStream, String>> + Send>>
        + Send
        + Sync,
>;

struct ChildGuard(Option<super::runtime::RuntimeChild>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut runtime_child) = self.0.take() {
            let _ = runtime_child.child.start_kill();
        }
    }
}

/// Connects to Chrome's CDP inside a running Browser Box container via `docker exec -i <box> node -e <CDP_BRIDGE>`.
#[allow(dead_code)]
async fn connect_via_docker(runtime: &Runtime, box_name: &str) -> Result<CdpStream, String> {
    let mut runtime_child = runtime
        .spawn(vec![
            "exec".into(),
            "-i".into(),
            box_name.into(),
            "node".into(),
            "--no-warnings".into(),
            "-e".into(),
            CDP_BRIDGE.into(),
        ])
        .await
        .map_err(|e| format!("spawn CDP bridge: {e}"))?;
    let mut stdin = runtime_child
        .child
        .stdin
        .take()
        .ok_or_else(|| "CDP bridge has no stdin".to_string())?;
    let stdout = runtime_child
        .child
        .stdout
        .take()
        .ok_or_else(|| "CDP bridge has no stdout".to_string())?;

    let mut lines = BufReader::new(stdout).lines();
    let ready = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .map_err(|_| "CDP bridge timed out waiting for Chrome.".to_string())?
        .map_err(|e| format!("CDP bridge read error: {e}"))?;
    let Some(first) = ready else {
        return Err("CDP bridge closed before Chrome answered.".into());
    };
    let parsed: Value =
        serde_json::from_str(&first).map_err(|e| format!("CDP bridge bad greeting: {e}"))?;
    if parsed.get("__bridge").and_then(Value::as_str) != Some("ready") {
        return Err("CDP bridge failed to connect to Chrome.".into());
    }

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Value>();

    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let Ok(mut bytes) = serde_json::to_vec(&msg) else {
                continue;
            };
            bytes.push(b'\n');
            if stdin.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(val) = serde_json::from_str::<Value>(&line)
                && in_tx.send(val).is_err()
            {
                break;
            }
        }
    });

    Ok(CdpStream {
        tx: out_tx,
        rx: in_rx,
        _guard: Box::new(ChildGuard(Some(runtime_child))),
    })
}

/// Connects directly over WebSocket to an HTTP CDP endpoint (e.g. `http://127.0.0.1:9222`), used by tests.
#[cfg(test)]
pub(crate) async fn connect_via_websocket(cdp_http_base: &str) -> Result<CdpStream, String> {
    let version_url = format!("{}/json/version", cdp_http_base.trim_end_matches('/'));
    let resp = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?
        .get(&version_url)
        .send()
        .await
        .map_err(|e| format!("CDP version fetch failed: {e}"))?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("CDP version read failed: {e}"))?;
    let version: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("CDP version parse failed: {e}"))?;
    let ws_url = version["webSocketDebuggerUrl"]
        .as_str()
        .ok_or_else(|| "CDP /json/version missing webSocketDebuggerUrl".to_string())?;
    let (ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| format!("CDP WebSocket connect failed: {e}"))?;
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Value>();
    let task_out = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let Ok(text) = serde_json::to_string(&msg) else {
                continue;
            };
            if sink.send(WsMessage::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    let task_in = tokio::spawn(async move {
        while let Some(Ok(frame)) = stream.next().await {
            if let WsMessage::Text(text) = frame
                && let Ok(val) = serde_json::from_str::<Value>(text.as_ref())
                && in_tx.send(val).is_err()
            {
                break;
            }
        }
    });
    struct WsGuard(tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>);
    impl Drop for WsGuard {
        fn drop(&mut self) {
            self.0.abort();
            self.1.abort();
        }
    }
    Ok(CdpStream {
        tx: out_tx,
        rx: in_rx,
        _guard: Box::new(WsGuard(task_out, task_in)),
    })
}

pub(crate) struct AuthenticatorHandle {
    cmd_tx: mpsc::UnboundedSender<CoordinatorCmd>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl AuthenticatorHandle {
    pub(crate) fn remove_passkey(&self, credential_id: String) {
        let _ = self
            .cmd_tx
            .send(CoordinatorCmd::RemovePasskey { credential_id });
    }

    pub(crate) fn request_type_totp(
        &self,
        code: String,
    ) -> Result<oneshot::Receiver<Result<(), String>>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::TypeTotp { code, reply: tx })
            .map_err(|_| "Browser Box Chrome CDP session is not connected.".to_string())?;
        Ok(rx)
    }

    #[cfg(test)]
    pub(crate) async fn type_totp(&self, code: String) -> Result<(), String> {
        let rx = self.request_type_totp(code)?;
        await_type_totp(rx).await
    }
}

pub(crate) async fn await_type_totp(
    rx: oneshot::Receiver<Result<(), String>>,
) -> Result<(), String> {
    tokio::time::timeout(TYPE_PROBE_TIMEOUT + Duration::from_secs(3), rx)
        .await
        .map_err(|_| "Timed out typing 2FA code into Browser Box.".to_string())?
        .map_err(|_| "Browser Box Chrome CDP session disconnected.".to_string())?
}

impl Drop for AuthenticatorHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

#[allow(dead_code)]
pub(crate) fn spawn_docker_authenticator(
    data: PathBuf,
    bot: String,
    runtime: Runtime,
    owner: &Owner,
) -> AuthenticatorHandle {
    let box_name = owner.box_name();
    let connector: CdpConnect = Arc::new(move || {
        let runtime = runtime.clone();
        let box_name = box_name.clone();
        Box::pin(async move { connect_via_docker(&runtime, &box_name).await })
    });
    spawn_authenticator(data, bot, connector)
}

pub(crate) fn spawn_authenticator(
    data: PathBuf,
    bot: String,
    connector: CdpConnect,
) -> AuthenticatorHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<CoordinatorCmd>();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            let stream = tokio::select! {
                _ = &mut stop_rx => return,
                res = connector() => match res {
                    Ok(s) => s,
                    Err(_) => {
                        tokio::select! {
                            _ = &mut stop_rx => return,
                            _ = tokio::time::sleep(RECONNECT_DELAY) => continue,
                        }
                    }
                }
            };
            let CdpStream {
                tx,
                mut rx,
                _guard,
            } = stream;
            let mut coord = WebAuthnCoordinator::new(data.clone(), bot.clone());
            for msg in coord.on_connected() {
                if tx.send(msg).is_err() {
                    break;
                }
            }
            loop {
                tokio::select! {
                    _ = &mut stop_rx => {
                        coord.fail_pending("Browser Box stopped.");
                        return;
                    }
                    msg = rx.recv() => {
                        let Some(msg) = msg else {
                            coord.fail_pending("Browser Box Chrome connection closed.");
                            break;
                        };
                        for out in coord.on_cdp_message(&msg) {
                            if tx.send(out).is_err() {
                                break;
                            }
                        }
                    }
                    cmd = cmd_rx.recv() => {
                        let Some(cmd) = cmd else {
                            coord.fail_pending("Browser Box stopped.");
                            return;
                        };
                        for out in coord.on_command(cmd) {
                            if tx.send(out).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
            // Chrome may have restarted inside the box; wait briefly and reconnect.
            tokio::select! {
                _ = &mut stop_rx => return,
                _ = tokio::time::sleep(RECONNECT_DELAY) => {}
            }
        }
    });

    AuthenticatorHandle {
        cmd_tx,
        shutdown: Some(stop_tx),
    }
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
