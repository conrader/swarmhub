//! Persistent WebAuthn virtual passkeys and RFC 6238 TOTP 2FA keys for Browser Box.
//!
//! Credentials are stored per bot in `<data>/browser-keys/<bot>.json` (mode 0600, dir 0700)
//! on the workspace host, encrypted at rest with AES-256-GCM (random 96-bit nonce per write,
//! AAD bound to `swarmhub-browser-keys:v1:<bot>`), NEVER mounted into or readable by the box
//! container, and removed when the bot is deleted. `privateKey` and raw Base32 TOTP seeds never
//! leave the Rust process except `WebAuthn.addCredential` directly to Chrome's virtual
//! authenticator over CDP.

use super::runtime::{self, Owner, Runtime};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use ring::{
    aead, hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    fs::OpenOptions,
    io,
    io::{Read as _, Write as _},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot, watch},
};
use tokio_tungstenite::tungstenite::Message as WsMessage;

const DIR: &str = "browser-keys";
const MASTER_KEY_FILE: &str = ".master.key";
const ENVELOPE_VERSION: u8 = 1;
const ENVELOPE_ALG: &str = "aes-256-gcm";
const KEY_DERIVATION_DOMAIN: &[u8] = b"swarmhub-browser-keys-v1";
const AAD_PREFIX: &str = "swarmhub-browser-keys:v1:";
const KEY_FILE_HINT: &str = "Browser keys master key file must be a private 0600 regular file with 64 hex characters.";
#[allow(dead_code)]
const CDP_BRIDGE: &str = include_str!("cdp_bridge.js");
const RECONNECT_DELAY: Duration = Duration::from_millis(750);
const TYPE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const IPHONE_CEREMONY_DEFAULT_TTL_SECS: u64 = 120;
pub(crate) const IPHONE_CEREMONY_MIN_TTL_SECS: u64 = 10;
pub(crate) const IPHONE_CEREMONY_MAX_TTL_SECS: u64 = 300;
const WEBAUTHN_PROXY_EXT_PATH: &str = "/opt/swarmhub/webauthn-proxy-ext";
const WEBAUTHN_PROXY_BINDING: &str = "__swarmhubWebAuthnEvent";
const IPHONE_OP_TIMEOUT: Duration = Duration::from_secs(10);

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

fn master_key_lock(data: &Path) -> Arc<Mutex<()>> {
    let key = data.join(DIR).join(MASTER_KEY_FILE);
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

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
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

#[derive(Serialize, Deserialize, Debug, Clone)]
struct EncryptedEnvelope {
    v: u8,
    alg: String,
    nonce: String,
    ct: String,
}

fn ensure_keys_dir(data: &Path) -> io::Result<PathBuf> {
    let dir = data.join(DIR);
    match fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    Ok(dir)
}

fn read_hex_key_file(path: &Path) -> Result<[u8; 32], String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| "Could not read browser keys master key file.".to_string())?;
    let metadata = file
        .metadata()
        .map_err(|_| "Could not inspect browser keys master key file.".to_string())?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(KEY_FILE_HINT.into());
    }
    let mut input = String::new();
    file.take(67)
        .read_to_string(&mut input)
        .map_err(|_| KEY_FILE_HINT.to_string())?;
    if input.len() > 66 {
        return Err(KEY_FILE_HINT.into());
    }
    let input = input.trim_end_matches(['\r', '\n']);
    if input.len() != 64 || !input.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(KEY_FILE_HINT.into());
    }
    let mut raw = [0u8; 32];
    for (i, byte) in raw.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&input[i * 2..i * 2 + 2], 16)
            .map_err(|_| KEY_FILE_HINT.to_string())?;
    }
    Ok(raw)
}

fn derive_subkey(master: &[u8; 32]) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, master);
    let tag = hmac::sign(&key, KEY_DERIVATION_DOMAIN);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

fn master_key_path(data: &Path) -> PathBuf {
    data.join(DIR).join(MASTER_KEY_FILE)
}

fn configured_vault_key_file() -> Option<PathBuf> {
    std::env::var_os(crate::vault::KEY_FILE)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

/// Resolves the 32-byte AES-256-GCM encryption key for `<data>/browser-keys/`.
/// Prefers `SWARMHUB_VAULT_KEY_FILE` (or explicit override) when configured; otherwise uses
/// `<data>/browser-keys/.master.key` (mode 0600 in 0700 dir). Never touches macOS Keychain.
fn resolve_encryption_key(
    data: &Path,
    vault_key_override: Option<&Path>,
    create_if_missing: bool,
) -> Result<aead::LessSafeKey, String> {
    let env_key;
    let vault_path = match vault_key_override {
        Some(p) => Some(p),
        None => {
            env_key = configured_vault_key_file();
            env_key.as_deref()
        }
    };
    let master_bytes = if let Some(path) = vault_path {
        read_hex_key_file(path)?
    } else {
        let key_path = master_key_path(data);
        match read_hex_key_file(&key_path) {
            Ok(bytes) => bytes,
            Err(why) if fs::symlink_metadata(&key_path).is_ok() => return Err(why),
            Err(_) if !create_if_missing => {
                return Err("Browser keys master key is missing.".into());
            }
            Err(_) => {
                let lock = master_key_lock(data);
                let _guard = lock.lock().unwrap();
                if fs::symlink_metadata(&key_path).is_ok() {
                    read_hex_key_file(&key_path)?
                } else {
                    let dir = ensure_keys_dir(data)
                        .map_err(|e| format!("Could not prepare browser keys directory: {e}"))?;
                    let mut raw = [0u8; 32];
                    SystemRandom::new()
                        .fill(&mut raw)
                        .map_err(|_| "Could not generate browser keys master key.".to_string())?;
                    let mut hex = String::with_capacity(65);
                    for b in &raw {
                        use std::fmt::Write as _;
                        let _ = write!(&mut hex, "{b:02x}");
                    }
                    hex.push('\n');
                    let mut tmp = tempfile::NamedTempFile::new_in(&dir)
                        .map_err(|e| format!("Could not create browser keys master key: {e}"))?;
                    tmp.as_file()
                        .set_permissions(fs::Permissions::from_mode(0o600))
                        .map_err(|e| format!("Could not secure browser keys master key: {e}"))?;
                    tmp.write_all(hex.as_bytes())
                        .map_err(|e| format!("Could not write browser keys master key: {e}"))?;
                    tmp.as_file()
                        .sync_all()
                        .map_err(|e| format!("Could not sync browser keys master key: {e}"))?;
                    match tmp.persist_noclobber(&key_path) {
                        Ok(_) => raw,
                        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                            read_hex_key_file(&key_path)?
                        }
                        Err(err) => {
                            return Err(format!(
                                "Could not save browser keys master key: {}",
                                err.error
                            ));
                        }
                    }
                }
            }
        }
    };
    cipher(&master_bytes)
}

fn cipher(master: &[u8; 32]) -> Result<aead::LessSafeKey, String> {
    aead::UnboundKey::new(&aead::AES_256_GCM, &derive_subkey(master))
        .map(aead::LessSafeKey::new)
        .map_err(|_| "Could not initialize browser keys cipher.".to_string())
}

fn store_aad(bot: &str) -> String {
    format!("{AAD_PREFIX}{bot}")
}

fn encrypt_store(
    data: &Path,
    bot: &str,
    store: &BotKeysStore,
    vault_key_override: Option<&Path>,
) -> Result<Vec<u8>, String> {
    let key = resolve_encryption_key(data, vault_key_override, true)?;
    let mut plaintext = serde_json::to_vec(store)
        .map_err(|_| "Could not serialize browser keys store.".to_string())?;
    let mut nonce_bytes = [0u8; 12];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| "Could not generate nonce for browser keys.".to_string())?;
    let aad = store_aad(bot);
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce_bytes),
        aead::Aad::from(aad.as_bytes()),
        &mut plaintext,
    )
    .map_err(|_| "Could not encrypt browser keys store.".to_string())?;
    let envelope = EncryptedEnvelope {
        v: ENVELOPE_VERSION,
        alg: ENVELOPE_ALG.to_string(),
        nonce: base64::engine::general_purpose::STANDARD.encode(nonce_bytes),
        ct: base64::engine::general_purpose::STANDARD.encode(&plaintext),
    };
    serde_json::to_vec(&envelope)
        .map_err(|_| "Could not encode encrypted browser keys envelope.".to_string())
}

fn decrypt_envelope(
    data: &Path,
    bot: &str,
    envelope: EncryptedEnvelope,
    vault_key_override: Option<&Path>,
) -> Result<BotKeysStore, String> {
    if envelope.v != ENVELOPE_VERSION || envelope.alg != ENVELOPE_ALG {
        return Err("Unsupported encrypted browser keys format.".into());
    }
    let nonce_vec = base64::engine::general_purpose::STANDARD
        .decode(envelope.nonce.trim())
        .map_err(|_| "Could not decrypt browser keys store.".to_string())?;
    let nonce_bytes: [u8; 12] = nonce_vec
        .try_into()
        .map_err(|_| "Could not decrypt browser keys store.".to_string())?;
    let mut ct = base64::engine::general_purpose::STANDARD
        .decode(envelope.ct.trim())
        .map_err(|_| "Could not decrypt browser keys store.".to_string())?;
    let key = resolve_encryption_key(data, vault_key_override, false)?;
    let aad = store_aad(bot);
    let mut sealed = ct.clone();
    let open = |key: aead::LessSafeKey, ct: &mut Vec<u8>| {
        key.open_in_place(
            aead::Nonce::assume_unique_for_key(nonce_bytes),
            aead::Aad::from(aad.as_bytes()),
            ct,
        )
        .map(|plaintext| plaintext.to_vec())
        .map_err(|_| "Could not decrypt browser keys store.".to_string())
    };
    let plaintext = match open(key, &mut ct) {
        Ok(plaintext) => plaintext,
        // A store saved before the workspace had a vault key is sealed with the browser keys' own key until its
        // next save.
        Err(why) => {
            let own = read_hex_key_file(&master_key_path(data)).and_then(|raw| cipher(&raw)).map_err(|_| why)?;
            open(own, &mut sealed)?
        }
    };
    serde_json::from_slice::<BotKeysStore>(&plaintext)
        .map_err(|_| "Could not parse decrypted browser keys store.".to_string())
}

pub(crate) fn file_path(data: &Path, bot: &str) -> Result<PathBuf, String> {
    runtime::valid_bot(bot)?;
    Ok(data.join(DIR).join(format!("{bot}.json")))
}

fn load_unlocked(
    data: &Path,
    bot: &str,
    vault_key_override: Option<&Path>,
) -> Result<(BotKeysStore, bool), String> {
    let path = file_path(data, bot)?;
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((BotKeysStore::default(), false)),
        Err(_) => return Err("Could not read browser keys store.".into()),
    };
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "Could not parse browser keys store.".to_string())?;
    let Some(obj) = val.as_object() else {
        return Err("Could not parse browser keys store.".into());
    };
    if obj.contains_key("v")
        || obj.contains_key("alg")
        || obj.contains_key("nonce")
        || obj.contains_key("ct")
    {
        let envelope: EncryptedEnvelope = serde_json::from_value(val)
            .map_err(|_| "Could not decrypt browser keys store.".to_string())?;
        let store = decrypt_envelope(data, bot, envelope, vault_key_override)?;
        return Ok((store, false));
    }
    // Legacy plaintext JSON store: only allow known legacy top-level keys (`passkeys`, `totp`).
    if !obj.keys().all(|k| k == "passkeys" || k == "totp") {
        return Err("Could not parse browser keys store.".into());
    }
    let store: BotKeysStore = serde_json::from_value(val)
        .map_err(|_| "Could not parse browser keys store.".to_string())?;
    Ok((store, true))
}

fn write_atomic_unlocked(
    data: &Path,
    bot: &str,
    store: &BotKeysStore,
    vault_key_override: Option<&Path>,
) -> Result<(), String> {
    let path = file_path(data, bot)?;
    let dir = ensure_keys_dir(data).map_err(|e| format!("Could not save browser keys: {e}"))?;
    let bytes = encrypt_store(data, bot, store, vault_key_override)?;
    // NamedTempFile is created with mode 0600; explicitly enforcing 0600 and persisting keeps it atomic.
    let mut tmp =
        tempfile::NamedTempFile::new_in(&dir).map_err(|e| format!("Could not save browser keys: {e}"))?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("Could not save browser keys: {e}"))?;
    tmp.write_all(&bytes)
        .map_err(|e| format!("Could not save browser keys: {e}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("Could not save browser keys: {e}"))?;
    tmp.persist(path)
        .map_err(|e| format!("Could not save browser keys: {}", e.error))?;
    Ok(())
}

pub(crate) fn load_checked_with_key_file(
    data: &Path,
    bot: &str,
    vault_key_override: Option<&Path>,
) -> Result<BotKeysStore, String> {
    runtime::valid_bot(bot)?;
    let lock = store_lock(data, bot);
    let _guard = lock.lock().unwrap();
    let (store, was_legacy) = load_unlocked(data, bot, vault_key_override)?;
    if was_legacy {
        // Best-effort transparent migration to encrypted envelope on read when writable.
        let _ = write_atomic_unlocked(data, bot, &store, vault_key_override);
    }
    Ok(store)
}

pub(crate) fn load_checked(data: &Path, bot: &str) -> Result<BotKeysStore, String> {
    load_checked_with_key_file(data, bot, None)
}

pub(crate) fn load(data: &Path, bot: &str) -> BotKeysStore {
    match load_checked(data, bot) {
        Ok(store) => store,
        Err(why) => {
            eprintln!("Browser Box keys load error for {bot}: {why}");
            BotKeysStore::default()
        }
    }
}

fn update_store<R>(
    data: &Path,
    bot: &str,
    update: impl FnOnce(&mut BotKeysStore) -> Result<(bool, R), String>,
) -> Result<R, String> {
    update_store_with_key_file(data, bot, None, update)
}

fn update_store_with_key_file<R>(
    data: &Path,
    bot: &str,
    vault_key_override: Option<&Path>,
    update: impl FnOnce(&mut BotKeysStore) -> Result<(bool, R), String>,
) -> Result<R, String> {
    runtime::valid_bot(bot)?;
    let lock = store_lock(data, bot);
    let _guard = lock.lock().unwrap();
    let (mut store, was_legacy) = load_unlocked(data, bot, vault_key_override)?;
    let (changed, result) = update(&mut store)?;
    if changed || was_legacy {
        write_atomic_unlocked(data, bot, &store, vault_key_override)?;
    }
    Ok(result)
}

pub(crate) fn list_views(data: &Path, bot: &str) -> Result<KeysView, String> {
    let store = load_checked(data, bot)?;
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
        if let Some(existing) = store
            .passkeys
            .iter_mut()
            .find(|p| credential_ids_match(&p.id, &passkey.id))
        {
            let mut changed = false;
            if existing.sign_count < passkey.sign_count {
                existing.sign_count = passkey.sign_count;
                changed = true;
            }
            if existing.user_name.is_none() && passkey.user_name.is_some() {
                existing.user_name = passkey.user_name;
                changed = true;
            }
            if existing.user_handle.is_none() && passkey.user_handle.is_some() {
                existing.user_handle = passkey.user_handle;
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
    let store = load_checked(data, bot)?;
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
    let store = load_checked(data, bot)?;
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PageProbeQuery {
    pub(crate) target_id: Option<String>,
    pub(crate) tab_index: Option<u64>,
    pub(crate) text_appears_lower: Option<String>,
    pub(crate) text_gone_lower: Option<String>,
    pub(crate) include_content_hash: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageTabSnapshot {
    pub(crate) target_id: String,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) ready_state: String,
    pub(crate) time_origin: Option<String>,
    pub(crate) text_appears_match: Option<bool>,
    pub(crate) text_gone_present: Option<bool>,
    pub(crate) content_hash: Option<String>,
    pub(crate) iframe_sig: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PageProbeOutcome {
    Tab(PageTabSnapshot),
    TargetClosed,
}

fn page_probe_expression(query: &PageProbeQuery) -> String {
    let appears_expr = match &query.text_appears_lower {
        Some(needle) => {
            let lit = serde_json::to_string(needle).unwrap_or_else(|_| "\"\"".to_string());
            format!("_t.includes({lit})")
        }
        None => "null".to_string(),
    };
    let gone_expr = match &query.text_gone_lower {
        Some(needle) => {
            let lit = serde_json::to_string(needle).unwrap_or_else(|_| "\"\"".to_string());
            format!("_t.includes({lit})")
        }
        None => "null".to_string(),
    };
    let time_origin_expr = "(typeof performance === 'object' && performance ? (typeof performance.timeOrigin === 'number' && Number.isFinite(performance.timeOrigin) ? String(performance.timeOrigin) : (performance.timing && typeof performance.timing.navigationStart === 'number' ? String(performance.timing.navigationStart) : null)) : null)";
    let need_text = query.text_appears_lower.is_some() || query.text_gone_lower.is_some();
    let text_decl = if need_text {
        "const _t = (document.body && typeof document.body.innerText === 'string' ? document.body.innerText : '').toLowerCase();"
    } else {
        ""
    };
    let hash_block = if query.include_content_hash {
        // Strictly read-only, in-page 64-bit FNV-1a hash of visible non-input text + sanitized iframe signature.
        // Never reads `.value` of form controls or contenteditable elements and never returns raw page text.
        "const _skipSel = 'input,textarea,select,[contenteditable=\"\"],[contenteditable=\"true\"],[contenteditable=\"plaintext-only\"],script,style,noscript,svg,[aria-hidden=\"true\"],[hidden]';\
         const _hid = new Map();\
         const _isHidden = (el) => { const _chain = []; let _res = false; for (let c = el; c && c.nodeType === 1; c = c.parentElement) { if (_hid.has(c)) { _res = _hid.get(c); break; } _chain.push(c); if (c.hidden || (c.getAttribute && c.getAttribute('aria-hidden') === 'true')) { _res = true; break; } if (typeof getComputedStyle === 'function') { const st = getComputedStyle(c); if (st && (st.display === 'none' || st.visibility === 'hidden')) { _res = true; break; } } } for (let _k = 0; _k < _chain.length; _k++) _hid.set(_chain[_k], _res); return _res; };\
         let _contentHash = null;\
         if (document.body) {\
           let _vis = '';\
           let _scanned = 0;\
           const _maxNodes = 4000;\
           const _maxChars = 131072;\
           const _w = document.createTreeWalker(document.body, 4);\
           let _n;\
           while ((_n = _w.nextNode())) {\
             const _v = _n.nodeValue;\
             if (!_v) continue;\
             const _vt = _v.trim();\
             if (!_vt) continue;\
             if (++_scanned > _maxNodes) break;\
             const _p = _n.parentElement;\
             if (!_p) continue;\
             if (_p.isContentEditable) continue;\
             if (typeof _p.closest === 'function' && _p.closest(_skipSel)) continue;\
             if (_isHidden(_p)) continue;\
             _vis += ' ' + _vt;\
             if (_vis.length >= _maxChars) { _vis = _vis.slice(0, _maxChars); break; }\
           }\
           const _norm = _vis.replace(/\\b\\d{1,2}:\\d{2}(?::\\d{2})?\\b/g, ' ').replace(/\\b\\d+\\s*(?:seconds?|secs?|s|minutes?|mins?|m)\\b/gi, ' ').replace(/\\s+/g, ' ').trim().toLowerCase();\
           let _h = 0xcbf29ce484222325n;\
           const _p64 = 0x100000001b3n;\
           const _m64 = 0xffffffffffffffffn;\
           const _bytes = typeof TextEncoder === 'function' ? new TextEncoder().encode(_norm) : Array.from(_norm, (ch) => ch.charCodeAt(0) & 0xff);\
           for (let _i = 0; _i < _bytes.length; _i++) { _h ^= BigInt(_bytes[_i]); _h = (_h * _p64) & _m64; }\
           _contentHash = _h.toString(16).padStart(16, '0');\
         }\
         const _frames = Array.from(document.querySelectorAll('iframe')).filter((f) => !_isHidden(f)).map((f) => {\
           const _raw = f.getAttribute('src') || '';\
           if (!_raw) return '(empty)';\
           try { const _u = new URL(_raw, location.href); return (_u.protocol === 'http:' || _u.protocol === 'https:') ? (_u.origin + _u.pathname) : _u.protocol; } catch { return '(invalid)'; }\
         }).sort();\
         const _iframeSig = _frames.length + ':' + _frames.join(',');"
    } else {
        "const _contentHash = null; const _iframeSig = null;"
    };
    format!(
        "(() => {{ {text_decl} {hash_block} return {{visible: document.visibilityState === 'visible', focused: typeof document.hasFocus === 'function' ? document.hasFocus() : false, url: String(location.href || ''), title: String(document.title || ''), readyState: String(document.readyState || ''), timeOrigin: {time_origin_expr}, textAppears: {appears_expr}, textGonePresent: {gone_expr}, contentHash: _contentHash, iframeSig: _iframeSig}}; }})()"
    )
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IphoneCeremonyState {
    Idle,
    WaitingForRequest,
    RequestReady,
    Completed,
    Cancelled,
    Expired,
    Error,
}

impl IphoneCeremonyState {
    pub(crate) fn is_active(self) -> bool {
        matches!(self, Self::WaitingForRequest | Self::RequestReady)
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(crate) struct IphoneWebAuthnRequest {
    pub(crate) request_id: i64,
    pub(crate) kind: String,
    pub(crate) request_details_json: String,
    pub(crate) origin: String,
    pub(crate) rp_id: String,
}

/// Never prints `request_details_json` (contains WebAuthn challenge / credential descriptors).
impl std::fmt::Debug for IphoneWebAuthnRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IphoneWebAuthnRequest")
            .field("request_id", &self.request_id)
            .field("kind", &self.kind)
            .field("origin", &self.origin)
            .field("rp_id", &self.rp_id)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct IphoneWebAuthnError {
    pub(crate) name: String,
    pub(crate) message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct IphoneCeremonyStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ceremony_id: Option<String>,
    pub(crate) state: IphoneCeremonyState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) request: Option<IphoneWebAuthnRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

impl IphoneCeremonyStatus {
    pub(crate) fn idle() -> Self {
        Self {
            ceremony_id: None,
            state: IphoneCeremonyState::Idle,
            expires_at_ms: None,
            request: None,
            error: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct IphoneCeremonyStarted {
    pub(crate) ceremony_id: String,
    pub(crate) state: IphoneCeremonyState,
    pub(crate) expires_at_ms: i64,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum IphoneCompletePayload {
    ResponseJson(String),
    Error(IphoneWebAuthnError),
}

impl std::fmt::Debug for IphoneCompletePayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ResponseJson(_) => f.write_str("ResponseJson(<redacted>)"),
            Self::Error(err) => f.debug_tuple("Error").field(&err.name).finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IphoneOpFailure {
    pub(crate) state: IphoneCeremonyState,
    pub(crate) message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IphoneTransitionKind {
    Start,
    Complete,
    Cancel,
}

enum IphoneStartPhase {
    WaitingForExtLoad {
        ceremony_id: String,
        expires_at_ms: i64,
        deadline_ms: i64,
        reply: oneshot::Sender<Result<IphoneCeremonyStarted, IphoneOpFailure>>,
    },
    DisablingVirtualAuth {
        ceremony_id: String,
        expires_at_ms: i64,
        deadline_ms: i64,
        remaining: usize,
        reply: oneshot::Sender<Result<IphoneCeremonyStarted, IphoneOpFailure>>,
    },
    AttachingProxy {
        ceremony_id: String,
        expires_at_ms: i64,
        deadline_ms: i64,
        reply: oneshot::Sender<Result<IphoneCeremonyStarted, IphoneOpFailure>>,
    },
}

impl IphoneStartPhase {
    fn ceremony_id(&self) -> &str {
        match self {
            Self::WaitingForExtLoad { ceremony_id, .. }
            | Self::DisablingVirtualAuth { ceremony_id, .. }
            | Self::AttachingProxy { ceremony_id, .. } => ceremony_id,
        }
    }

    fn expires_at_ms(&self) -> i64 {
        match self {
            Self::WaitingForExtLoad { expires_at_ms, .. }
            | Self::DisablingVirtualAuth { expires_at_ms, .. }
            | Self::AttachingProxy { expires_at_ms, .. } => *expires_at_ms,
        }
    }

    fn deadline_ms(&self) -> i64 {
        match self {
            Self::WaitingForExtLoad { deadline_ms, .. }
            | Self::DisablingVirtualAuth { deadline_ms, .. }
            | Self::AttachingProxy { deadline_ms, .. } => *deadline_ms,
        }
    }

    fn reply_is_closed(&self) -> bool {
        match self {
            Self::WaitingForExtLoad { reply, .. }
            | Self::DisablingVirtualAuth { reply, .. }
            | Self::AttachingProxy { reply, .. } => reply.is_closed(),
        }
    }

    fn fail(self, failure: IphoneOpFailure) {
        let reply = match self {
            Self::WaitingForExtLoad { reply, .. }
            | Self::DisablingVirtualAuth { reply, .. }
            | Self::AttachingProxy { reply, .. } => reply,
        };
        let _ = reply.send(Err(failure));
    }
}

struct IphoneCompletePhase {
    ceremony_id: String,
    final_state: IphoneCeremonyState,
    error_note: Option<String>,
    deadline_ms: i64,
    reply: oneshot::Sender<Result<IphoneCeremonyState, IphoneOpFailure>>,
}

struct IphoneCancelPhase {
    cancel_id: u64,
    ceremony_id: Option<String>,
    deadline_ms: i64,
    waiters: Vec<oneshot::Sender<Result<IphoneCeremonyState, IphoneOpFailure>>>,
}

impl IphoneCancelPhase {
    fn all_waiters_closed(&self) -> bool {
        self.waiters.iter().all(oneshot::Sender::is_closed)
    }

    fn finish(self, result: Result<IphoneCeremonyState, IphoneOpFailure>) {
        for waiter in self.waiters {
            let _ = waiter.send(result.clone());
        }
    }
}

struct OriginProbeBatch {
    ceremony_id: String,
    request_seq: u64,
    request: IphoneWebAuthnRequest,
    remaining: usize,
    candidates: Vec<(String, bool, bool, String)>, // (session_id, visible, focused, origin)
}

#[derive(Debug, Clone)]
struct PageSession {
    target_id: String,
    url: String,
    authenticator_id: Option<String>,
    tried_without_ctap2_version: bool,
}

enum PendingRequest {
    Call(oneshot::Sender<Result<Value, String>>),
    SetAutoAttach {
        tried_without_filter: bool,
    },
    AddVirtualAuth {
        session_id: String,
    },
    AddCredential {
        session_id: String,
        authenticator_id: String,
        credential: StoredPasskey,
        tried_without_user_name: bool,
    },
    DisableVirtualAuth {
        session_id: String,
        ceremony_id: String,
    },
    ProbeProxyExt {
        session_id: String,
    },
    LoadProxyExtension {
        ceremony_id: String,
    },
    AttachProxyExt {
        ceremony_id: String,
    },
    CompleteProxyExt {
        ceremony_id: String,
    },
    DetachProxyExtForCancel {
        cancel_id: u64,
    },
    DetachProxyExtForExpire,
    DetachProxyExtOnReconnect,
    DetachProxyExtBestEffort,
    ProbeOrigin {
        batch_id: u64,
        session_id: String,
    },
    TypeTotp(oneshot::Sender<Result<(), String>>),
    ProbeFocus {
        batch_id: u64,
        session_id: String,
    },
    ProbePage {
        batch_id: u64,
        session_id: String,
        target_id: String,
    },
    FillPassword {
        reply: oneshot::Sender<Result<super::vault_fill::PasswordFillOutcome, String>>,
        secret: Option<String>,
    },
    ProbeFillPassword {
        batch_id: u64,
        session_id: String,
    },
    EvaluateIn {
        batch_id: u64,
        index: usize,
    },
}

/// Per tab, in tab order: its session and what the expression gave there.
pub(crate) type EvalAnswers = Vec<(String, Result<Value, String>)>;

/// A cross-process iframe of a tab. Chrome gives it a CDP session of its own.
struct FrameSession {
    /// The session it was attached through: the tab's, or that of another iframe around it.
    parent: String,
}

/// One tab with every CDP session below it, in tab order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabSessions {
    pub(crate) session: String,
    pub(crate) target_id: String,
    pub(crate) frames: Vec<String>,
}

struct EvalBatch {
    reply: oneshot::Sender<Result<EvalAnswers, String>>,
    remaining: usize,
    answers: EvalAnswers,
}

struct FillPasswordProbeBatch {
    req: super::vault_fill::PasswordFillRequest,
    reply: oneshot::Sender<Result<super::vault_fill::PasswordFillOutcome, String>>,
    remaining: usize,
    candidates: Vec<(String, bool, bool, String)>, // (session_id, visible, focused, origin)
    fallback: String,
}

struct FocusProbeBatch {
    code: String,
    reply: oneshot::Sender<Result<(), String>>,
    remaining: usize,
    candidates: Vec<(String, bool, bool)>, // (session_id, visible, focused)
    fallback: String,
}

struct PageProbeCandidate {
    session_id: String,
    visible: bool,
    focused: bool,
    snapshot: PageTabSnapshot,
}

struct PageProbeBatch {
    reply: oneshot::Sender<Result<PageProbeOutcome, String>>,
    remaining: usize,
    candidates: Vec<PageProbeCandidate>,
    fallback: String,
    wanted_target_id: Option<String>,
}

pub(crate) enum CoordinatorCmd {
    RemovePasskey {
        credential_id: String,
    },
    TypeTotp {
        code: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    ProbePage {
        query: PageProbeQuery,
        reply: oneshot::Sender<Result<PageProbeOutcome, String>>,
    },
    FillPassword {
        req: super::vault_fill::PasswordFillRequest,
        reply: oneshot::Sender<Result<super::vault_fill::PasswordFillOutcome, String>>,
    },
    /// The server's own expression in one tab, or in every tab. Answers can hold a key: never log them.
    EvaluateIn {
        session: Option<String>,
        expression: String,
        reply: oneshot::Sender<Result<EvalAnswers, String>>,
    },
    /// Every tab and the sessions of its cross-process iframes.
    Tabs {
        reply: oneshot::Sender<Vec<TabSessions>>,
    },
    /// One CDP call of the server's own. Parameters and answers can hold a card: never log them.
    Call {
        session: String,
        method: &'static str,
        params: Value,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    StartIphoneCeremony {
        ttl_ms: u64,
        reply: oneshot::Sender<Result<IphoneCeremonyStarted, IphoneOpFailure>>,
    },
    GetIphoneCeremonyStatus {
        reply: oneshot::Sender<IphoneCeremonyStatus>,
    },
    CompleteIphoneCeremony {
        ceremony_id: String,
        request_id: i64,
        payload: IphoneCompletePayload,
        reply: oneshot::Sender<Result<IphoneCeremonyState, IphoneOpFailure>>,
    },
    CancelIphoneCeremony {
        ceremony_id: Option<String>,
        reply: oneshot::Sender<Result<IphoneCeremonyState, IphoneOpFailure>>,
    },
    AbortTimedOutTransition {
        kind: IphoneTransitionKind,
    },
}

pub(crate) struct WebAuthnCoordinator {
    data: PathBuf,
    bot: String,
    next_id: u64,
    next_batch: u64,
    next_cancel_id: u64,
    latest_request_seq: u64,
    op_timeout: Duration,
    targets_ready: bool,
    sessions: HashMap<String, PageSession>,
    session_order: Vec<String>,
    frames: HashMap<String, FrameSession>,
    detached_targets: HashSet<String>,
    pending: HashMap<u64, PendingRequest>,
    probes: HashMap<u64, FocusProbeBatch>,
    page_probes: HashMap<u64, PageProbeBatch>,
    fill_probes: HashMap<u64, FillPasswordProbeBatch>,
    evals: HashMap<u64, EvalBatch>,
    origin_probes: HashMap<u64, OriginProbeBatch>,
    active_request_target: Option<(String, i64, u64)>,
    known_replayed: HashMap<String, HashSet<String>>, // session_id -> set of credentialIds already added
    proxy_ext_session: Option<String>,
    virtual_webauthn_paused: bool,
    ceremony: IphoneCeremonyStatus,
    start_phase: Option<IphoneStartPhase>,
    complete_phase: Option<IphoneCompletePhase>,
    cancel_phase: Option<IphoneCancelPhase>,
}

impl WebAuthnCoordinator {
    pub(crate) fn new(data: PathBuf, bot: String) -> Self {
        Self {
            data,
            bot,
            next_id: 1,
            next_batch: 1,
            next_cancel_id: 1,
            latest_request_seq: 0,
            op_timeout: IPHONE_OP_TIMEOUT,
            targets_ready: false,
            sessions: HashMap::new(),
            session_order: Vec::new(),
            frames: HashMap::new(),
            detached_targets: HashSet::new(),
            pending: HashMap::new(),
            probes: HashMap::new(),
            page_probes: HashMap::new(),
            fill_probes: HashMap::new(),
            evals: HashMap::new(),
            origin_probes: HashMap::new(),
            active_request_target: None,
            known_replayed: HashMap::new(),
            proxy_ext_session: None,
            virtual_webauthn_paused: false,
            ceremony: IphoneCeremonyStatus::idle(),
            start_phase: None,
            complete_phase: None,
            cancel_phase: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_op_timeout(&mut self, timeout: Duration) {
        self.op_timeout = timeout;
    }

    pub(crate) fn ceremony_status(&self) -> IphoneCeremonyStatus {
        self.ceremony.clone()
    }

    pub(crate) fn active_ceremony_expires_at_ms(&self) -> Option<i64> {
        if self.complete_phase.is_some() || self.cancel_phase.is_some() {
            return None;
        }
        self.ceremony
            .state
            .is_active()
            .then_some(self.ceremony.expires_at_ms)
            .flatten()
    }

    pub(crate) fn next_phase_deadline_ms(&self) -> Option<i64> {
        [
            self.start_phase.as_ref().map(IphoneStartPhase::deadline_ms),
            self.complete_phase.as_ref().map(|p| p.deadline_ms),
            self.cancel_phase.as_ref().map(|p| p.deadline_ms),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn next_timer_deadline_ms(&self) -> Option<i64> {
        [
            self.active_ceremony_expires_at_ms(),
            self.next_phase_deadline_ms(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn phase_deadline_ms(&self) -> i64 {
        now_ms().saturating_add(i64::try_from(self.op_timeout.as_millis()).unwrap_or(10_000))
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

    /// Drops an iframe's session and those nested below it.
    fn forget_frames(&mut self, session: &str) {
        let mut gone = vec![session.to_string()];
        while let Some(parent) = gone.pop() {
            self.frames.remove(&parent);
            gone.extend(self.frames.iter().filter(|(_, frame)| frame.parent == parent).map(|(sid, _)| sid.clone()));
        }
    }

    fn tabs(&self) -> Vec<TabSessions> {
        self.session_order
            .iter()
            .filter_map(|session| {
                let tab = self.sessions.get(session)?;
                let mut frames: Vec<String> = Vec::new();
                let mut around = vec![session.as_str()];
                while let Some(parent) = around.pop() {
                    for (sid, frame) in &self.frames {
                        if frame.parent == parent && !frames.contains(sid) {
                            frames.push(sid.clone());
                            around.push(sid);
                        }
                    }
                }
                frames.sort_unstable();
                Some(TabSessions { session: session.clone(), target_id: tab.target_id.clone(), frames })
            })
            .collect()
    }

    fn set_auto_attach_params(include_filter: bool) -> Value {
        let mut params = json!({
            "autoAttach": true,
            "waitForDebuggerOnStart": false,
            "flatten": true
        });
        if include_filter {
            params["filter"] = json!([
                {"type": "page", "exclude": false},
                {"type": "service_worker", "exclude": false}
            ]);
        }
        params
    }

    /// Initial CDP commands sent right after connecting to Chrome's browser-level WebSocket.
    pub(crate) fn on_connected(&mut self) -> Vec<Value> {
        let (id, msg) = self.send_cmd(
            None,
            "Target.setAutoAttach",
            Self::set_auto_attach_params(true),
        );
        self.pending.insert(
            id,
            PendingRequest::SetAutoAttach {
                tried_without_filter: false,
            },
        );
        vec![msg]
    }

    fn add_virtual_auth_params(include_ctap2_version: bool) -> Value {
        // Chromium exposes virtual platform support to sites only for internal UV authenticators.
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
        include_user_name: bool,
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
        if include_user_name
            && let Some(un) = cred.user_name.as_deref().filter(|s| !s.is_empty())
        {
            credential["userName"] = json!(un);
        }
        self.known_replayed
            .entry(session_id.to_string())
            .or_default()
            .insert(cred.id.clone());
        let (id, msg) = self.send_cmd(
            Some(session_id),
            "WebAuthn.addCredential",
            json!({
                "authenticatorId": authenticator_id,
                "credential": credential
            }),
        );
        self.pending.insert(
            id,
            PendingRequest::AddCredential {
                session_id: session_id.to_string(),
                authenticator_id: authenticator_id.to_string(),
                credential: cred.clone(),
                tried_without_user_name: !include_user_name,
            },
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
                PendingRequest::SetAutoAttach {
                    tried_without_filter,
                } => {
                    if let Some(err) = msg.get("error") {
                        if !tried_without_filter {
                            let (rid, rmsg) = self.send_cmd(
                                None,
                                "Target.setAutoAttach",
                                Self::set_auto_attach_params(false),
                            );
                            self.pending.insert(
                                rid,
                                PendingRequest::SetAutoAttach {
                                    tried_without_filter: true,
                                },
                            );
                            out.push(rmsg);
                        } else {
                            eprintln!(
                                "Browser Box WebAuthn Target.setAutoAttach error for {}: {}",
                                self.bot,
                                err["message"].as_str().unwrap_or("unknown")
                            );
                        }
                    } else {
                        self.targets_ready = true;
                    }
                }
                PendingRequest::AddVirtualAuth { session_id } => {
                    if self.virtual_webauthn_paused {
                        return out;
                    }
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
                            out.push(self.add_credential_msg(&session_id, &auth_id, cred, true));
                        }
                    }
                }
                PendingRequest::AddCredential {
                    session_id,
                    authenticator_id,
                    credential,
                    tried_without_user_name,
                } => {
                    if self.virtual_webauthn_paused {
                        return out;
                    }
                    if let Some(err) = msg.get("error") {
                        let still_same_auth = self
                            .sessions
                            .get(&session_id)
                            .and_then(|s| s.authenticator_id.as_deref())
                            == Some(authenticator_id.as_str());
                        let has_user_name = credential
                            .user_name
                            .as_deref()
                            .is_some_and(|s| !s.is_empty());
                        if !tried_without_user_name && has_user_name && still_same_auth {
                            out.push(self.add_credential_msg(
                                &session_id,
                                &authenticator_id,
                                &credential,
                                false,
                            ));
                        } else if still_same_auth {
                            eprintln!(
                                "Browser Box WebAuthn addCredential error for {} ({}): {}",
                                self.bot,
                                credential.rp_id,
                                err["message"].as_str().unwrap_or("unknown")
                            );
                        }
                    }
                }
                PendingRequest::DisableVirtualAuth {
                    ceremony_id: req_ceremony_id,
                    ..
                } => {
                    let matches_phase = matches!(
                        &self.start_phase,
                        Some(IphoneStartPhase::DisablingVirtualAuth { ceremony_id, .. })
                            if ceremony_id == &req_ceremony_id
                    );
                    if matches_phase
                        && let Some(IphoneStartPhase::DisablingVirtualAuth {
                            ceremony_id,
                            expires_at_ms,
                            deadline_ms,
                            mut remaining,
                            reply,
                        }) = self.start_phase.take()
                    {
                        remaining = remaining.saturating_sub(1);
                        if remaining == 0 {
                            self.proceed_start_attach_proxy(
                                ceremony_id,
                                expires_at_ms,
                                deadline_ms,
                                reply,
                                &mut out,
                            );
                        } else {
                            self.start_phase = Some(IphoneStartPhase::DisablingVirtualAuth {
                                ceremony_id,
                                expires_at_ms,
                                deadline_ms,
                                remaining,
                                reply,
                            });
                        }
                    }
                }
                PendingRequest::ProbeProxyExt { session_id } => {
                    match Self::extract_eval_ok(msg) {
                        Ok(()) => {
                            self.proxy_ext_session = Some(session_id.clone());
                            let ext_attached = msg
                                .pointer("/result/result/value/attached")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if let Some(IphoneStartPhase::WaitingForExtLoad {
                                ceremony_id,
                                expires_at_ms,
                                deadline_ms,
                                reply,
                            }) = self.start_phase.take()
                            {
                                self.proceed_start_disable_virtual_auth(
                                    ceremony_id,
                                    expires_at_ms,
                                    deadline_ms,
                                    reply,
                                    &mut out,
                                );
                            } else if ext_attached
                                && !self.ceremony.state.is_active()
                                && self.start_phase.is_none()
                                && self.complete_phase.is_none()
                                && self.cancel_phase.is_none()
                            {
                                // After a transient CDP reconnect, the MV3 extension may still be
                                // attached from a defunct ceremony. Detach immediately so virtual
                                // CTAP2 passkeys are never intercepted or hung.
                                let (eval_id, eval_msg) = self.send_cmd(
                                    Some(&session_id),
                                    "Runtime.evaluate",
                                    json!({
                                        "expression": "globalThis.__swarmhubWebAuthnProxy.detach()",
                                        "returnByValue": true,
                                        "awaitPromise": true
                                    }),
                                );
                                self.pending
                                    .insert(eval_id, PendingRequest::DetachProxyExtOnReconnect);
                                out.push(eval_msg);
                            }
                        }
                        Err(why) => {
                            if let Some(IphoneStartPhase::WaitingForExtLoad {
                                ceremony_id,
                                expires_at_ms,
                                reply,
                                ..
                            }) = self.start_phase.take()
                            {
                                self.pending.retain(|_, req| {
                                    !matches!(
                                        req,
                                        PendingRequest::LoadProxyExtension { ceremony_id: cid }
                                            if cid == &ceremony_id
                                    )
                                });
                                self.restore_virtual_webauthn(&mut out);
                                self.ceremony = IphoneCeremonyStatus {
                                    ceremony_id: Some(ceremony_id),
                                    state: IphoneCeremonyState::Error,
                                    expires_at_ms: Some(expires_at_ms),
                                    request: None,
                                    error: Some(why.clone()),
                                };
                                let _ = reply.send(Err(IphoneOpFailure {
                                    state: IphoneCeremonyState::Error,
                                    message: why,
                                }));
                            }
                            let (_, detach_msg) = self.send_cmd(
                                None,
                                "Target.detachFromTarget",
                                json!({ "sessionId": session_id }),
                            );
                            out.push(detach_msg);
                        }
                    }
                }
                PendingRequest::LoadProxyExtension {
                    ceremony_id: req_ceremony_id,
                } => {
                    let matches_waiting = matches!(
                        &self.start_phase,
                        Some(IphoneStartPhase::WaitingForExtLoad { ceremony_id, .. })
                            if ceremony_id == &req_ceremony_id
                    );
                    if matches_waiting {
                        if let Some(err) = msg.get("error") {
                            if let Some(phase) = self.start_phase.take() {
                                self.restore_virtual_webauthn(&mut out);
                                let detail = err["message"]
                                    .as_str()
                                    .unwrap_or("extension load failed");
                                phase.fail(IphoneOpFailure {
                                    state: self.ceremony.state,
                                    message: format!(
                                        "WebAuthn proxy extension is not loaded in this Browser Box ({detail})."
                                    ),
                                });
                            }
                        } else if self.proxy_ext_session.is_some()
                            && let Some(IphoneStartPhase::WaitingForExtLoad {
                                ceremony_id,
                                expires_at_ms,
                                deadline_ms,
                                reply,
                            }) = self.start_phase.take()
                        {
                            self.proceed_start_disable_virtual_auth(
                                ceremony_id,
                                expires_at_ms,
                                deadline_ms,
                                reply,
                                &mut out,
                            );
                        }
                    }
                }
                PendingRequest::AttachProxyExt {
                    ceremony_id: req_ceremony_id,
                } => {
                    let matches_phase = matches!(
                        &self.start_phase,
                        Some(IphoneStartPhase::AttachingProxy { ceremony_id, .. })
                            if ceremony_id == &req_ceremony_id
                    );
                    if matches_phase
                        && let Some(IphoneStartPhase::AttachingProxy {
                            ceremony_id,
                            expires_at_ms,
                            reply,
                            ..
                        }) = self.start_phase.take()
                    {
                        match Self::extract_eval_ok(msg) {
                            Ok(()) => {
                                self.active_request_target = None;
                                self.ceremony = IphoneCeremonyStatus {
                                    ceremony_id: Some(ceremony_id.clone()),
                                    state: IphoneCeremonyState::WaitingForRequest,
                                    expires_at_ms: Some(expires_at_ms),
                                    request: None,
                                    error: None,
                                };
                                let _ = reply.send(Ok(IphoneCeremonyStarted {
                                    ceremony_id,
                                    state: IphoneCeremonyState::WaitingForRequest,
                                    expires_at_ms,
                                }));
                            }
                            Err(why) => {
                                // Unconditionally restore virtual WebAuthn when attach fails.
                                self.restore_virtual_webauthn(&mut out);
                                self.active_request_target = None;
                                self.ceremony = IphoneCeremonyStatus {
                                    ceremony_id: Some(ceremony_id),
                                    state: IphoneCeremonyState::Error,
                                    expires_at_ms: Some(expires_at_ms),
                                    request: None,
                                    error: Some(why.clone()),
                                };
                                let _ = reply.send(Err(IphoneOpFailure {
                                    state: IphoneCeremonyState::Error,
                                    message: why,
                                }));
                            }
                        }
                    }
                }
                PendingRequest::CompleteProxyExt {
                    ceremony_id: req_ceremony_id,
                } => {
                    if self
                        .complete_phase
                        .as_ref()
                        .is_some_and(|p| p.ceremony_id == req_ceremony_id)
                    {
                        // Unconditionally restore virtual WebAuthn after completion attempt.
                        self.restore_virtual_webauthn(&mut out);
                        self.ceremony.request = None;
                        self.active_request_target = None;
                        if let Some(phase) = self.complete_phase.take() {
                            match Self::extract_eval_ok(msg) {
                                Ok(()) => {
                                    self.ceremony.state = phase.final_state;
                                    self.ceremony.error = phase.error_note;
                                    let _ = phase.reply.send(Ok(phase.final_state));
                                }
                                Err(why) => {
                                    self.ceremony.state = IphoneCeremonyState::Error;
                                    self.ceremony.error = Some(why.clone());
                                    let _ = phase.reply.send(Err(IphoneOpFailure {
                                        state: IphoneCeremonyState::Error,
                                        message: why,
                                    }));
                                }
                            }
                        }
                    }
                }
                PendingRequest::DetachProxyExtForCancel { cancel_id } => {
                    if self
                        .cancel_phase
                        .as_ref()
                        .is_some_and(|p| p.cancel_id == cancel_id)
                    {
                        // Unconditionally restore virtual WebAuthn on cancel.
                        self.restore_virtual_webauthn(&mut out);
                        self.ceremony.state = IphoneCeremonyState::Cancelled;
                        self.ceremony.request = None;
                        self.ceremony.error = None;
                        self.active_request_target = None;
                        if let Some(phase) = self.cancel_phase.take() {
                            phase.finish(Ok(IphoneCeremonyState::Cancelled));
                        }
                    }
                }
                PendingRequest::DetachProxyExtForExpire => {
                    // Unconditionally restore virtual WebAuthn on timeout/expiry unless a newer ceremony started.
                    if !self.ceremony.state.is_active() && self.start_phase.is_none() {
                        self.restore_virtual_webauthn(&mut out);
                    }
                }
                PendingRequest::DetachProxyExtOnReconnect
                | PendingRequest::DetachProxyExtBestEffort => {}
                PendingRequest::ProbeOrigin {
                    batch_id,
                    session_id,
                } => {
                    if let Some(mut batch) = self.origin_probes.remove(&batch_id) {
                        let ok_val = msg
                            .get("error")
                            .is_none()
                            .then(|| {
                                msg.pointer("/result/exceptionDetails")
                                    .is_none()
                                    .then(|| msg.pointer("/result/result/value"))
                                    .flatten()
                            })
                            .flatten();
                        if let Some(val) = ok_val {
                            let visible = val
                                .get("visible")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let focused = val
                                .get("focused")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let origin = val
                                .get("origin")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if !origin.is_empty() && origin != "null" {
                                batch
                                    .candidates
                                    .push((session_id, visible, focused, origin));
                            }
                        }
                        batch.remaining = batch.remaining.saturating_sub(1);
                        if batch.remaining == 0 {
                            self.finalize_origin_probe_batch(batch);
                        } else {
                            self.origin_probes.insert(batch_id, batch);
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
                PendingRequest::ProbePage {
                    batch_id,
                    session_id,
                    target_id,
                } => {
                    if let Some(mut batch) = self.page_probes.remove(&batch_id) {
                        let ok_val = msg
                            .get("error")
                            .is_none()
                            .then(|| {
                                msg.pointer("/result/exceptionDetails")
                                    .is_none()
                                    .then(|| msg.pointer("/result/result/value"))
                                    .flatten()
                            })
                            .flatten();
                        if let Some(val) = ok_val {
                            let visible = val
                                .get("visible")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let focused = val
                                .get("focused")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let url = val
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let title = val
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let ready_state = val
                                .get("readyState")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let time_origin = val.get("timeOrigin").and_then(|v| match v {
                                Value::String(s) if !s.trim().is_empty() => {
                                    Some(s.trim().to_string())
                                }
                                Value::Number(n) => Some(n.to_string()),
                                _ => None,
                            });
                            let text_appears_match =
                                val.get("textAppears").and_then(Value::as_bool);
                            let text_gone_present =
                                val.get("textGonePresent").and_then(Value::as_bool);
                            let content_hash = val
                                .get("contentHash")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            let iframe_sig = val
                                .get("iframeSig")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            batch.candidates.push(PageProbeCandidate {
                                session_id,
                                visible,
                                focused,
                                snapshot: PageTabSnapshot {
                                    target_id,
                                    url,
                                    title,
                                    ready_state,
                                    time_origin,
                                    text_appears_match,
                                    text_gone_present,
                                    content_hash,
                                    iframe_sig,
                                },
                            });
                        }
                        batch.remaining = batch.remaining.saturating_sub(1);
                        if batch.remaining == 0 {
                            self.finalize_page_probe_batch(batch);
                        } else {
                            self.page_probes.insert(batch_id, batch);
                        }
                    }
                }
                PendingRequest::ProbeFillPassword {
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
                    let origin = val
                        .and_then(|v| v.get("origin"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown page")
                        .to_string();
                    if let Some(mut batch) = self.fill_probes.remove(&batch_id) {
                        batch.candidates.push((session_id, visible, focused, origin));
                        batch.remaining = batch.remaining.saturating_sub(1);
                        if batch.remaining == 0 {
                            self.finalize_fill_password_probe_batch(batch, &mut out);
                        } else {
                            self.fill_probes.insert(batch_id, batch);
                        }
                    }
                }
                PendingRequest::Call(reply) => {
                    // Chrome's own error texts can quote what was sent, so they are not passed on.
                    let _ = reply.send(match msg.get("result") {
                        Some(result) if msg.get("error").is_none() => Ok(result.clone()),
                        _ => Err("Chrome refused a step on this page.".to_string()),
                    });
                }
                PendingRequest::EvaluateIn { batch_id, index } => {
                    // Chrome's own error texts can quote the page, so they are not passed on.
                    let answer = match msg.pointer("/result/result/value") {
                        Some(value) if msg.pointer("/result/exceptionDetails").is_none() => Ok(value.clone()),
                        _ => Err("The page could not be read.".to_string()),
                    };
                    if let Some(mut batch) = self.evals.remove(&batch_id) {
                        if let Some(slot) = batch.answers.get_mut(index) {
                            slot.1 = answer;
                        }
                        batch.remaining = batch.remaining.saturating_sub(1);
                        if batch.remaining == 0 {
                            let _ = batch.reply.send(Ok(batch.answers));
                        } else {
                            self.evals.insert(batch_id, batch);
                        }
                    }
                }
                PendingRequest::FillPassword { reply, secret } => {
                    let result = if let Some(err) = msg.get("error") {
                        let raw = err["message"]
                            .as_str()
                            .unwrap_or("Could not evaluate password fill in Browser Box.");
                        Err(match secret.as_deref() {
                            Some(s) => super::vault_fill::scrub_secret(raw, s),
                            None => raw.to_string(),
                        })
                    } else if msg.pointer("/result/exceptionDetails").is_some() {
                        Err("Browser page script exception while filling password field.".into())
                    } else if let Some(val) = msg.pointer("/result/result/value") {
                        super::vault_fill::parse_fill_result(val).map_err(|e| match secret.as_deref()
                        {
                            Some(s) => super::vault_fill::scrub_secret(&e, s),
                            None => e,
                        })
                    } else {
                        Err("Unexpected empty response while filling password field.".into())
                    };
                    let _ = reply.send(result);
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
                let target_type = target_info["type"].as_str().unwrap_or("");
                let url = target_info["url"].as_str().unwrap_or("");
                if target_type == "service_worker" {
                    if url.starts_with("chrome-extension://") && url.ends_with("/background.js") {
                        let (_, enable_runtime) =
                            self.send_cmd(Some(sid), "Runtime.enable", json!({}));
                        let (_, add_binding) = self.send_cmd(
                            Some(sid),
                            "Runtime.addBinding",
                            json!({ "name": WEBAUTHN_PROXY_BINDING }),
                        );
                        let (probe_id, probe_msg) = self.send_cmd(
                            Some(sid),
                            "Runtime.evaluate",
                            json!({
                                "expression": "globalThis.__swarmhubWebAuthnProxy ? globalThis.__swarmhubWebAuthnProxy.ready() : { ok: false }",
                                "returnByValue": true,
                                "awaitPromise": true
                            }),
                        );
                        self.pending.insert(
                            probe_id,
                            PendingRequest::ProbeProxyExt {
                                session_id: sid.to_string(),
                            },
                        );
                        return vec![enable_runtime, add_binding, probe_msg];
                    }
                    // Detach third-party / non-extension service workers immediately so they are
                    // not leaked or prevented from idle-suspending.
                    let (_, detach_msg) = self.send_cmd(
                        None,
                        "Target.detachFromTarget",
                        json!({ "sessionId": sid }),
                    );
                    return vec![detach_msg];
                }
                if !matches!(target_type, "page" | "iframe") || url.starts_with("devtools://") {
                    return out;
                }
                // Same-process frames inherit this registration. Cross-process frames get
                // their own session, including when nested below another iframe. Running
                // immediately also covers navigation that committed before CDP attached.
                let (_, attach_frames) = self.send_cmd(
                    Some(sid),
                    "Target.setAutoAttach",
                    json!({
                        "autoAttach": true,
                        "waitForDebuggerOnStart": false,
                        "flatten": true,
                        "filter": [{"type": "iframe"}, {"exclude": true}],
                    }),
                );
                // Keep Runtime enabled so Chromium initializes the execution contexts for
                // the isolated script on the first navigation and inside child frames.
                let (_, enable_runtime) =
                    self.send_cmd(Some(sid), "Runtime.enable", json!({}));
                let (_, install_cookie_dismissal) = self.send_cmd(
                    Some(sid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({
                        "source": include_str!("cookie-dismiss.js"),
                        "worldName": "swarmhub-cookie-dismiss",
                        "runImmediately": true,
                    }),
                );
                if target_type == "iframe" {
                    if let Some(parent) = session_id {
                        self.frames.insert(sid.to_string(), FrameSession { parent: parent.to_string() });
                    }
                    return vec![attach_frames, enable_runtime, install_cookie_dismissal];
                }
                let target_id = target_info["targetId"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                self.detached_targets.remove(&target_id);
                self.sessions.insert(
                    sid.to_string(),
                    PageSession {
                        target_id,
                        url: url.to_string(),
                        authenticator_id: None,
                        tried_without_ctap2_version: false,
                    },
                );
                self.session_order.retain(|s| s != sid);
                self.session_order.push(sid.to_string());
                if !self.virtual_webauthn_paused {
                    let (_, enable_msg) = self.send_cmd(
                        Some(sid),
                        "WebAuthn.enable",
                        json!({ "enableUI": false }),
                    );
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
                out.extend([attach_frames, enable_runtime, install_cookie_dismissal]);
            }
            "Target.targetInfoChanged" => {
                let target_info = &params["targetInfo"];
                if let (Some(tid), Some(url)) = (
                    target_info.get("targetId").and_then(Value::as_str),
                    target_info.get("url").and_then(Value::as_str),
                ) {
                    for session in self.sessions.values_mut() {
                        if session.target_id == tid {
                            session.url = url.to_string();
                        }
                    }
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                    self.forget_frames(sid);
                    if self.proxy_ext_session.as_deref() == Some(sid) {
                        self.proxy_ext_session = None;
                        self.origin_probes.clear();
                        self.active_request_target = None;
                        let had_ceremony = self.ceremony.state.is_active()
                            || self.start_phase.is_some()
                            || self.complete_phase.is_some()
                            || self.cancel_phase.is_some();
                        if had_ceremony {
                            let reason = "WebAuthn proxy extension disconnected.".to_string();
                            self.restore_virtual_webauthn(&mut out);
                            if let Some(phase) = self.start_phase.take() {
                                phase.fail(IphoneOpFailure {
                                    state: IphoneCeremonyState::Error,
                                    message: reason.clone(),
                                });
                            }
                            if let Some(phase) = self.complete_phase.take() {
                                let _ = phase.reply.send(Err(IphoneOpFailure {
                                    state: IphoneCeremonyState::Error,
                                    message: reason.clone(),
                                }));
                            }
                            if let Some(phase) = self.cancel_phase.take() {
                                phase.finish(Ok(IphoneCeremonyState::Cancelled));
                                self.ceremony.state = IphoneCeremonyState::Cancelled;
                                self.ceremony.request = None;
                                self.ceremony.error = None;
                            } else {
                                self.ceremony.state = IphoneCeremonyState::Error;
                                self.ceremony.request = None;
                                self.ceremony.error = Some(reason);
                            }
                        }
                        self.pending.retain(|_, req| {
                            !matches!(
                                req,
                                PendingRequest::ProbeProxyExt { session_id } if session_id == sid
                            ) && !matches!(
                                req,
                                PendingRequest::AttachProxyExt { .. }
                                    | PendingRequest::CompleteProxyExt { .. }
                                    | PendingRequest::DetachProxyExtForCancel { .. }
                                    | PendingRequest::DetachProxyExtForExpire
                                    | PendingRequest::DetachProxyExtOnReconnect
                                    | PendingRequest::DetachProxyExtBestEffort
                                    | PendingRequest::ProbeOrigin { .. }
                            )
                        });
                        return out;
                    }
                    if let Some(removed) = self.sessions.remove(sid)
                        && !removed.target_id.is_empty()
                    {
                        if self.detached_targets.len() >= 256 {
                            self.detached_targets.clear();
                        }
                        self.detached_targets.insert(removed.target_id);
                    }
                    self.session_order.retain(|s| s != sid);
                    self.known_replayed.remove(sid);
                    let mut affected_batches = Vec::new();
                    let mut affected_page_batches = Vec::new();
                    let mut affected_fill_batches = Vec::new();
                    let mut affected_origin_batches = Vec::new();
                    let mut detached_disable_count = 0usize;
                    let active_disable_cid = match &self.start_phase {
                        Some(IphoneStartPhase::DisablingVirtualAuth { ceremony_id, .. }) => {
                            Some(ceremony_id.clone())
                        }
                        _ => None,
                    };
                    self.pending.retain(|_, req| match req {
                        PendingRequest::ProbeFocus {
                            batch_id,
                            session_id,
                        } if session_id == sid => {
                            affected_batches.push(*batch_id);
                            false
                        }
                        PendingRequest::ProbePage {
                            batch_id,
                            session_id,
                            ..
                        } if session_id == sid => {
                            affected_page_batches.push(*batch_id);
                            false
                        }
                        PendingRequest::ProbeFillPassword {
                            batch_id,
                            session_id,
                        } if session_id == sid => {
                            affected_fill_batches.push(*batch_id);
                            false
                        }
                        PendingRequest::ProbeOrigin {
                            batch_id,
                            session_id,
                        } if session_id == sid => {
                            affected_origin_batches.push(*batch_id);
                            false
                        }
                        PendingRequest::DisableVirtualAuth {
                            session_id,
                            ceremony_id,
                        } if session_id == sid => {
                            if active_disable_cid.as_deref() == Some(ceremony_id.as_str()) {
                                detached_disable_count += 1;
                            }
                            false
                        }
                        PendingRequest::AddVirtualAuth { session_id }
                        | PendingRequest::AddCredential { session_id, .. }
                        | PendingRequest::ProbeProxyExt { session_id }
                            if session_id == sid =>
                        {
                            false
                        }
                        _ => true,
                    });
                    if detached_disable_count > 0
                        && let Some(IphoneStartPhase::DisablingVirtualAuth {
                            ceremony_id,
                            expires_at_ms,
                            deadline_ms,
                            mut remaining,
                            reply,
                        }) = self.start_phase.take()
                    {
                        remaining = remaining.saturating_sub(detached_disable_count);
                        if remaining == 0 {
                            self.proceed_start_attach_proxy(
                                ceremony_id,
                                expires_at_ms,
                                deadline_ms,
                                reply,
                                &mut out,
                            );
                        } else {
                            self.start_phase = Some(IphoneStartPhase::DisablingVirtualAuth {
                                ceremony_id,
                                expires_at_ms,
                                deadline_ms,
                                remaining,
                                reply,
                            });
                        }
                    }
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
                    for batch_id in affected_page_batches {
                        if let Some(mut batch) = self.page_probes.remove(&batch_id) {
                            batch.remaining = batch.remaining.saturating_sub(1);
                            if batch.remaining == 0 {
                                self.finalize_page_probe_batch(batch);
                            } else {
                                self.page_probes.insert(batch_id, batch);
                            }
                        }
                    }
                    for batch_id in affected_fill_batches {
                        if let Some(mut batch) = self.fill_probes.remove(&batch_id) {
                            batch.remaining = batch.remaining.saturating_sub(1);
                            if batch.remaining == 0 {
                                self.finalize_fill_password_probe_batch(batch, &mut out);
                            } else {
                                self.fill_probes.insert(batch_id, batch);
                            }
                        }
                    }
                    for batch_id in affected_origin_batches {
                        if let Some(mut batch) = self.origin_probes.remove(&batch_id) {
                            batch.remaining = batch.remaining.saturating_sub(1);
                            if batch.remaining == 0 {
                                self.finalize_origin_probe_batch(batch);
                            } else {
                                self.origin_probes.insert(batch_id, batch);
                            }
                        }
                    }
                }
            }
            "Runtime.bindingCalled" => {
                if params.get("name").and_then(Value::as_str) == Some(WEBAUTHN_PROXY_BINDING)
                    && session_id.is_some()
                    && session_id == self.proxy_ext_session.as_deref()
                    && let Some(payload_str) = params.get("payload").and_then(Value::as_str)
                {
                    self.on_proxy_extension_event(payload_str, &mut out);
                }
            }
            "WebAuthn.credentialAdded" => {
                let cred = &params["credential"];
                let Some(cred_id) = cred["credentialId"].as_str() else {
                    return out;
                };
                if let Some(sid) = session_id
                    && self.known_replayed.get(sid).is_some_and(|set| {
                        set.contains(cred_id)
                            || set.iter().any(|k| credential_ids_match(k, cred_id))
                    })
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
                            out.push(self.add_credential_msg(&other_sid, &other_auth, &stored, true));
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
            CoordinatorCmd::ProbePage { query, reply } => {
                let active: Vec<(String, String)> = self
                    .session_order
                    .iter()
                    .filter_map(|sid| {
                        self.sessions
                            .get(sid)
                            .map(|s| (sid.clone(), s.target_id.clone()))
                    })
                    .collect();
                let targets: Vec<(String, String)> = if let Some(wanted_tid) = &query.target_id {
                    if let Some(found) = active.iter().find(|(_, tid)| tid == wanted_tid) {
                        vec![found.clone()]
                    } else if self.detached_targets.contains(wanted_tid)
                        || (self.targets_ready && !active.is_empty())
                    {
                        let _ = reply.send(Ok(PageProbeOutcome::TargetClosed));
                        return out;
                    } else {
                        let _ = reply.send(Err(
                            "Browser Box Chrome CDP session is reconnecting.".into(),
                        ));
                        return out;
                    }
                } else {
                    if active.is_empty() {
                        let _ = reply.send(Err(
                            "No browser tab is currently open in the Browser Box.".into(),
                        ));
                        return out;
                    }
                    if let Some(idx) = query.tab_index
                        && let Some(chosen) = active.get(idx as usize)
                    {
                        vec![chosen.clone()]
                    } else {
                        active
                    }
                };
                let batch_id = self.next_batch;
                self.next_batch += 1;
                let fallback = targets.last().map(|(sid, _)| sid.clone()).unwrap_or_default();
                let remaining = targets.len();
                let expression = page_probe_expression(&query);
                self.page_probes.insert(
                    batch_id,
                    PageProbeBatch {
                        reply,
                        remaining,
                        candidates: Vec::with_capacity(remaining),
                        fallback,
                        wanted_target_id: query.target_id,
                    },
                );
                for (sid, tid) in targets {
                    let (id, msg) = self.send_cmd(
                        Some(&sid),
                        "Runtime.evaluate",
                        json!({
                            "expression": expression,
                            "returnByValue": true
                        }),
                    );
                    self.pending.insert(
                        id,
                        PendingRequest::ProbePage {
                            batch_id,
                            session_id: sid,
                            target_id: tid,
                        },
                    );
                    out.push(msg);
                }
            }
            CoordinatorCmd::FillPassword { req, reply } => {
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
                if let Some(idx) = req.tab_index {
                    let Some(chosen) = active.get(idx as usize) else {
                        let _ = reply.send(Err(format!(
                            "Tab index {idx} does not exist in the Browser Box."
                        )));
                        return out;
                    };
                    self.send_fill_password(chosen, req, reply, &mut out);
                    return out;
                }
                if active.len() == 1 {
                    self.send_fill_password(&active[0], req, reply, &mut out);
                    return out;
                }
                let batch_id = self.next_batch;
                self.next_batch += 1;
                let fallback = active.last().cloned().unwrap_or_default();
                let remaining = active.len();
                self.fill_probes.insert(
                    batch_id,
                    FillPasswordProbeBatch {
                        req,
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
                            "expression": "({visible: document.visibilityState === 'visible', focused: typeof document.hasFocus === 'function' ? document.hasFocus() : false, origin: String(location.origin)})",
                            "returnByValue": true
                        }),
                    );
                    self.pending.insert(
                        id,
                        PendingRequest::ProbeFillPassword {
                            batch_id,
                            session_id: sid,
                        },
                    );
                    out.push(msg);
                }
            }
            CoordinatorCmd::Tabs { reply } => {
                // Before Chrome has named every open tab, one that is missing here is not a closed one.
                let _ = reply.send(if self.targets_ready { self.tabs() } else { Vec::new() });
            }
            CoordinatorCmd::Call { session, method, params, reply } => {
                if self.sessions.contains_key(&session) || self.frames.contains_key(&session) {
                    let (id, msg) = self.send_cmd(Some(&session), method, params);
                    self.pending.insert(id, PendingRequest::Call(reply));
                    out.push(msg);
                } else {
                    let _ = reply.send(Err("That part of the page is gone.".to_string()));
                }
            }
            CoordinatorCmd::EvaluateIn { session, expression, reply } => {
                // An answer that never came (a closed tab) is not waited for once its caller gave up.
                self.evals.retain(|_, batch| !batch.reply.is_closed());
                let tabs: Vec<String> = self
                    .session_order
                    .iter()
                    .filter(|sid| self.sessions.contains_key(*sid))
                    .filter(|sid| session.as_ref().is_none_or(|wanted| wanted == *sid))
                    .cloned()
                    .collect();
                if tabs.is_empty() {
                    let _ = reply.send(Err(
                        "No browser tab is currently open in the Browser Box.".into(),
                    ));
                    return out;
                }
                let batch_id = self.next_batch;
                self.next_batch += 1;
                for (index, sid) in tabs.iter().enumerate() {
                    let (id, msg) = self.send_cmd(
                        Some(sid),
                        "Runtime.evaluate",
                        json!({ "expression": expression, "returnByValue": true, "userGesture": true }),
                    );
                    self.pending.insert(id, PendingRequest::EvaluateIn { batch_id, index });
                    out.push(msg);
                }
                let unread = || Err("The page did not answer.".to_string());
                self.evals.insert(batch_id, EvalBatch {
                    reply,
                    remaining: tabs.len(),
                    answers: tabs.into_iter().map(|sid| (sid, unread())).collect(),
                });
            }
            CoordinatorCmd::StartIphoneCeremony { ttl_ms, reply } => {
                let timed_out_msgs = self.check_phase_timeouts();
                out.extend(timed_out_msgs);
                let expired_msgs = self.check_ceremony_expiry();
                out.extend(expired_msgs);
                if self.start_phase.is_some()
                    || self.complete_phase.is_some()
                    || self.cancel_phase.is_some()
                {
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: self.ceremony.state,
                        message: "An iPhone WebAuthn ceremony transition is already in progress."
                            .into(),
                    }));
                    return out;
                }
                if self.ceremony.state.is_active() {
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: self.ceremony.state,
                        message:
                            "An iPhone WebAuthn ceremony is already active for this Browser Box."
                                .into(),
                    }));
                    return out;
                }
                let ceremony_id = match random_id() {
                    Ok(id) => id,
                    Err(why) => {
                        let _ = reply.send(Err(IphoneOpFailure {
                            state: self.ceremony.state,
                            message: why,
                        }));
                        return out;
                    }
                };
                let expires_at_ms =
                    now_ms().saturating_add(i64::try_from(ttl_ms).unwrap_or(120_000));
                let deadline_ms = self.phase_deadline_ms();
                if self.proxy_ext_session.is_some() {
                    self.proceed_start_disable_virtual_auth(
                        ceremony_id,
                        expires_at_ms,
                        deadline_ms,
                        reply,
                        &mut out,
                    );
                } else {
                    let (load_id, load_msg) = self.send_cmd(
                        None,
                        "Extensions.loadUnpacked",
                        json!({ "path": WEBAUTHN_PROXY_EXT_PATH }),
                    );
                    self.pending.insert(
                        load_id,
                        PendingRequest::LoadProxyExtension {
                            ceremony_id: ceremony_id.clone(),
                        },
                    );
                    self.start_phase = Some(IphoneStartPhase::WaitingForExtLoad {
                        ceremony_id,
                        expires_at_ms,
                        deadline_ms,
                        reply,
                    });
                    out.push(load_msg);
                }
            }
            CoordinatorCmd::GetIphoneCeremonyStatus { reply } => {
                let timed_out_msgs = self.check_phase_timeouts();
                out.extend(timed_out_msgs);
                let expired_msgs = self.check_ceremony_expiry();
                out.extend(expired_msgs);
                let _ = reply.send(self.ceremony.clone());
            }
            CoordinatorCmd::CompleteIphoneCeremony {
                ceremony_id,
                request_id,
                payload,
                reply,
            } => {
                let timed_out_msgs = self.check_phase_timeouts();
                out.extend(timed_out_msgs);
                let expired_msgs = self.check_ceremony_expiry();
                out.extend(expired_msgs);
                if self.ceremony.state == IphoneCeremonyState::Expired
                    && self.ceremony.ceremony_id.as_deref() == Some(ceremony_id.as_str())
                {
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: IphoneCeremonyState::Expired,
                        message: "WebAuthn iPhone ceremony has expired.".into(),
                    }));
                    return out;
                }
                if self.complete_phase.is_some() || self.cancel_phase.is_some() {
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: self.ceremony.state,
                        message: "WebAuthn iPhone ceremony completion is already in progress."
                            .into(),
                    }));
                    return out;
                }
                if self.ceremony.ceremony_id.as_deref() != Some(ceremony_id.as_str()) {
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: self.ceremony.state,
                        message: "Ceremony ID does not match the active ceremony.".into(),
                    }));
                    return out;
                }
                if self.ceremony.state != IphoneCeremonyState::RequestReady {
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: self.ceremony.state,
                        message: "No WebAuthn passkey request is currently pending.".into(),
                    }));
                    return out;
                }
                if self
                    .ceremony
                    .request
                    .as_ref()
                    .is_none_or(|r| r.request_id != request_id)
                {
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: self.ceremony.state,
                        message: "WebAuthn request_id does not match the pending request.".into(),
                    }));
                    return out;
                }
                let Some(ext_sid) = self.proxy_ext_session.clone() else {
                    self.restore_virtual_webauthn(&mut out);
                    self.ceremony.state = IphoneCeremonyState::Error;
                    self.ceremony.request = None;
                    self.active_request_target = None;
                    let msg = "WebAuthn proxy extension is not connected.".to_string();
                    self.ceremony.error = Some(msg.clone());
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: IphoneCeremonyState::Error,
                        message: msg,
                    }));
                    return out;
                };
                let (arg_val, final_state, error_note) = match payload {
                    IphoneCompletePayload::ResponseJson(response_json) => (
                        json!({ "requestId": request_id, "responseJson": response_json }),
                        IphoneCeremonyState::Completed,
                        None,
                    ),
                    IphoneCompletePayload::Error(err) => {
                        let note = if err.message.trim().is_empty() {
                            err.name.clone()
                        } else {
                            format!("{}: {}", err.name, err.message)
                        };
                        (
                            json!({
                                "requestId": request_id,
                                "error": { "name": err.name, "message": err.message }
                            }),
                            IphoneCeremonyState::Error,
                            Some(note),
                        )
                    }
                };
                let escaped = Self::escape_js_json(&arg_val);
                let (eval_id, eval_msg) = self.send_cmd(
                    Some(&ext_sid),
                    "Runtime.evaluate",
                    json!({
                        "expression": format!("globalThis.__swarmhubWebAuthnProxy.complete({escaped})"),
                        "returnByValue": true,
                        "awaitPromise": true
                    }),
                );
                self.pending.insert(
                    eval_id,
                    PendingRequest::CompleteProxyExt {
                        ceremony_id: ceremony_id.clone(),
                    },
                );
                self.complete_phase = Some(IphoneCompletePhase {
                    ceremony_id,
                    final_state,
                    error_note,
                    deadline_ms: self.phase_deadline_ms(),
                    reply,
                });
                out.push(eval_msg);
            }
            CoordinatorCmd::CancelIphoneCeremony { ceremony_id, reply } => {
                let timed_out_msgs = self.check_phase_timeouts();
                out.extend(timed_out_msgs);
                let expired_msgs = self.check_ceremony_expiry();
                out.extend(expired_msgs);
                if let Some(ref mut cancel_phase) = self.cancel_phase {
                    if let Some(ref wanted) = ceremony_id
                        && cancel_phase.ceremony_id.as_deref() != Some(wanted.as_str())
                    {
                        let _ = reply.send(Err(IphoneOpFailure {
                            state: self.ceremony.state,
                            message: "Ceremony ID does not match the active ceremony.".into(),
                        }));
                        return out;
                    }
                    // Coalesce concurrent cancel callers onto the in-flight detach rather than
                    // overwriting cancel_phase and dropping the first waiter.
                    cancel_phase.waiters.push(reply);
                    return out;
                }
                if let Some(ref complete_phase) = self.complete_phase {
                    if let Some(ref wanted) = ceremony_id
                        && complete_phase.ceremony_id != *wanted
                    {
                        let _ = reply.send(Err(IphoneOpFailure {
                            state: self.ceremony.state,
                            message: "Ceremony ID does not match the active ceremony.".into(),
                        }));
                        return out;
                    }
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: self.ceremony.state,
                        message: "WebAuthn iPhone ceremony completion is already in progress."
                            .into(),
                    }));
                    return out;
                }
                if let Some(phase) = self.start_phase.take() {
                    if let Some(ref wanted) = ceremony_id
                        && phase.ceremony_id() != wanted
                    {
                        self.start_phase = Some(phase);
                        let _ = reply.send(Err(IphoneOpFailure {
                            state: self.ceremony.state,
                            message: "Ceremony ID does not match the active ceremony.".into(),
                        }));
                        return out;
                    }
                    let cid = phase.ceremony_id().to_string();
                    self.pending.retain(|_, req| {
                        !matches!(
                            req,
                            PendingRequest::LoadProxyExtension { ceremony_id }
                                | PendingRequest::DisableVirtualAuth { ceremony_id, .. }
                                | PendingRequest::AttachProxyExt { ceremony_id }
                                if ceremony_id == &cid
                        )
                    });
                    phase.fail(IphoneOpFailure {
                        state: IphoneCeremonyState::Cancelled,
                        message: "WebAuthn iPhone ceremony cancelled.".into(),
                    });
                    self.ceremony.ceremony_id = Some(cid.clone());
                    self.ceremony.request = None;
                    self.ceremony.error = None;
                    self.active_request_target = None;
                    self.origin_probes.clear();
                    self.pending
                        .retain(|_, req| !matches!(req, PendingRequest::ProbeOrigin { .. }));
                    if let Some(ext_sid) = self.proxy_ext_session.clone() {
                        self.begin_cancel_detach(Some(cid), &ext_sid, reply, &mut out);
                    } else {
                        self.restore_virtual_webauthn(&mut out);
                        self.ceremony.state = IphoneCeremonyState::Cancelled;
                        let _ = reply.send(Ok(IphoneCeremonyState::Cancelled));
                    }
                    return out;
                }
                if !self.ceremony.state.is_active() {
                    if self.virtual_webauthn_paused {
                        self.restore_virtual_webauthn(&mut out);
                    }
                    let _ = reply.send(Ok(self.ceremony.state));
                    return out;
                }
                if let Some(ref wanted) = ceremony_id
                    && self.ceremony.ceremony_id.as_deref() != Some(wanted.as_str())
                {
                    let _ = reply.send(Err(IphoneOpFailure {
                        state: self.ceremony.state,
                        message: "Ceremony ID does not match the active ceremony.".into(),
                    }));
                    return out;
                }
                self.active_request_target = None;
                self.origin_probes.clear();
                self.pending
                    .retain(|_, req| !matches!(req, PendingRequest::ProbeOrigin { .. }));
                if let Some(ext_sid) = self.proxy_ext_session.clone() {
                    let active_cid = self.ceremony.ceremony_id.clone();
                    self.begin_cancel_detach(active_cid, &ext_sid, reply, &mut out);
                } else {
                    self.restore_virtual_webauthn(&mut out);
                    self.ceremony.state = IphoneCeremonyState::Cancelled;
                    self.ceremony.request = None;
                    self.ceremony.error = None;
                    let _ = reply.send(Ok(IphoneCeremonyState::Cancelled));
                }
            }
            CoordinatorCmd::AbortTimedOutTransition { kind } => match kind {
                IphoneTransitionKind::Start => {
                    if self
                        .start_phase
                        .as_ref()
                        .is_some_and(IphoneStartPhase::reply_is_closed)
                    {
                        self.abort_start_phase(
                            "Timed out starting iPhone WebAuthn ceremony.",
                            &mut out,
                        );
                    }
                }
                IphoneTransitionKind::Complete => {
                    if self
                        .complete_phase
                        .as_ref()
                        .is_some_and(|p| p.reply.is_closed())
                    {
                        self.abort_complete_phase(
                            "Timed out completing iPhone WebAuthn ceremony.",
                            &mut out,
                        );
                    }
                }
                IphoneTransitionKind::Cancel => {
                    if self
                        .cancel_phase
                        .as_ref()
                        .is_some_and(IphoneCancelPhase::all_waiters_closed)
                    {
                        self.abort_cancel_phase(
                            "Timed out cancelling iPhone WebAuthn ceremony.",
                            &mut out,
                        );
                    }
                }
            },
        }
        out
    }

    fn escape_js_json(val: &Value) -> String {
        serde_json::to_string(val)
            .unwrap_or_else(|_| "{}".to_string())
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029")
    }

    fn extract_eval_ok(msg: &Value) -> Result<(), String> {
        if let Some(err) = msg.get("error") {
            return Err(err["message"]
                .as_str()
                .unwrap_or("WebAuthn proxy extension CDP error.")
                .to_string());
        }
        if let Some(exc) = msg.pointer("/result/exceptionDetails") {
            let text = exc
                .pointer("/exception/description")
                .or_else(|| exc.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("WebAuthn proxy extension threw an exception.");
            return Err(text.to_string());
        }
        let val = msg.pointer("/result/result/value");
        if val.and_then(|v| v.get("ok")).and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            let reason = val
                .and_then(|v| v.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("WebAuthn proxy extension command failed.");
            Err(reason.to_string())
        }
    }

    fn origin_from_url(raw: &str) -> Option<String> {
        let url = reqwest::Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let origin = url.origin().ascii_serialization();
        (origin != "null").then_some(origin)
    }

    fn host_matches_rp_id(origin: &str, rp_id: &str) -> bool {
        if rp_id.is_empty() {
            return false;
        }
        let Ok(url) = reqwest::Url::parse(origin) else {
            return false;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        let rp = rp_id.to_ascii_lowercase();
        host == rp || host.ends_with(&format!(".{rp}"))
    }

    fn begin_cancel_detach(
        &mut self,
        ceremony_id: Option<String>,
        ext_sid: &str,
        reply: oneshot::Sender<Result<IphoneCeremonyState, IphoneOpFailure>>,
        out: &mut Vec<Value>,
    ) {
        self.next_cancel_id += 1;
        let cancel_id = self.next_cancel_id;
        let (eval_id, eval_msg) = self.send_cmd(
            Some(ext_sid),
            "Runtime.evaluate",
            json!({
                "expression": "globalThis.__swarmhubWebAuthnProxy.detach()",
                "returnByValue": true,
                "awaitPromise": true
            }),
        );
        self.pending.insert(
            eval_id,
            PendingRequest::DetachProxyExtForCancel { cancel_id },
        );
        self.cancel_phase = Some(IphoneCancelPhase {
            cancel_id,
            ceremony_id,
            deadline_ms: self.phase_deadline_ms(),
            waiters: vec![reply],
        });
        out.push(eval_msg);
    }

    fn send_best_effort_detach(&mut self, out: &mut Vec<Value>) {
        if let Some(ext_sid) = self.proxy_ext_session.clone() {
            let (eval_id, eval_msg) = self.send_cmd(
                Some(&ext_sid),
                "Runtime.evaluate",
                json!({
                    "expression": "globalThis.__swarmhubWebAuthnProxy.detach()",
                    "returnByValue": true,
                    "awaitPromise": true
                }),
            );
            self.pending
                .insert(eval_id, PendingRequest::DetachProxyExtBestEffort);
            out.push(eval_msg);
        }
    }

    fn abort_start_phase(&mut self, reason: &str, out: &mut Vec<Value>) {
        let Some(phase) = self.start_phase.take() else {
            return;
        };
        let cid = phase.ceremony_id().to_string();
        let expires_at_ms = phase.expires_at_ms();
        let was_attaching = matches!(&phase, IphoneStartPhase::AttachingProxy { .. });
        self.pending.retain(|_, req| {
            !matches!(
                req,
                PendingRequest::LoadProxyExtension { ceremony_id }
                    | PendingRequest::DisableVirtualAuth { ceremony_id, .. }
                    | PendingRequest::AttachProxyExt { ceremony_id }
                    if ceremony_id == &cid
            )
        });
        if was_attaching {
            self.send_best_effort_detach(out);
        }
        self.restore_virtual_webauthn(out);
        self.active_request_target = None;
        self.origin_probes.clear();
        self.pending
            .retain(|_, req| !matches!(req, PendingRequest::ProbeOrigin { .. }));
        self.ceremony = IphoneCeremonyStatus {
            ceremony_id: Some(cid),
            state: IphoneCeremonyState::Error,
            expires_at_ms: Some(expires_at_ms),
            request: None,
            error: Some(reason.to_string()),
        };
        phase.fail(IphoneOpFailure {
            state: IphoneCeremonyState::Error,
            message: reason.to_string(),
        });
    }

    fn abort_complete_phase(&mut self, reason: &str, out: &mut Vec<Value>) {
        let Some(phase) = self.complete_phase.take() else {
            return;
        };
        let cid = phase.ceremony_id.clone();
        self.pending.retain(|_, req| {
            !matches!(req, PendingRequest::CompleteProxyExt { ceremony_id } if ceremony_id == &cid)
        });
        self.send_best_effort_detach(out);
        self.restore_virtual_webauthn(out);
        self.active_request_target = None;
        self.origin_probes.clear();
        self.pending
            .retain(|_, req| !matches!(req, PendingRequest::ProbeOrigin { .. }));
        self.ceremony.state = IphoneCeremonyState::Error;
        self.ceremony.request = None;
        self.ceremony.error = Some(reason.to_string());
        let _ = phase.reply.send(Err(IphoneOpFailure {
            state: IphoneCeremonyState::Error,
            message: reason.to_string(),
        }));
    }

    fn abort_cancel_phase(&mut self, reason: &str, out: &mut Vec<Value>) {
        let Some(phase) = self.cancel_phase.take() else {
            return;
        };
        let cancel_id = phase.cancel_id;
        self.pending.retain(|_, req| {
            !matches!(req, PendingRequest::DetachProxyExtForCancel { cancel_id: id } if *id == cancel_id)
        });
        self.restore_virtual_webauthn(out);
        self.active_request_target = None;
        self.origin_probes.clear();
        self.pending
            .retain(|_, req| !matches!(req, PendingRequest::ProbeOrigin { .. }));
        self.ceremony.state = IphoneCeremonyState::Error;
        self.ceremony.request = None;
        self.ceremony.error = Some(reason.to_string());
        phase.finish(Err(IphoneOpFailure {
            state: IphoneCeremonyState::Error,
            message: reason.to_string(),
        }));
    }

    pub(crate) fn check_phase_timeouts(&mut self) -> Vec<Value> {
        self.check_phase_timeouts_at(now_ms())
    }

    pub(crate) fn check_phase_timeouts_at(&mut self, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        if self
            .start_phase
            .as_ref()
            .is_some_and(|p| now >= p.deadline_ms())
        {
            self.abort_start_phase("Timed out starting iPhone WebAuthn ceremony.", &mut out);
        }
        if self
            .complete_phase
            .as_ref()
            .is_some_and(|p| now >= p.deadline_ms)
        {
            self.abort_complete_phase("Timed out completing iPhone WebAuthn ceremony.", &mut out);
        }
        if self
            .cancel_phase
            .as_ref()
            .is_some_and(|p| now >= p.deadline_ms)
        {
            self.abort_cancel_phase("Timed out cancelling iPhone WebAuthn ceremony.", &mut out);
        }
        out
    }

    fn proceed_start_disable_virtual_auth(
        &mut self,
        ceremony_id: String,
        expires_at_ms: i64,
        deadline_ms: i64,
        reply: oneshot::Sender<Result<IphoneCeremonyStarted, IphoneOpFailure>>,
        out: &mut Vec<Value>,
    ) {
        self.virtual_webauthn_paused = true;
        self.known_replayed.clear();
        self.pending.retain(|_, req| {
            !matches!(
                req,
                PendingRequest::AddVirtualAuth { .. } | PendingRequest::AddCredential { .. }
            )
        });
        let sids: Vec<String> = self
            .session_order
            .iter()
            .filter(|sid| self.sessions.contains_key(*sid))
            .cloned()
            .collect();
        if sids.is_empty() {
            self.proceed_start_attach_proxy(ceremony_id, expires_at_ms, deadline_ms, reply, out);
            return;
        }
        let remaining = sids.len();
        for sid in sids {
            if let Some(session) = self.sessions.get_mut(&sid) {
                session.authenticator_id = None;
            }
            let (id, msg) = self.send_cmd(Some(&sid), "WebAuthn.disable", json!({}));
            self.pending.insert(
                id,
                PendingRequest::DisableVirtualAuth {
                    session_id: sid,
                    ceremony_id: ceremony_id.clone(),
                },
            );
            out.push(msg);
        }
        self.start_phase = Some(IphoneStartPhase::DisablingVirtualAuth {
            ceremony_id,
            expires_at_ms,
            deadline_ms,
            remaining,
            reply,
        });
    }

    fn proceed_start_attach_proxy(
        &mut self,
        ceremony_id: String,
        expires_at_ms: i64,
        deadline_ms: i64,
        reply: oneshot::Sender<Result<IphoneCeremonyStarted, IphoneOpFailure>>,
        out: &mut Vec<Value>,
    ) {
        let Some(ext_sid) = self.proxy_ext_session.clone() else {
            self.restore_virtual_webauthn(out);
            let msg = "WebAuthn proxy extension is not connected.".to_string();
            self.ceremony = IphoneCeremonyStatus {
                ceremony_id: Some(ceremony_id),
                state: IphoneCeremonyState::Error,
                expires_at_ms: Some(expires_at_ms),
                request: None,
                error: Some(msg.clone()),
            };
            let _ = reply.send(Err(IphoneOpFailure {
                state: IphoneCeremonyState::Error,
                message: msg,
            }));
            return;
        };
        let (eval_id, eval_msg) = self.send_cmd(
            Some(&ext_sid),
            "Runtime.evaluate",
            json!({
                "expression": "globalThis.__swarmhubWebAuthnProxy.attach()",
                "returnByValue": true,
                "awaitPromise": true
            }),
        );
        self.pending.insert(
            eval_id,
            PendingRequest::AttachProxyExt {
                ceremony_id: ceremony_id.clone(),
            },
        );
        self.start_phase = Some(IphoneStartPhase::AttachingProxy {
            ceremony_id,
            expires_at_ms,
            deadline_ms,
            reply,
        });
        out.push(eval_msg);
    }

    fn restore_virtual_webauthn(&mut self, out: &mut Vec<Value>) {
        if !self.virtual_webauthn_paused {
            return;
        }
        self.virtual_webauthn_paused = false;
        let sids: Vec<String> = self
            .session_order
            .iter()
            .filter(|sid| self.sessions.contains_key(*sid))
            .cloned()
            .collect();
        for sid in sids {
            if let Some(session) = self.sessions.get_mut(&sid) {
                session.authenticator_id = None;
                session.tried_without_ctap2_version = false;
            }
            self.known_replayed.remove(&sid);
            let (_, enable_msg) =
                self.send_cmd(Some(&sid), "WebAuthn.enable", json!({ "enableUI": false }));
            out.push(enable_msg);
            let (add_id, add_msg) = self.send_cmd(
                Some(&sid),
                "WebAuthn.addVirtualAuthenticator",
                Self::add_virtual_auth_params(true),
            );
            self.pending.insert(
                add_id,
                PendingRequest::AddVirtualAuth {
                    session_id: sid.clone(),
                },
            );
            out.push(add_msg);
        }
    }

    pub(crate) fn check_ceremony_expiry(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        if self.complete_phase.is_some() || self.cancel_phase.is_some() {
            return out;
        }
        let Some(exp_ms) = self.active_ceremony_expires_at_ms() else {
            return out;
        };
        if now_ms() < exp_ms {
            return out;
        }
        self.active_request_target = None;
        self.origin_probes.clear();
        self.pending
            .retain(|_, req| !matches!(req, PendingRequest::ProbeOrigin { .. }));
        self.ceremony.state = IphoneCeremonyState::Expired;
        self.ceremony.request = None;
        self.ceremony.error = None;
        if let Some(ext_sid) = self.proxy_ext_session.clone() {
            let (eval_id, eval_msg) = self.send_cmd(
                Some(&ext_sid),
                "Runtime.evaluate",
                json!({
                    "expression": "globalThis.__swarmhubWebAuthnProxy.detach()",
                    "returnByValue": true,
                    "awaitPromise": true
                }),
            );
            self.pending
                .insert(eval_id, PendingRequest::DetachProxyExtForExpire);
            out.push(eval_msg);
        } else {
            self.restore_virtual_webauthn(&mut out);
        }
        out
    }

    fn on_proxy_extension_event(&mut self, payload_str: &str, out: &mut Vec<Value>) {
        let Ok(val) = serde_json::from_str::<Value>(payload_str) else {
            return;
        };
        let Some(event) = val.get("event").and_then(Value::as_str) else {
            return;
        };
        match event {
            "get_request" => {
                let expired_msgs = self.check_ceremony_expiry();
                out.extend(expired_msgs);
                if !self.ceremony.state.is_active()
                    || self.complete_phase.is_some()
                    || self.cancel_phase.is_some()
                {
                    return;
                }
                let Some(ceremony_id) = self.ceremony.ceremony_id.clone() else {
                    return;
                };
                let Some(request_id) = val.get("request_id").and_then(Value::as_i64) else {
                    return;
                };
                let kind = val
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("get")
                    .to_string();
                let request_details_json = val
                    .get("request_details_json")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mut rp_id = val
                    .get("rp_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let origin = val
                    .get("origin")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if rp_id.is_empty()
                    && !origin.is_empty()
                    && let Ok(parsed) = reqwest::Url::parse(&origin)
                    && let Some(host) = parsed.host_str()
                {
                    rp_id = host.to_string();
                }
                let mut req = IphoneWebAuthnRequest {
                    request_id,
                    kind,
                    request_details_json,
                    origin,
                    rp_id,
                };
                // Supersede any older in-flight origin probes so an out-of-order probe response
                // can never overwrite this newer get_request.
                self.latest_request_seq += 1;
                let request_seq = self.latest_request_seq;
                self.active_request_target = Some((ceremony_id.clone(), request_id, request_seq));
                self.origin_probes.clear();
                self.pending
                    .retain(|_, req| !matches!(req, PendingRequest::ProbeOrigin { .. }));
                if !req.origin.is_empty() {
                    self.ceremony.request = Some(req);
                    self.ceremony.state = IphoneCeremonyState::RequestReady;
                    return;
                }
                let active: Vec<String> = self
                    .session_order
                    .iter()
                    .filter(|sid| self.sessions.contains_key(*sid))
                    .cloned()
                    .collect();
                if active.is_empty() {
                    if !req.rp_id.is_empty() {
                        req.origin = format!("https://{}", req.rp_id);
                    }
                    self.ceremony.request = Some(req);
                    self.ceremony.state = IphoneCeremonyState::RequestReady;
                    return;
                }
                self.ceremony.request = None;
                self.ceremony.state = IphoneCeremonyState::WaitingForRequest;
                let batch_id = self.next_batch;
                self.next_batch += 1;
                let remaining = active.len();
                self.origin_probes.insert(
                    batch_id,
                    OriginProbeBatch {
                        ceremony_id,
                        request_seq,
                        request: req,
                        remaining,
                        candidates: Vec::with_capacity(remaining),
                    },
                );
                for sid in active {
                    let (id, msg) = self.send_cmd(
                        Some(&sid),
                        "Runtime.evaluate",
                        json!({
                            "expression": "({visible: document.visibilityState === 'visible', focused: typeof document.hasFocus === 'function' ? document.hasFocus() : false, origin: String(location.origin || '')})",
                            "returnByValue": true
                        }),
                    );
                    self.pending.insert(
                        id,
                        PendingRequest::ProbeOrigin {
                            batch_id,
                            session_id: sid,
                        },
                    );
                    out.push(msg);
                }
            }
            "request_canceled" => {
                let Some(request_id) = val.get("request_id").and_then(Value::as_i64) else {
                    return;
                };
                self.origin_probes
                    .retain(|_, b| b.request.request_id != request_id);
                if self
                    .active_request_target
                    .as_ref()
                    .is_some_and(|(_, rid, _)| *rid == request_id)
                {
                    self.active_request_target = None;
                }
                if self
                    .ceremony
                    .request
                    .as_ref()
                    .is_some_and(|r| r.request_id == request_id)
                {
                    self.ceremony.request = None;
                    if self.ceremony.state == IphoneCeremonyState::RequestReady {
                        self.ceremony.state = IphoneCeremonyState::WaitingForRequest;
                    }
                }
            }
            _ => {}
        }
    }

    fn finalize_origin_probe_batch(&mut self, mut batch: OriginProbeBatch) {
        if !self.ceremony.state.is_active()
            || self.complete_phase.is_some()
            || self.cancel_phase.is_some()
            || self.ceremony.ceremony_id.as_deref() != Some(batch.ceremony_id.as_str())
        {
            return;
        }
        let matches_latest = self.active_request_target.as_ref().is_some_and(|(cid, rid, seq)| {
            cid == &batch.ceremony_id
                && *rid == batch.request.request_id
                && *seq == batch.request_seq
        });
        if !matches_latest {
            return;
        }
        let rp_id = batch.request.rp_id.clone();
        let chosen = batch
            .candidates
            .iter()
            .find(|(_, vis, foc, orig)| *vis && *foc && Self::host_matches_rp_id(orig, &rp_id))
            .or_else(|| {
                batch
                    .candidates
                    .iter()
                    .find(|(_, vis, _, orig)| *vis && Self::host_matches_rp_id(orig, &rp_id))
            })
            .or_else(|| {
                batch
                    .candidates
                    .iter()
                    .find(|(_, _, _, orig)| Self::host_matches_rp_id(orig, &rp_id))
            })
            .or_else(|| batch.candidates.iter().find(|(_, vis, foc, _)| *vis && *foc))
            .or_else(|| batch.candidates.iter().find(|(_, vis, _, _)| *vis))
            .or_else(|| batch.candidates.last())
            .map(|(_, _, _, orig)| orig.clone())
            .or_else(|| {
                self.session_order
                    .iter()
                    .rev()
                    .filter_map(|sid| self.sessions.get(sid))
                    .filter_map(|s| Self::origin_from_url(&s.url))
                    .find(|orig| Self::host_matches_rp_id(orig, &rp_id))
            })
            .or_else(|| (!rp_id.is_empty()).then(|| format!("https://{rp_id}")))
            .unwrap_or_default();
        batch.request.origin = chosen;
        if batch.request.rp_id.is_empty()
            && let Ok(parsed) = reqwest::Url::parse(&batch.request.origin)
            && let Some(host) = parsed.host_str()
        {
            batch.request.rp_id = host.to_string();
        }
        self.ceremony.request = Some(batch.request);
        self.ceremony.state = IphoneCeremonyState::RequestReady;
    }

    fn finalize_page_probe_batch(&mut self, batch: PageProbeBatch) {
        if batch.candidates.is_empty() {
            if batch
                .wanted_target_id
                .as_ref()
                .is_some_and(|tid| self.detached_targets.contains(tid))
            {
                let _ = batch.reply.send(Ok(PageProbeOutcome::TargetClosed));
            } else {
                let _ = batch
                    .reply
                    .send(Err("Page is navigating or unavailable.".into()));
            }
            return;
        }
        let chosen_idx = batch
            .candidates
            .iter()
            .position(|c| c.visible && c.focused)
            .or_else(|| batch.candidates.iter().position(|c| c.visible))
            .or_else(|| {
                batch
                    .candidates
                    .iter()
                    .position(|c| c.session_id == batch.fallback)
            })
            .unwrap_or(0);
        let mut candidates = batch.candidates;
        let chosen = candidates.swap_remove(chosen_idx);
        let _ = batch.reply.send(Ok(PageProbeOutcome::Tab(chosen.snapshot)));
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

    fn send_fill_password(
        &mut self,
        session_id: &str,
        req: super::vault_fill::PasswordFillRequest,
        reply: oneshot::Sender<Result<super::vault_fill::PasswordFillOutcome, String>>,
        out: &mut Vec<Value>,
    ) {
        let expression = super::vault_fill::password_fill_expression(&req);
        let secret = req.secret;
        let (id, msg) = self.send_cmd(
            Some(session_id),
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "userGesture": true
            }),
        );
        self.pending
            .insert(id, PendingRequest::FillPassword { reply, secret });
        out.push(msg);
    }

    fn finalize_fill_password_probe_batch(
        &mut self,
        batch: FillPasswordProbeBatch,
        out: &mut Vec<Value>,
    ) {
        // Its caller was told that it timed out: a hung tab that answers now must not get the secret.
        if batch.reply.is_closed() {
            return;
        }
        // While the browser tool is attached, every tab says that it is visible and focused. The first to answer
        // can then be another site's page, so nothing is guessed.
        let current = |sid: &str| {
            batch.candidates.iter().find(|(s, vis, foc, _)| s == sid && *vis && *foc && self.sessions.contains_key(s))
        };
        let claims: Vec<String> = self
            .session_order
            .iter()
            .filter(|sid| self.sessions.contains_key(*sid))
            .enumerate()
            .filter_map(|(index, sid)| current(sid).map(|(_, _, _, origin)| format!("{index}: {origin}")))
            .collect();
        if claims.len() > 1 {
            let _ = batch.reply.send(Err(format!(
                "Could not tell which open tab is the current one, so nothing was filled. Pass tab_index: {}.",
                claims.join(", ")
            )));
            return;
        }
        let chosen = batch
            .candidates
            .iter()
            .find(|(sid, vis, foc, _)| *vis && *foc && self.sessions.contains_key(sid))
            .or_else(|| {
                batch
                    .candidates
                    .iter()
                    .find(|(sid, vis, _, _)| *vis && self.sessions.contains_key(sid))
            })
            .map(|(sid, _, _, _)| sid.clone())
            .or_else(|| {
                self.sessions
                    .contains_key(&batch.fallback)
                    .then_some(batch.fallback)
            })
            .or_else(|| {
                batch
                    .candidates
                    .iter()
                    .map(|(sid, _, _, _)| sid)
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
        self.send_fill_password(&chosen, batch.req, batch.reply, out);
    }

    fn fail_pending(&mut self, reason: &str) {
        for (_, req) in self.pending.drain() {
            match req {
                PendingRequest::TypeTotp(reply) => {
                    let _ = reply.send(Err(reason.to_string()));
                }
                PendingRequest::FillPassword { reply, .. } => {
                    let _ = reply.send(Err(reason.to_string()));
                }
                PendingRequest::Call(reply) => {
                    let _ = reply.send(Err(reason.to_string()));
                }
                _ => {}
            }
        }
        for (_, batch) in self.probes.drain() {
            let _ = batch.reply.send(Err(reason.to_string()));
        }
        for (_, batch) in self.page_probes.drain() {
            let _ = batch.reply.send(Err(reason.to_string()));
        }
        for (_, batch) in self.fill_probes.drain() {
            let _ = batch.reply.send(Err(reason.to_string()));
        }
        for (_, batch) in self.evals.drain() {
            let _ = batch.reply.send(Err(reason.to_string()));
        }
        self.origin_probes.clear();
        self.active_request_target = None;
        let had_ceremony = self.ceremony.state.is_active()
            || self.start_phase.is_some()
            || self.complete_phase.is_some()
            || self.cancel_phase.is_some();
        if let Some(phase) = self.start_phase.take() {
            phase.fail(IphoneOpFailure {
                state: IphoneCeremonyState::Error,
                message: reason.to_string(),
            });
        }
        if let Some(phase) = self.complete_phase.take() {
            let _ = phase.reply.send(Err(IphoneOpFailure {
                state: IphoneCeremonyState::Error,
                message: reason.to_string(),
            }));
        }
        if let Some(phase) = self.cancel_phase.take() {
            phase.finish(Ok(IphoneCeremonyState::Cancelled));
            self.ceremony.state = IphoneCeremonyState::Cancelled;
            self.ceremony.request = None;
            self.ceremony.error = None;
        } else if had_ceremony {
            self.ceremony.state = IphoneCeremonyState::Error;
            self.ceremony.request = None;
            self.ceremony.error = Some(reason.to_string());
        }
        self.virtual_webauthn_paused = false;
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
pub(crate) async fn connect_via_docker(runtime: &Runtime, box_name: &str) -> Result<CdpStream, String> {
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
    if parsed.get("__bridge").and_then(Value::as_str) == Some("error") {
        let detail = parsed
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(format!("CDP bridge failed to connect to Chrome: {detail}"));
    }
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

/// Connects directly over WebSocket to an HTTP CDP endpoint (e.g. `http://127.0.0.1:9222`).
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
    active: watch::Receiver<bool>,
    ceremony_status: Arc<Mutex<IphoneCeremonyStatus>>,
}

pub(crate) struct PendingIphoneOp<T> {
    rx: oneshot::Receiver<Result<T, IphoneOpFailure>>,
    cmd_tx: mpsc::UnboundedSender<CoordinatorCmd>,
    kind: IphoneTransitionKind,
}

impl AuthenticatorHandle {
    pub(crate) fn is_active(&self) -> bool {
        *self.active.borrow()
    }

    pub(crate) fn subscribe_active(&self) -> watch::Receiver<bool> {
        self.active.clone()
    }

    pub(crate) fn cached_iphone_ceremony_status(&self) -> IphoneCeremonyStatus {
        self.ceremony_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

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

    pub(crate) fn request_probe_page(
        &self,
        query: PageProbeQuery,
    ) -> Result<oneshot::Receiver<Result<PageProbeOutcome, String>>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::ProbePage { query, reply: tx })
            .map_err(|_| "Browser Box Chrome CDP session is not connected.".to_string())?;
        Ok(rx)
    }

    pub(crate) fn request_fill_password(
        &self,
        req: super::vault_fill::PasswordFillRequest,
    ) -> Result<oneshot::Receiver<Result<super::vault_fill::PasswordFillOutcome, String>>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::FillPassword { req, reply: tx })
            .map_err(|_| "Browser Box Chrome CDP session is not connected.".to_string())?;
        Ok(rx)
    }

    pub(crate) fn request_evaluate(
        &self,
        session: Option<String>,
        expression: String,
    ) -> Result<oneshot::Receiver<Result<EvalAnswers, String>>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::EvaluateIn { session, expression, reply: tx })
            .map_err(|_| "Browser Box Chrome CDP session is not connected.".to_string())?;
        Ok(rx)
    }

    pub(crate) fn request_tabs(&self) -> Result<oneshot::Receiver<Vec<TabSessions>>, String> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::Tabs { reply })
            .map_err(|_| "Browser Box Chrome CDP session is not connected.".to_string())?;
        Ok(rx)
    }

    pub(crate) fn request_call(
        &self,
        session: String,
        method: &'static str,
        params: Value,
    ) -> Result<oneshot::Receiver<Result<Value, String>>, String> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::Call { session, method, params, reply })
            .map_err(|_| "Browser Box Chrome CDP session is not connected.".to_string())?;
        Ok(rx)
    }

    pub(crate) fn request_start_iphone_ceremony(
        &self,
        ttl_ms: u64,
    ) -> Result<PendingIphoneOp<IphoneCeremonyStarted>, IphoneOpFailure> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::StartIphoneCeremony { ttl_ms, reply: tx })
            .map_err(|_| IphoneOpFailure {
                state: self.cached_iphone_ceremony_status().state,
                message: "Browser Box Chrome CDP session is not connected.".to_string(),
            })?;
        Ok(PendingIphoneOp {
            rx,
            cmd_tx: self.cmd_tx.clone(),
            kind: IphoneTransitionKind::Start,
        })
    }

    pub(crate) fn request_iphone_ceremony_status(
        &self,
    ) -> Result<oneshot::Receiver<IphoneCeremonyStatus>, ()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::GetIphoneCeremonyStatus { reply: tx })
            .map_err(|_| ())?;
        Ok(rx)
    }

    pub(crate) fn request_complete_iphone_ceremony(
        &self,
        ceremony_id: String,
        request_id: i64,
        payload: IphoneCompletePayload,
    ) -> Result<PendingIphoneOp<IphoneCeremonyState>, IphoneOpFailure> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::CompleteIphoneCeremony {
                ceremony_id,
                request_id,
                payload,
                reply: tx,
            })
            .map_err(|_| IphoneOpFailure {
                state: self.cached_iphone_ceremony_status().state,
                message: "Browser Box Chrome CDP session is not connected.".to_string(),
            })?;
        Ok(PendingIphoneOp {
            rx,
            cmd_tx: self.cmd_tx.clone(),
            kind: IphoneTransitionKind::Complete,
        })
    }

    pub(crate) fn request_cancel_iphone_ceremony(
        &self,
        ceremony_id: Option<String>,
    ) -> Result<PendingIphoneOp<IphoneCeremonyState>, IphoneOpFailure> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoordinatorCmd::CancelIphoneCeremony {
                ceremony_id,
                reply: tx,
            })
            .map_err(|_| IphoneOpFailure {
                state: self.cached_iphone_ceremony_status().state,
                message: "Browser Box Chrome CDP session is not connected.".to_string(),
            })?;
        Ok(PendingIphoneOp {
            rx,
            cmd_tx: self.cmd_tx.clone(),
            kind: IphoneTransitionKind::Cancel,
        })
    }

    #[cfg(test)]
    pub(crate) async fn type_totp(&self, code: String) -> Result<(), String> {
        let rx = self.request_type_totp(code)?;
        await_type_totp(rx).await
    }
}

pub(crate) async fn await_start_iphone_ceremony(
    pending: PendingIphoneOp<IphoneCeremonyStarted>,
) -> Result<IphoneCeremonyStarted, IphoneOpFailure> {
    await_start_iphone_ceremony_with_timeout(pending, IPHONE_OP_TIMEOUT).await
}

pub(crate) async fn await_start_iphone_ceremony_with_timeout(
    pending: PendingIphoneOp<IphoneCeremonyStarted>,
    timeout: Duration,
) -> Result<IphoneCeremonyStarted, IphoneOpFailure> {
    let PendingIphoneOp { rx, cmd_tx, kind } = pending;
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => Err(IphoneOpFailure {
            state: IphoneCeremonyState::Error,
            message: "Browser Box Chrome CDP session disconnected.".to_string(),
        }),
        Err(_) => {
            let _ = cmd_tx.send(CoordinatorCmd::AbortTimedOutTransition { kind });
            Err(IphoneOpFailure {
                state: IphoneCeremonyState::Error,
                message: "Timed out starting iPhone WebAuthn ceremony.".to_string(),
            })
        }
    }
}

pub(crate) async fn await_iphone_ceremony_status(
    rx: oneshot::Receiver<IphoneCeremonyStatus>,
    fallback: IphoneCeremonyStatus,
) -> IphoneCeremonyStatus {
    tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(fallback)
}

pub(crate) async fn await_iphone_ceremony_state(
    pending: PendingIphoneOp<IphoneCeremonyState>,
) -> Result<IphoneCeremonyState, IphoneOpFailure> {
    await_iphone_ceremony_state_with_timeout(pending, IPHONE_OP_TIMEOUT).await
}

pub(crate) async fn await_iphone_ceremony_state_with_timeout(
    pending: PendingIphoneOp<IphoneCeremonyState>,
    timeout: Duration,
) -> Result<IphoneCeremonyState, IphoneOpFailure> {
    let PendingIphoneOp { rx, cmd_tx, kind } = pending;
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => Err(IphoneOpFailure {
            state: IphoneCeremonyState::Error,
            message: "Browser Box Chrome CDP session disconnected.".to_string(),
        }),
        Err(_) => {
            let _ = cmd_tx.send(CoordinatorCmd::AbortTimedOutTransition { kind });
            Err(IphoneOpFailure {
                state: IphoneCeremonyState::Error,
                message: "Timed out updating iPhone WebAuthn ceremony.".to_string(),
            })
        }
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

pub(crate) async fn await_probe_page(
    rx: oneshot::Receiver<Result<PageProbeOutcome, String>>,
) -> Result<PageProbeOutcome, String> {
    tokio::time::timeout(TYPE_PROBE_TIMEOUT + Duration::from_secs(2), rx)
        .await
        .map_err(|_| "Timed out inspecting Browser Box page state.".to_string())?
        .map_err(|_| "Browser Box Chrome CDP session disconnected.".to_string())?
}

pub(crate) async fn await_cdp<T>(rx: oneshot::Receiver<T>) -> Result<T, String> {
    tokio::time::timeout(TYPE_PROBE_TIMEOUT + Duration::from_secs(3), rx)
        .await
        .map_err(|_| "Timed out waiting for Browser Box.".to_string())?
        .map_err(|_| "Browser Box Chrome CDP session disconnected.".to_string())
}

pub(crate) async fn await_evaluate(
    rx: oneshot::Receiver<Result<EvalAnswers, String>>,
) -> Result<EvalAnswers, String> {
    tokio::time::timeout(TYPE_PROBE_TIMEOUT + Duration::from_secs(3), rx)
        .await
        .map_err(|_| "Timed out reading the page in Browser Box.".to_string())?
        .map_err(|_| "Browser Box Chrome CDP session disconnected.".to_string())?
}

pub(crate) async fn await_fill_password(
    rx: oneshot::Receiver<Result<super::vault_fill::PasswordFillOutcome, String>>,
) -> Result<super::vault_fill::PasswordFillOutcome, String> {
    tokio::time::timeout(TYPE_PROBE_TIMEOUT + Duration::from_secs(3), rx)
        .await
        .map_err(|_| "Timed out filling password field in Browser Box.".to_string())?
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
    spawn_authenticator_with_op_timeout(data, bot, connector, IPHONE_OP_TIMEOUT)
}

pub(crate) fn spawn_authenticator_with_op_timeout(
    data: PathBuf,
    bot: String,
    connector: CdpConnect,
    op_timeout: Duration,
) -> AuthenticatorHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<CoordinatorCmd>();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let (active_tx, active) = watch::channel(false);
    let ceremony_status = Arc::new(Mutex::new(IphoneCeremonyStatus::idle()));
    let ceremony_status_task = ceremony_status.clone();

    tokio::spawn(async move {
        let sync_status = |coord: &WebAuthnCoordinator| {
            *ceremony_status_task
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = coord.ceremony_status();
        };
        let mut last_connect_err: Option<String> = None;
        loop {
            let stream = tokio::select! {
                _ = &mut stop_rx => return,
                res = connector() => match res {
                    Ok(s) => {
                        if last_connect_err.take().is_some() {
                            eprintln!("Browser Box WebAuthn CDP connected for {bot}.");
                        }
                        s
                    }
                    Err(why) => {
                        if last_connect_err.as_deref() != Some(why.as_str()) {
                            eprintln!("Browser Box WebAuthn CDP connect error for {bot}: {why}");
                            last_connect_err = Some(why);
                        }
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
            coord.op_timeout = op_timeout;
            // Preserve terminal ceremony status across transient CDP reconnects while always
            // starting virtual WebAuthn unpaused on the fresh Chrome connection.
            {
                let prev = ceremony_status_task
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if !prev.state.is_active() {
                    coord.ceremony = prev;
                }
            }
            for msg in coord.on_connected() {
                if tx.send(msg).is_err() {
                    break;
                }
            }
            loop {
                let timer_sleep = coord.next_timer_deadline_ms().map(|deadline_ms| {
                    let rem_ms =
                        u64::try_from(deadline_ms.saturating_sub(now_ms()).max(0)).unwrap_or(0);
                    tokio::time::sleep(Duration::from_millis(rem_ms))
                });
                tokio::select! {
                    _ = &mut stop_rx => {
                        coord.fail_pending("Browser Box stopped.");
                        sync_status(&coord);
                        return;
                    }
                    _ = async {
                        if let Some(sleep) = timer_sleep {
                            sleep.await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        for out in coord.check_phase_timeouts() {
                            if tx.send(out).is_err() {
                                break;
                            }
                        }
                        for out in coord.check_ceremony_expiry() {
                            if tx.send(out).is_err() {
                                break;
                            }
                        }
                        sync_status(&coord);
                    }
                    msg = rx.recv() => {
                        let Some(msg) = msg else {
                            coord.fail_pending("Browser Box Chrome connection closed.");
                            sync_status(&coord);
                            break;
                        };
                        for out in coord.on_cdp_message(&msg) {
                            if tx.send(out).is_err() {
                                break;
                            }
                        }
                        sync_status(&coord);
                        let active = coord.sessions.values().any(|session| session.authenticator_id.is_some());
                        if *active_tx.borrow() != active {
                            active_tx.send_replace(active);
                        }
                    }
                    cmd = cmd_rx.recv() => {
                        let Some(cmd) = cmd else {
                            coord.fail_pending("Browser Box stopped.");
                            sync_status(&coord);
                            return;
                        };
                        for out in coord.on_command(cmd) {
                            if tx.send(out).is_err() {
                                break;
                            }
                        }
                        sync_status(&coord);
                    }
                }
            }
            active_tx.send_replace(false);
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
        active,
        ceremony_status,
    }
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
