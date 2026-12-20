//! Native WeChat runtime:
//! - Encrypted credential storage (SwarmHub Vault when configured, or workspace-private
//!   AES-256-GCM keyfile fallback with atomic 0o600 publish via hard_link; plaintext secrets
//!   are never stored in SQLite or logs).
//! - WeCom (Enterprise WeChat) API client (`GET /cgi-bin/gettoken`, `POST /cgi-bin/message/send`)
//!   and Official Account API client (`GET /cgi-bin/token?grant_type=client_credential`,
//!   `POST /cgi-bin/message/custom/send`) with in-memory access token caching and expiry margin.
//! - Constant-time SHA-1 callback signature verification (`signature` / `msg_signature` over
//!   sorted `[token, timestamp, nonce(, encrypt)]`) and XML/JSON inbound message parsing.
//! - Personal WeChat Browser Box bridge client (`mode = 'browser_bridge'`) supporting QR pairing,
//!   status polling (preserving QR while pairing), serialized message sync, and outbound sending.
//! - Inbound trigger emission (`triggers::fire_event` with `source = "wechat"`,
//!   dedupe `"wechat:<account_id>:<msg_id>"`) for enabled webhook triggers whose owning bot holds
//!   a read-capable WeChat grant.

use crate::{
    bots,
    history::{History, now},
    triggers,
    vault::Vault,
    wechat_bridge::{BuiltInWeChatBridge, WeChatUpstreamConfig, delete_persisted_session},
};
use base64::{
    Engine as _,
    alphabet::STANDARD as BASE64_STANDARD_ALPHABET,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    digest,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{OnceCell, watch};

pub(crate) const DEFAULT_WECOM_API_BASE: &str = "https://qyapi.weixin.qq.com";
pub(crate) const DEFAULT_OFFICIAL_API_BASE: &str = "https://api.weixin.qq.com";
const SECRETS_DIR_NAME: &str = "wechat-secrets";
const MASTER_KEY_FILE: &str = ".master.key";
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 20;
const BRIDGE_POLL_INTERVAL_SECS: u64 = 15;
const BRIDGE_PAIRING_POLL_INTERVAL_SECS: u64 = 2;
const DEFAULT_TOKEN_EXPIRES_SECS: i64 = 7200;
const TOKEN_EXPIRY_MARGIN_SECS: i64 = 120;

pub(crate) const BROWSER_BRIDGE_HINT: &str =
    "WeCom (Enterprise WeChat) and WeChat Official Accounts work natively via API credentials and signed callbacks. Personal WeChat accounts use the built-in local QR bridge (or an optional custom Bridge URL / SWARMHUB_WECHAT_BRIDGE_URL) for QR pairing, live sync, and sending.";

static MANAGERS: OnceLock<Mutex<HashMap<PathBuf, Arc<WeChatManager>>>> = OnceLock::new();

pub(crate) fn manager_for(history: &History) -> Arc<WeChatManager> {
    let key = history.file().to_path_buf();
    let registry = MANAGERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| {
            let wecom_base = std::env::var("SWARMHUB_WECOM_API_BASE")
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_WECOM_API_BASE.to_owned());
            let official_base = std::env::var("SWARMHUB_WECHAT_OFFICIAL_API_BASE")
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_OFFICIAL_API_BASE.to_owned());
            WeChatManager::new(history.clone(), wecom_base, official_base)
        })
        .clone()
}

#[cfg(test)]
pub(crate) fn register_manager_for_test(history: &History, mgr: Arc<WeChatManager>) {
    let registry = MANAGERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(history.file().to_path_buf(), mgr);
}

pub(crate) fn random_hex_id() -> String {
    let mut bytes = [0u8; 12];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return format!("wx{nanos:024x}");
    }
    let mut out = String::with_capacity(24);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn vault_key_for_account(account_id: &str) -> String {
    format!("wechat_account_{account_id}")
}

/// Encrypted secret payload stored in Vault or workspace-local AES-256-GCM file.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum AccountSecret {
    Wecom {
        corp_id: String,
        agent_id: i64,
        corp_secret: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        callback_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encoding_aes_key: Option<String>,
    },
    OfficialAccount {
        app_id: String,
        app_secret: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        callback_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encoding_aes_key: Option<String>,
    },
    BrowserBridge {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bridge_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token: Option<String>,
    },
}

/// Non-secret Browser Box bridge configuration persisted in `wechat_accounts.bridge_config_json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BridgeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_url: Option<String>,
    #[serde(default = "default_session_mode")]
    pub session_mode: String,
    #[serde(default)]
    pub has_session: bool,
}

fn default_session_mode() -> String {
    "browser_box".to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccessTokenInfo {
    pub access_token: String,
    pub expires_in_secs: i64,
}

#[derive(Clone, Debug)]
struct CachedAccessToken {
    access_token: String,
    expires_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IngestMessage {
    pub id: String,
    pub chat_id: String,
    pub chat_type: String,
    pub chat_title: String,
    pub is_group: bool,
    pub sender_id: String,
    pub sender_name: String,
    pub from_me: bool,
    pub body: String,
    pub media_type: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub timestamp_ms: i64,
    pub raw_json: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UpsertOutcome {
    pub stored: bool,
    pub inserted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SendError {
    NotSent(String),
    Unconfirmed(String),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct LiveState {
    pub status: String,
    pub last_error: Option<String>,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyncOutcome {
    pub synced_messages: usize,
    pub triggered_events: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BridgeStartOutcome {
    pub status: String,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
    pub display_name: Option<String>,
    pub account_handle: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WebhookBatch {
    pub destination: Option<String>,
    pub messages: Vec<IngestMessage>,
}

// ---------------------------------------------------------------------------
// Constant-time SHA-1 callback signature verification (WeCom / Official Account)
// ---------------------------------------------------------------------------

/// Computes lowercase hex SHA-1 over lexicographically sorted `[token, timestamp, nonce]`
/// (plus optional `encrypt_or_echostr` when validating `msg_signature`).
pub(crate) fn compute_callback_signature(
    token: &str,
    timestamp: &str,
    nonce: &str,
    encrypt_or_echostr: Option<&str>,
) -> String {
    let mut parts: Vec<&str> = vec![token, timestamp, nonce];
    if let Some(extra) = encrypt_or_echostr {
        parts.push(extra);
    }
    parts.sort_unstable();
    let joined = parts.concat();
    let hash = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, joined.as_bytes());
    let mut hex = String::with_capacity(hash.as_ref().len() * 2);
    for b in hash.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Verifies a WeCom / Official Account callback SHA-1 signature in constant time.
pub(crate) fn verify_callback_signature(
    token: &str,
    timestamp: &str,
    nonce: &str,
    encrypt_or_echostr: Option<&str>,
    provided_signature: &str,
) -> bool {
    let token = token.trim();
    let timestamp = timestamp.trim();
    let nonce = nonce.trim();
    let provided = provided_signature.trim().to_ascii_lowercase();
    if token.is_empty() || timestamp.is_empty() || nonce.is_empty() || provided.len() != 40 {
        return false;
    }
    if !provided.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let expected = compute_callback_signature(token, timestamp, nonce, encrypt_or_echostr);
    constant_time_eq(expected.as_bytes(), provided.as_bytes())
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    diff == 0
}

/// Extracts `<Encrypt>` from XML or `"encrypt"` / `"Encrypt"` from JSON if present.
pub(crate) fn extract_encrypted_field(raw_body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw_body).ok()?.trim();
    if text.starts_with('<') {
        let doc = roxmltree::Document::parse(text).ok()?;
        return doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("Encrypt"))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    let val: Value = serde_json::from_str(text).ok()?;
    val.get("encrypt")
        .or_else(|| val.get("Encrypt"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// WeCom / Official Account EncodingAESKey (AES-256-CBC + PKCS#7-32) crypto
// ---------------------------------------------------------------------------

/// Base64 engine for decoding Tencent's 43-char alphanumeric `EncodingAESKey` (+ `=` padding).
/// Tencent generates 43 random `[A-Za-z0-9]` characters whose final 2 unused bits are frequently
/// non-zero (e.g. Tencent's official doc example `jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C`),
/// so trailing bits must be ignored to match Tencent's WXBizMsgCrypt implementations.
const WECHAT_KEY_B64: GeneralPurpose = GeneralPurpose::new(
    &BASE64_STANDARD_ALPHABET,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

const WECHAT_PKCS7_BLOCK_SIZE: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DecryptCallbackError {
    InvalidKey(String),
    InvalidCiphertext(String),
    InvalidPadding(String),
    InvalidPayload(String),
    ReceiveIdMismatch,
}

impl std::fmt::Display for DecryptCallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidKey(msg)
            | Self::InvalidCiphertext(msg)
            | Self::InvalidPadding(msg)
            | Self::InvalidPayload(msg) => f.write_str(msg),
            Self::ReceiveIdMismatch => {
                f.write_str("WeChat encrypted callback receive_id does not match account corp_id/app_id.")
            }
        }
    }
}

/// Validates and decodes a Tencent WeCom / Official Account `EncodingAESKey`
/// (43 ASCII alphanumeric base64 characters + `=` padding -> 32-byte AES-256 key).
pub(crate) fn decode_encoding_aes_key(raw: &str) -> Result<[u8; 32], String> {
    let trimmed = raw.trim();
    if trimmed.len() != 43 || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(
            "encoding_aes_key must be exactly 43 ASCII alphanumeric characters (from WeCom / WeChat callback settings)."
                .to_owned(),
        );
    }
    let padded = format!("{trimmed}=");
    let decoded = WECHAT_KEY_B64.decode(padded.as_bytes()).map_err(|_| {
        "encoding_aes_key is not valid base64 (must decode with '=' padding to 32 bytes)."
            .to_owned()
    })?;
    let key: [u8; 32] = decoded.try_into().map_err(|_| {
        "encoding_aes_key must decode to exactly 32 bytes for AES-256-CBC.".to_owned()
    })?;
    Ok(key)
}

/// Decrypts a Tencent WeCom / Official Account AES-256-CBC encrypted callback payload
/// (`echostr` on `GET` or `<Encrypt>` on `POST`).
///
/// Format after decryption & PKCS#7 (32-byte block) unpadding:
/// `random(16B) || msg_len(4B big-endian) || msg(msg_len B) || receive_id(remaining B)`
pub(crate) fn decrypt_wechat_callback(
    encoding_aes_key: &str,
    encrypted_b64: &str,
    expected_receive_id: Option<&str>,
) -> Result<String, DecryptCallbackError> {
    let key = decode_encoding_aes_key(encoding_aes_key).map_err(DecryptCallbackError::InvalidKey)?;
    let iv: [u8; 16] = key[..16]
        .try_into()
        .expect("32-byte AES key always has 16-byte prefix");

    let cleaned_b64: String = encrypted_b64
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if cleaned_b64.is_empty() {
        return Err(DecryptCallbackError::InvalidCiphertext(
            "Encrypted WeChat callback payload is empty.".to_owned(),
        ));
    }
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(cleaned_b64.as_bytes())
        .map_err(|_| {
            DecryptCallbackError::InvalidCiphertext(
                "Encrypted WeChat callback payload is not valid base64.".to_owned(),
            )
        })?;
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(DecryptCallbackError::InvalidCiphertext(
            "Encrypted WeChat callback ciphertext length must be a non-zero multiple of 16 bytes."
                .to_owned(),
        ));
    }

    let plaintext = aes256_cbc_decrypt(&key, &iv, &ciphertext);

    // Custom PKCS#7 unpadding with 32-byte block size per WeChat / WeCom callback spec.
    let pad = *plaintext.last().unwrap_or(&0) as usize;
    if pad == 0 || pad > WECHAT_PKCS7_BLOCK_SIZE || pad > plaintext.len() {
        return Err(DecryptCallbackError::InvalidPadding(
            "Invalid PKCS#7 padding length in encrypted WeChat callback.".to_owned(),
        ));
    }
    let mut bad_pad = 0u8;
    for &b in &plaintext[plaintext.len() - pad..] {
        bad_pad |= std::hint::black_box(b ^ (pad as u8));
    }
    if bad_pad != 0 {
        return Err(DecryptCallbackError::InvalidPadding(
            "Invalid PKCS#7 padding bytes in encrypted WeChat callback.".to_owned(),
        ));
    }
    let unpadded = &plaintext[..plaintext.len() - pad];

    if unpadded.len() < 20 {
        return Err(DecryptCallbackError::InvalidPayload(
            "Decrypted WeChat callback payload is shorter than 20-byte header.".to_owned(),
        ));
    }
    let msg_len =
        u32::from_be_bytes([unpadded[16], unpadded[17], unpadded[18], unpadded[19]]) as usize;
    let msg_end = 20usize.checked_add(msg_len).ok_or_else(|| {
        DecryptCallbackError::InvalidPayload(
            "Decrypted WeChat callback msg_len overflows.".to_owned(),
        )
    })?;
    if msg_end > unpadded.len() {
        return Err(DecryptCallbackError::InvalidPayload(
            "Decrypted WeChat callback msg_len exceeds payload length.".to_owned(),
        ));
    }
    let msg_bytes = &unpadded[20..msg_end];
    let receive_id_bytes = &unpadded[msg_end..];

    if let Some(expected) = expected_receive_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !constant_time_eq(receive_id_bytes, expected.as_bytes())
    {
        return Err(DecryptCallbackError::ReceiveIdMismatch);
    }

    String::from_utf8(msg_bytes.to_vec()).map_err(|_| {
        DecryptCallbackError::InvalidPayload(
            "Decrypted WeChat callback message is not valid UTF-8.".to_owned(),
        )
    })
}

/// Encrypts a plaintext payload using the Tencent WeCom / Official Account AES-256-CBC + PKCS#7-32
/// callback envelope format. Used for round-trip and end-to-end callback tests.
#[cfg(test)]
pub(crate) fn encrypt_wechat_callback(
    encoding_aes_key: &str,
    plaintext: &str,
    receive_id: &str,
    random_prefix: [u8; 16],
) -> Result<String, String> {
    let key = decode_encoding_aes_key(encoding_aes_key)?;
    let iv: [u8; 16] = key[..16].try_into().expect("16-byte IV prefix");
    let msg_bytes = plaintext.as_bytes();
    let msg_len = u32::try_from(msg_bytes.len()).map_err(|_| "Message too large.".to_owned())?;
    let mut buf = Vec::with_capacity(20 + msg_bytes.len() + receive_id.len() + WECHAT_PKCS7_BLOCK_SIZE);
    buf.extend_from_slice(&random_prefix);
    buf.extend_from_slice(&msg_len.to_be_bytes());
    buf.extend_from_slice(msg_bytes);
    buf.extend_from_slice(receive_id.as_bytes());
    let pad = WECHAT_PKCS7_BLOCK_SIZE - (buf.len() % WECHAT_PKCS7_BLOCK_SIZE);
    buf.resize(buf.len() + pad, pad as u8);
    let ciphertext = aes256_cbc_encrypt(&key, &iv, &buf);
    Ok(base64::engine::general_purpose::STANDARD.encode(ciphertext))
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS-197 AES-256 & AES-256-CBC (zero extra crate dependencies)
// ---------------------------------------------------------------------------

const AES_SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const AES_INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const AES_RCON: [u8; 8] = [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40];

#[inline]
fn aes_xtime(x: u8) -> u8 {
    let shifted = x << 1;
    let mask = ((x >> 7) as i8).wrapping_neg() as u8;
    shifted ^ (0x1b & mask)
}

#[inline]
fn aes_gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut out = 0u8;
    for _ in 0..8 {
        let mask = ((b & 1) as i8).wrapping_neg() as u8;
        out ^= a & mask;
        a = aes_xtime(a);
        b >>= 1;
    }
    out
}

fn aes256_expand_key(key: &[u8; 32]) -> [[u8; 16]; 15] {
    let mut w = [0u32; 60];
    for i in 0..8 {
        w[i] = u32::from_be_bytes([
            key[4 * i],
            key[4 * i + 1],
            key[4 * i + 2],
            key[4 * i + 3],
        ]);
    }
    let sub_word = |word: u32| -> u32 {
        let b = word.to_be_bytes();
        u32::from_be_bytes([
            AES_SBOX[b[0] as usize],
            AES_SBOX[b[1] as usize],
            AES_SBOX[b[2] as usize],
            AES_SBOX[b[3] as usize],
        ])
    };
    for i in 8..60 {
        let mut temp = w[i - 1];
        if i % 8 == 0 {
            temp = sub_word(temp.rotate_left(8)) ^ ((AES_RCON[i / 8] as u32) << 24);
        } else if i % 8 == 4 {
            temp = sub_word(temp);
        }
        w[i] = w[i - 8] ^ temp;
    }
    let mut round_keys = [[0u8; 16]; 15];
    for (r, rk) in round_keys.iter_mut().enumerate() {
        for c in 0..4 {
            let bytes = w[4 * r + c].to_be_bytes();
            rk[4 * c..4 * c + 4].copy_from_slice(&bytes);
        }
    }
    round_keys
}

#[inline]
fn aes_add_round_key(state: &mut [u8; 16], rk: &[u8; 16]) {
    for (s, k) in state.iter_mut().zip(rk.iter()) {
        *s ^= *k;
    }
}

fn aes256_decrypt_block(round_keys: &[[u8; 16]; 15], block: &[u8; 16]) -> [u8; 16] {
    let mut s = *block;
    aes_add_round_key(&mut s, &round_keys[14]);
    for round in (1..=13).rev() {
        // InvShiftRows
        let t = s;
        s[1] = t[13];
        s[5] = t[1];
        s[9] = t[5];
        s[13] = t[9];
        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];
        s[3] = t[7];
        s[7] = t[11];
        s[11] = t[15];
        s[15] = t[3];
        // InvSubBytes
        for b in &mut s {
            *b = AES_INV_SBOX[*b as usize];
        }
        aes_add_round_key(&mut s, &round_keys[round]);
        // InvMixColumns
        for col in 0..4 {
            let idx = 4 * col;
            let a0 = s[idx];
            let a1 = s[idx + 1];
            let a2 = s[idx + 2];
            let a3 = s[idx + 3];
            s[idx] = aes_gf_mul(a0, 0x0e)
                ^ aes_gf_mul(a1, 0x0b)
                ^ aes_gf_mul(a2, 0x0d)
                ^ aes_gf_mul(a3, 0x09);
            s[idx + 1] = aes_gf_mul(a0, 0x09)
                ^ aes_gf_mul(a1, 0x0e)
                ^ aes_gf_mul(a2, 0x0b)
                ^ aes_gf_mul(a3, 0x0d);
            s[idx + 2] = aes_gf_mul(a0, 0x0d)
                ^ aes_gf_mul(a1, 0x09)
                ^ aes_gf_mul(a2, 0x0e)
                ^ aes_gf_mul(a3, 0x0b);
            s[idx + 3] = aes_gf_mul(a0, 0x0b)
                ^ aes_gf_mul(a1, 0x0d)
                ^ aes_gf_mul(a2, 0x09)
                ^ aes_gf_mul(a3, 0x0e);
        }
    }
    // Final InvShiftRows + InvSubBytes + AddRoundKey(0)
    let t = s;
    s[1] = t[13];
    s[5] = t[1];
    s[9] = t[5];
    s[13] = t[9];
    s[2] = t[10];
    s[6] = t[14];
    s[10] = t[2];
    s[14] = t[6];
    s[3] = t[7];
    s[7] = t[11];
    s[11] = t[15];
    s[15] = t[3];
    for b in &mut s {
        *b = AES_INV_SBOX[*b as usize];
    }
    aes_add_round_key(&mut s, &round_keys[0]);
    s
}

#[cfg(test)]
fn aes256_encrypt_block(round_keys: &[[u8; 16]; 15], block: &[u8; 16]) -> [u8; 16] {
    let mut s = *block;
    aes_add_round_key(&mut s, &round_keys[0]);
    for round in 1..=13 {
        // SubBytes
        for b in &mut s {
            *b = AES_SBOX[*b as usize];
        }
        // ShiftRows
        let t = s;
        s[1] = t[5];
        s[5] = t[9];
        s[9] = t[13];
        s[13] = t[1];
        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];
        s[3] = t[15];
        s[7] = t[3];
        s[11] = t[7];
        s[15] = t[11];
        // MixColumns
        for col in 0..4 {
            let idx = 4 * col;
            let a0 = s[idx];
            let a1 = s[idx + 1];
            let a2 = s[idx + 2];
            let a3 = s[idx + 3];
            s[idx] = aes_xtime(a0) ^ (aes_xtime(a1) ^ a1) ^ a2 ^ a3;
            s[idx + 1] = a0 ^ aes_xtime(a1) ^ (aes_xtime(a2) ^ a2) ^ a3;
            s[idx + 2] = a0 ^ a1 ^ aes_xtime(a2) ^ (aes_xtime(a3) ^ a3);
            s[idx + 3] = (aes_xtime(a0) ^ a0) ^ a1 ^ a2 ^ aes_xtime(a3);
        }
        aes_add_round_key(&mut s, &round_keys[round]);
    }
    for b in &mut s {
        *b = AES_SBOX[*b as usize];
    }
    let t = s;
    s[1] = t[5];
    s[5] = t[9];
    s[9] = t[13];
    s[13] = t[1];
    s[2] = t[10];
    s[6] = t[14];
    s[10] = t[2];
    s[14] = t[6];
    s[3] = t[15];
    s[7] = t[3];
    s[11] = t[7];
    s[15] = t[11];
    aes_add_round_key(&mut s, &round_keys[14]);
    s
}

pub(crate) fn aes256_cbc_decrypt(key: &[u8; 32], iv: &[u8; 16], ciphertext: &[u8]) -> Vec<u8> {
    let round_keys = aes256_expand_key(key);
    let mut out = Vec::with_capacity(ciphertext.len());
    let mut prev = *iv;
    for chunk in ciphertext.chunks_exact(16) {
        let ct: [u8; 16] = chunk.try_into().expect("16-byte chunk");
        let mut pt = aes256_decrypt_block(&round_keys, &ct);
        for (p, c) in pt.iter_mut().zip(prev.iter()) {
            *p ^= *c;
        }
        out.extend_from_slice(&pt);
        prev = ct;
    }
    out
}

#[cfg(test)]
pub(crate) fn aes256_cbc_encrypt(key: &[u8; 32], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    let round_keys = aes256_expand_key(key);
    let mut out = Vec::with_capacity(plaintext.len());
    let mut prev = *iv;
    for chunk in plaintext.chunks_exact(16) {
        let mut block: [u8; 16] = chunk.try_into().expect("16-byte chunk");
        for (b, c) in block.iter_mut().zip(prev.iter()) {
            *b ^= *c;
        }
        let ct = aes256_encrypt_block(&round_keys, &block);
        out.extend_from_slice(&ct);
        prev = ct;
    }
    out
}

// ---------------------------------------------------------------------------
// Inbound WeCom / Official Account XML & JSON webhook parser
// ---------------------------------------------------------------------------

fn normalize_timestamp_ms(raw: Option<i64>) -> i64 {
    match raw {
        Some(v) if v > 0 && v < 10_000_000_000 => v.saturating_mul(1000),
        Some(v) if v >= 10_000_000_000 => v,
        _ => now(),
    }
}

pub(crate) fn parse_webhook_messages(raw_body: &[u8]) -> Result<WebhookBatch, String> {
    let text = std::str::from_utf8(raw_body)
        .map_err(|_| "WeChat webhook body must be valid UTF-8.".to_owned())?
        .trim();
    if text.is_empty() {
        return Err("WeChat webhook body must not be empty.".to_owned());
    }
    if text.starts_with('<') {
        parse_webhook_xml(text)
    } else {
        parse_webhook_json(text)
    }
}

fn xml_child_text<'a>(root: roxmltree::Node<'a, 'a>, names: &[&str]) -> Option<String> {
    root.children()
        .find(|n| {
            n.is_element()
                && names
                    .iter()
                    .any(|wanted| n.tag_name().name().eq_ignore_ascii_case(wanted))
        })
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_webhook_xml(xml: &str) -> Result<WebhookBatch, String> {
    let doc = roxmltree::Document::parse(xml)
        .map_err(|_| "WeChat webhook XML payload is invalid.".to_owned())?;
    let root = doc.root_element();
    let destination = xml_child_text(root, &["ToUserName"]);
    let msg_type = xml_child_text(root, &["MsgType"])
        .unwrap_or_default()
        .to_ascii_lowercase();
    if msg_type.is_empty() {
        return Err("WeChat webhook XML payload missing MsgType.".to_owned());
    }
    if msg_type == "event" {
        return Ok(WebhookBatch {
            destination,
            messages: Vec::new(),
        });
    }

    let Some(from_user) = xml_child_text(root, &["FromUserName"]) else {
        return Err("WeChat webhook XML payload missing FromUserName.".to_owned());
    };
    let group_chat_id = xml_child_text(root, &["ChatId", "RoomId"]);
    let (chat_id, chat_type, is_group) = if let Some(cid) = group_chat_id {
        (cid, "group".to_owned(), true)
    } else if from_user.to_ascii_lowercase().ends_with("@chatroom") {
        (from_user.clone(), "group".to_owned(), true)
    } else {
        (from_user.clone(), "user".to_owned(), false)
    };

    let create_time = xml_child_text(root, &["CreateTime"]).and_then(|s| s.parse::<i64>().ok());
    let timestamp_ms = normalize_timestamp_ms(create_time);
    let msg_id = xml_child_text(root, &["MsgId"])
        .unwrap_or_else(|| format!("wx_{}_{}", from_user, timestamp_ms));

    let (body, media_type) = match msg_type.as_str() {
        "text" => (
            xml_child_text(root, &["Content"]).unwrap_or_default(),
            None,
        ),
        "location" => (
            xml_child_text(root, &["Label"])
                .unwrap_or_else(|| "[location]".to_owned()),
            Some("location".to_owned()),
        ),
        "link" => (
            xml_child_text(root, &["Title", "Description", "Url"])
                .unwrap_or_else(|| "[link]".to_owned()),
            Some("link".to_owned()),
        ),
        "voice" => (
            xml_child_text(root, &["Recognition"])
                .unwrap_or_else(|| "[voice]".to_owned()),
            Some("voice".to_owned()),
        ),
        "file" => (
            xml_child_text(root, &["FileName", "Title"])
                .unwrap_or_else(|| "[file]".to_owned()),
            Some("file".to_owned()),
        ),
        other => (format!("[{other}]"), Some(other.to_owned())),
    };

    let sender_name = xml_child_text(root, &["SenderName", "FromUserNick"])
        .unwrap_or_else(|| from_user.clone());
    let chat_title = xml_child_text(root, &["ChatTitle", "GroupName"])
        .unwrap_or_else(|| if is_group { chat_id.clone() } else { sender_name.clone() });

    let raw_json = serde_json::to_string(&json!({
        "ToUserName": destination,
        "FromUserName": from_user,
        "ChatId": is_group.then_some(&chat_id),
        "CreateTime": create_time,
        "MsgType": msg_type,
        "Content": body,
        "MsgId": msg_id,
    }))
    .ok();

    Ok(WebhookBatch {
        destination,
        messages: vec![IngestMessage {
            id: msg_id,
            chat_id,
            chat_type,
            chat_title,
            is_group,
            sender_id: from_user,
            sender_name,
            from_me: false,
            body,
            media_type,
            reply_to_message_id: None,
            timestamp_ms,
            raw_json,
        }],
    })
}

fn json_str_any<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = obj
            .get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

fn json_id_any(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(s.to_owned());
            }
            if let Some(n) = v.as_i64() {
                return Some(n.to_string());
            }
        }
    }
    None
}

fn parse_single_json_message(val: &Value) -> Option<IngestMessage> {
    let obj = val.as_object()?;
    let msg_type = json_str_any(obj, &["MsgType", "msg_type", "type"])
        .unwrap_or("text")
        .to_ascii_lowercase();
    if msg_type == "event" {
        return None;
    }
    let sender_id = json_str_any(obj, &["FromUserName", "from_user", "sender_id", "user_id"])
        .map(str::to_owned)?;
    let explicit_group_id = json_str_any(obj, &["ChatId", "RoomId", "group_id"]).map(str::to_owned);
    let explicit_chat_id = json_str_any(obj, &["chat_id"]).map(str::to_owned);
    let explicit_is_group = obj.get("is_group").and_then(Value::as_bool);
    let explicit_chat_type = json_str_any(obj, &["chat_type"]).map(|s| s.to_ascii_lowercase());

    let (chat_id, chat_type, is_group) = if let Some(gid) = explicit_group_id {
        (gid, "group".to_owned(), true)
    } else if let Some(cid) = explicit_chat_id {
        let is_grp = explicit_is_group.unwrap_or(false)
            || cid.to_ascii_lowercase().ends_with("@chatroom")
            || explicit_chat_type
                .as_deref()
                .is_some_and(|t| !t.eq_ignore_ascii_case("user"));
        let ctype = match explicit_chat_type {
            Some(t) if !(is_grp && t.eq_ignore_ascii_case("user")) => t,
            _ => {
                if is_grp {
                    "group".into()
                } else {
                    "user".into()
                }
            }
        };
        (cid, ctype, is_grp)
    } else if sender_id.to_ascii_lowercase().ends_with("@chatroom")
        || explicit_is_group.unwrap_or(false)
        || explicit_chat_type
            .as_deref()
            .is_some_and(|t| !t.eq_ignore_ascii_case("user"))
    {
        let ctype = match explicit_chat_type {
            Some(t) if !t.eq_ignore_ascii_case("user") => t,
            _ => "group".into(),
        };
        (sender_id.clone(), ctype, true)
    } else {
        (sender_id.clone(), "user".to_owned(), false)
    };

    let raw_ts = obj
        .get("timestamp_ms")
        .or_else(|| obj.get("CreateTime"))
        .or_else(|| obj.get("create_time"))
        .and_then(Value::as_i64);
    let timestamp_ms = normalize_timestamp_ms(raw_ts);
    let msg_id = json_id_any(obj, &["MsgId", "msg_id", "id"])
        .unwrap_or_else(|| format!("wx_{}_{}", sender_id, timestamp_ms));
    let (body, media_type) = match msg_type.as_str() {
        "text" => (
            json_str_any(obj, &["Content", "content", "body", "text"])
                .unwrap_or("")
                .to_owned(),
            None,
        ),
        other => (
            json_str_any(obj, &["Content", "content", "body", "Label", "Title"])
                .map(str::to_owned)
                .unwrap_or_else(|| format!("[{other}]")),
            Some(other.to_owned()),
        ),
    };
    let sender_name = json_str_any(obj, &["sender_name", "SenderName", "FromUserNick"])
        .unwrap_or(&sender_id)
        .to_owned();
    let chat_title = json_str_any(obj, &["chat_title", "ChatTitle", "GroupName"])
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if is_group {
                chat_id.clone()
            } else {
                sender_name.clone()
            }
        });
    let from_me = obj.get("from_me").and_then(Value::as_bool).unwrap_or(false);
    let reply_to_message_id = json_id_any(obj, &["reply_to_message_id", "reply_to"]);

    Some(IngestMessage {
        id: msg_id,
        chat_id,
        chat_type,
        chat_title,
        is_group,
        sender_id,
        sender_name,
        from_me,
        body,
        media_type,
        reply_to_message_id,
        timestamp_ms,
        raw_json: serde_json::to_string(val).ok(),
    })
}

fn parse_webhook_json(raw: &str) -> Result<WebhookBatch, String> {
    let payload: Value = serde_json::from_str(raw)
        .map_err(|_| "WeChat webhook body must be valid XML or JSON.".to_owned())?;
    let Some(obj) = payload.as_object() else {
        return Err("WeChat webhook JSON payload must be an object.".to_owned());
    };
    let destination = json_str_any(obj, &["ToUserName", "to_user", "destination"]).map(str::to_owned);
    if let Some(arr) = obj
        .get("messages")
        .or_else(|| obj.get("events"))
        .and_then(Value::as_array)
    {
        let mut messages = Vec::new();
        for item in arr {
            if let Some(m) = parse_single_json_message(item) {
                messages.push(m);
            }
        }
        return Ok(WebhookBatch {
            destination,
            messages,
        });
    }
    let messages = parse_single_json_message(&payload).into_iter().collect();
    Ok(WebhookBatch {
        destination,
        messages,
    })
}

// ---------------------------------------------------------------------------
// Encrypted secret storage (Vault when available + AES-256-GCM local fallback)
// ---------------------------------------------------------------------------

fn secrets_dir(history: &History) -> PathBuf {
    history
        .file()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(SECRETS_DIR_NAME)
}

fn ensure_secrets_dir(dir: &Path) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|_| "Could not create private WeChat secrets directory.".to_owned())?;
    let mode = fs::symlink_metadata(dir)
        .map_err(|_| "Could not inspect WeChat secrets directory.".to_owned())?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub(crate) fn load_or_create_local_key(dir: &Path) -> Result<LessSafeKey, String> {
    ensure_secrets_dir(dir)?;
    let key_path = dir.join(MASTER_KEY_FILE);
    let raw: [u8; 32] = match fs::read(&key_path) {
        Ok(bytes) => {
            if bytes.len() != 32 {
                return Err("WeChat local encryption key is corrupted.".to_owned());
            }
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            out
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut raw = [0u8; 32];
            SystemRandom::new()
                .fill(&mut raw)
                .map_err(|_| "Could not generate WeChat encryption key.".to_owned())?;
            let tmp = dir.join(format!("{MASTER_KEY_FILE}.{}.tmp", random_hex_id()));
            let write_res = (|| -> std::io::Result<()> {
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&tmp)?;
                file.write_all(&raw)?;
                file.sync_all()?;
                Ok(())
            })();
            if write_res.is_err() {
                let _ = fs::remove_file(&tmp);
                return Err("Could not create WeChat local encryption key.".to_owned());
            }
            let link_res = fs::hard_link(&tmp, &key_path);
            let _ = fs::remove_file(&tmp);
            match link_res {
                Ok(()) => raw,
                Err(link_err) if link_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let bytes = fs::read(&key_path)
                        .map_err(|_| "Could not read WeChat local encryption key.".to_owned())?;
                    if bytes.len() != 32 {
                        return Err("WeChat local encryption key is corrupted.".to_owned());
                    }
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&bytes);
                    out
                }
                Err(_) => {
                    return Err("Could not publish WeChat local encryption key.".to_owned());
                }
            }
        }
        Err(_) => {
            return Err("Could not read WeChat local encryption key.".to_owned());
        }
    };
    let unbound = UnboundKey::new(&AES_256_GCM, &raw)
        .map_err(|_| "Could not initialize WeChat AES-256-GCM key.".to_owned())?;
    Ok(LessSafeKey::new(unbound))
}

fn secret_file_path(history: &History, vault_key: &str) -> Result<PathBuf, String> {
    if vault_key.is_empty()
        || !vault_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("Invalid WeChat secret key name.".to_owned());
    }
    Ok(secrets_dir(history).join(format!("{vault_key}.enc")))
}

pub(crate) fn save_account_secret(
    history: &History,
    vault: Option<&Vault>,
    vault_key: &str,
    secret: &AccountSecret,
) -> Result<(), String> {
    let serialized = serde_json::to_string(secret)
        .map_err(|_| "Could not serialize WeChat credentials.".to_owned())?;
    if let Some(vault) = vault {
        vault
            .put_connector(history, vault_key, serialized)
            .map_err(|_| "Could not save WeChat credentials in Vault.".to_owned())?;
        if let Ok(path) = secret_file_path(history, vault_key) {
            let _ = fs::remove_file(path);
        }
        return Ok(());
    }
    let dir = secrets_dir(history);
    let key = load_or_create_local_key(&dir)?;
    let path = secret_file_path(history, vault_key)?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| "Could not generate encryption nonce.".to_owned())?;
    let mut buffer = serialized.into_bytes();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(vault_key.as_bytes()),
        &mut buffer,
    )
    .map_err(|_| "Could not encrypt WeChat credentials.".to_owned())?;
    let mut out = Vec::with_capacity(NONCE_LEN + buffer.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&buffer);

    let tmp = dir.join(format!("{vault_key}.{}.tmp", random_hex_id()));
    {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| "Could not create WeChat encrypted credential file.".to_owned())?;
        file.write_all(&out)
            .map_err(|_| "Could not write WeChat encrypted credential file.".to_owned())?;
        let _ = file.sync_all();
    }
    fs::rename(&tmp, &path).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "Could not persist WeChat encrypted credential file.".to_owned()
    })?;
    Ok(())
}

pub(crate) fn load_account_secret(
    history: &History,
    vault: Option<&Vault>,
    vault_key: &str,
) -> Result<Option<AccountSecret>, String> {
    if let Some(vault) = vault
        && let Some(raw) = vault
            .lookup(history, vault_key)
            .map_err(|_| "Could not read WeChat credentials from Vault.".to_owned())?
    {
        let parsed: AccountSecret = serde_json::from_str(&raw)
            .map_err(|_| "Stored WeChat Vault credentials are invalid.".to_owned())?;
        return Ok(Some(parsed));
    }
    let path = secret_file_path(history, vault_key)?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path)
        .map_err(|_| "Could not read WeChat encrypted credential file.".to_owned())?;
    if bytes.len() <= NONCE_LEN {
        return Err("Stored WeChat credential file is truncated.".to_owned());
    }
    let dir = secrets_dir(history);
    let key = load_or_create_local_key(&dir)?;
    let nonce = Nonce::try_assume_unique_for_key(&bytes[..NONCE_LEN])
        .map_err(|_| "Invalid WeChat encryption nonce.".to_owned())?;
    let mut ciphertext = bytes[NONCE_LEN..].to_vec();
    let plaintext = key
        .open_in_place(nonce, Aad::from(vault_key.as_bytes()), &mut ciphertext)
        .map_err(|_| "Could not decrypt WeChat credentials.".to_owned())?;
    let parsed: AccountSecret = serde_json::from_slice(plaintext)
        .map_err(|_| "Decrypted WeChat credentials are invalid JSON.".to_owned())?;
    Ok(Some(parsed))
}

pub(crate) fn delete_account_secret(
    history: &History,
    vault: Option<&Vault>,
    vault_key: &str,
) -> Result<(), String> {
    if let Some(vault) = vault {
        vault
            .remove_connector(history, vault_key)
            .map_err(|_| "Could not delete WeChat credentials from Vault.".to_owned())?;
    }
    if let Ok(path) = secret_file_path(history, vault_key)
        && path.exists()
    {
        fs::remove_file(&path)
            .map_err(|_| "Could not delete local WeChat encrypted credentials.".to_owned())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SQLite ingestion & inbound trigger dispatch
// ---------------------------------------------------------------------------

pub(crate) fn upsert_message_row(
    db: &Connection,
    account_id: &str,
    msg: &IngestMessage,
    ingest_groups: bool,
) -> rusqlite::Result<UpsertOutcome> {
    if msg.is_group && !ingest_groups {
        return Ok(UpsertOutcome {
            stored: false,
            inserted: false,
        });
    }
    let already_exists: bool = db
        .query_row(
            "SELECT 1 FROM wechat_messages WHERE account_id = ?1 AND chat_id = ?2 AND id = ?3",
            params![account_id, msg.chat_id, msg.id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let unread_delta: i64 = if !msg.from_me && !already_exists { 1 } else { 0 };
    db.execute(
        "INSERT INTO wechat_chats
            (account_id, chat_id, chat_type, title, is_group, last_message_ms, unread_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(account_id, chat_id) DO UPDATE SET
            chat_type = CASE WHEN excluded.chat_type != '' THEN excluded.chat_type ELSE wechat_chats.chat_type END,
            title = CASE
                WHEN excluded.title != '' AND excluded.title != excluded.chat_id THEN excluded.title
                WHEN wechat_chats.title = '' THEN excluded.title
                ELSE wechat_chats.title
            END,
            is_group = MAX(wechat_chats.is_group, excluded.is_group),
            last_message_ms = MAX(COALESCE(wechat_chats.last_message_ms, 0), excluded.last_message_ms),
            unread_count = wechat_chats.unread_count + ?7",
        params![
            account_id,
            msg.chat_id,
            msg.chat_type,
            msg.chat_title,
            if msg.is_group { 1 } else { 0 },
            msg.timestamp_ms,
            unread_delta,
        ],
    )?;
    db.execute(
        "INSERT INTO wechat_messages
            (id, account_id, chat_id, sender_id, sender_name, from_me,
             body, media_type, reply_to_message_id, timestamp_ms, raw_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(account_id, chat_id, id) DO UPDATE SET
            body = excluded.body,
            sender_name = CASE WHEN excluded.sender_name != '' THEN excluded.sender_name ELSE wechat_messages.sender_name END,
            media_type = COALESCE(excluded.media_type, wechat_messages.media_type),
            raw_json = COALESCE(excluded.raw_json, wechat_messages.raw_json)",
        params![
            msg.id,
            account_id,
            msg.chat_id,
            msg.sender_id,
            msg.sender_name,
            if msg.from_me { 1 } else { 0 },
            msg.body,
            msg.media_type,
            msg.reply_to_message_id,
            msg.timestamp_ms,
            msg.raw_json,
        ],
    )?;
    Ok(UpsertOutcome {
        stored: true,
        inserted: !already_exists,
    })
}

/// Emits inbound WeChat trigger events to enabled webhook triggers configured for `"wechat"`
/// (`accept_sources: ["wechat"]` or filter `source == "wechat"`) whose owning bot holds a
/// read-capable grant in `wechat_bot_grants` (respecting `allow_groups` and `chat_allowlist`).
pub(crate) fn fire_inbound_triggers(
    history: &History,
    account_id: &str,
    messages: &[IngestMessage],
) -> usize {
    if messages.is_empty() {
        return 0;
    }
    let mut fired = 0usize;
    let mut woke = false;
    let _ = bots::write(history, |ctx| {
        for msg in messages {
            if msg.from_me {
                continue;
            }
            let (count, did_wake) = forward_message_to_triggers(ctx, account_id, msg)?;
            fired += count;
            if did_wake {
                woke = true;
            }
        }
        Ok(())
    });
    if woke {
        bots::desk::kick();
    }
    fired
}

fn forward_message_to_triggers(
    ctx: &bots::Ctx<'_>,
    account_id: &str,
    msg: &IngestMessage,
) -> rusqlite::Result<(usize, bool)> {
    let all_triggers = triggers::list(ctx.db)?;
    if all_triggers.is_empty() {
        return Ok((0, false));
    }

    let chat_title: String = if !msg.chat_title.trim().is_empty() && msg.chat_title != msg.chat_id {
        msg.chat_title.clone()
    } else {
        ctx.db
            .query_row(
                "SELECT title FROM wechat_chats WHERE account_id = ?1 AND chat_id = ?2",
                params![account_id, msg.chat_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| msg.chat_id.clone())
    };

    let payload = json!({
        "source": "wechat",
        "quiet": true,
        "account_id": account_id,
        "message_id": msg.id,
        "chat_id": msg.chat_id,
        "chat_type": msg.chat_type,
        "chat_title": chat_title,
        "is_group": msg.is_group,
        "sender_id": msg.sender_id,
        "sender_name": msg.sender_name,
        "media_type": msg.media_type,
        "body": msg.body,
        "timestamp_ms": msg.timestamp_ms,
    });
    let preview: String = msg.body.chars().take(180).collect();
    let snippet = if preview.is_empty() {
        msg.media_type.as_deref().unwrap_or("[media]")
    } else {
        &preview
    };
    let summary = if msg.is_group {
        format!("WeChat group \"{chat_title}\" — {}: {snippet}", msg.sender_name)
    } else {
        format!("WeChat from {}: {snippet}", msg.sender_name)
    };
    let dedupe_key = format!("wechat:{account_id}:{}", msg.id);

    let mut fired = 0usize;
    let mut woke = false;
    for trigger in all_triggers {
        if !trigger.enabled || trigger.circuit_open || trigger.source_kind != "webhook" {
            continue;
        }
        let cfg = parse_webhook_config(&trigger.config);
        let explicitly_wechat = cfg
            .accept_sources
            .iter()
            .any(|s| s.trim().eq_ignore_ascii_case("wechat"))
            || cfg
                .filters
                .iter()
                .any(|f| f.field == "source" && f.equals.trim().eq_ignore_ascii_case("wechat"));
        if !explicitly_wechat || !triggers::webhooks::filters_match(&cfg.filters, &payload) {
            continue;
        }
        if !bot_may_read_trigger(
            ctx.db,
            account_id,
            &trigger.owner_bot,
            &trigger.owner_name,
            &msg.chat_id,
            msg.is_group,
        )? {
            continue;
        }
        if let Some((_, did_wake)) =
            triggers::fire_event(ctx, trigger.id, &dedupe_key, "normal", &summary, &payload)?
        {
            fired += 1;
            if did_wake {
                woke = true;
            }
        }
    }
    Ok((fired, woke))
}

fn parse_webhook_config(raw: &Value) -> triggers::webhooks::WebhookConfig {
    let mut cleaned = raw.clone();
    if let Some(map) = cleaned.as_object_mut() {
        map.remove("only_if");
        map.remove("auth_entry");
    }
    serde_json::from_value(cleaned).unwrap_or_default()
}

fn bot_may_read_trigger(
    db: &Connection,
    account_id: &str,
    owner_bot_id: &str,
    owner_bot_name: &str,
    chat_id: &str,
    is_group: bool,
) -> rusqlite::Result<bool> {
    let grant: Option<(String, i64, Option<String>)> = db
        .query_row(
            "SELECT access, allow_groups, chat_allowlist FROM wechat_bot_grants
             WHERE account_id = ?1
               AND (lower(bot_name) = lower(?2) OR lower(bot_name) = lower(?3))
             ORDER BY (lower(bot_name) = lower(?2)) DESC, updated_ms DESC
             LIMIT 1",
            params![account_id, owner_bot_name, owner_bot_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((access, allow_groups, allowlist_raw)) = grant else {
        return Ok(false);
    };
    let can_read = matches!(
        access.as_str(),
        "read" | "read_only" | "read_draft" | "read_send"
    );
    if !can_read {
        return Ok(false);
    }
    if is_group && allow_groups == 0 {
        return Ok(false);
    }
    if let Some(raw) = allowlist_raw
        && let Ok(list) = serde_json::from_str::<Vec<String>>(&raw)
        && !list.is_empty()
        && !list.iter().any(|entry| entry.eq_ignore_ascii_case(chat_id))
    {
        return Ok(false);
    }
    Ok(true)
}

pub(crate) fn sanitize_api_error(raw: &str, secrets: &[&str]) -> String {
    let mut out = raw.to_owned();
    for sec in secrets {
        if !sec.is_empty() {
            out = out.replace(sec, "[redacted]");
            let encoded = utf8_percent_encode(sec, NON_ALPHANUMERIC).to_string();
            if !encoded.is_empty() && encoded != *sec {
                out = out.replace(&encoded, "[redacted]");
                let encoded_lower = encoded.to_ascii_lowercase();
                if encoded_lower != encoded {
                    out = out.replace(&encoded_lower, "[redacted]");
                }
            }
        }
    }
    out
}

fn token_cache_key(prefix: &str, id: &str, secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("{prefix}:{id}:{hex}")
}

fn is_invalid_token_errcode(code: i64) -> bool {
    matches!(code, 40001 | 40014 | 42001)
}

// ---------------------------------------------------------------------------
// WeChatManager: WeCom & Official Account API + Browser Box bridge & poller
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct BridgeSyncMessage {
    id: String,
    chat_id: String,
    #[serde(default = "default_chat_type")]
    chat_type: String,
    #[serde(default)]
    chat_title: String,
    #[serde(default)]
    is_group: bool,
    #[serde(default)]
    sender_id: String,
    #[serde(default)]
    sender_name: String,
    #[serde(default)]
    from_me: bool,
    #[serde(default)]
    body: String,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    reply_to_message_id: Option<String>,
    #[serde(default)]
    timestamp_ms: Option<i64>,
}

fn default_chat_type() -> String {
    "user".to_owned()
}

pub(crate) struct WeChatManager {
    history: History,
    wecom_api_base: String,
    official_api_base: String,
    http: reqwest::Client,
    token_cache: Mutex<HashMap<String, CachedAccessToken>>,
    pollers: Mutex<HashMap<String, watch::Sender<bool>>>,
    sync_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    live: Mutex<HashMap<String, LiveState>>,
    builtin_bridge_enabled: AtomicBool,
    builtin_bridge: OnceCell<Arc<BuiltInWeChatBridge>>,
    builtin_upstream: WeChatUpstreamConfig,
}

impl WeChatManager {
    pub(crate) fn new(
        history: History,
        wecom_api_base: impl Into<String>,
        official_api_base: impl Into<String>,
    ) -> Arc<Self> {
        Self::with_upstream(
            history,
            wecom_api_base,
            official_api_base,
            WeChatUpstreamConfig::production(),
        )
    }

    pub(crate) fn with_upstream(
        history: History,
        wecom_api_base: impl Into<String>,
        official_api_base: impl Into<String>,
        builtin_upstream: WeChatUpstreamConfig,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("reqwest client builds");
        Arc::new(Self {
            history,
            wecom_api_base: wecom_api_base.into().trim_end_matches('/').to_owned(),
            official_api_base: official_api_base.into().trim_end_matches('/').to_owned(),
            http,
            token_cache: Mutex::new(HashMap::new()),
            pollers: Mutex::new(HashMap::new()),
            sync_locks: Mutex::new(HashMap::new()),
            live: Mutex::new(HashMap::new()),
            builtin_bridge_enabled: AtomicBool::new(true),
            builtin_bridge: OnceCell::new(),
            builtin_upstream,
        })
    }

    fn sync_lock_for(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.sync_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(account_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    pub(crate) fn default_bridge_url() -> Option<String> {
        std::env::var("SWARMHUB_WECHAT_BRIDGE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn bridge_ready(&self) -> bool {
        Self::default_bridge_url().is_some()
            || self.builtin_bridge_enabled.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn set_builtin_bridge_enabled(&self, enabled: bool) {
        self.builtin_bridge_enabled.store(enabled, Ordering::SeqCst);
    }

    async fn ensure_builtin_bridge(&self) -> Result<Arc<BuiltInWeChatBridge>, String> {
        self.builtin_bridge
            .get_or_try_init(|| async {
                BuiltInWeChatBridge::start(
                    secrets_dir(&self.history),
                    self.builtin_upstream.clone(),
                )
                .await
            })
            .await
            .map(Arc::clone)
    }

    async fn resolve_bridge_target(
        &self,
        config: &BridgeConfig,
        account_bridge_token: Option<&str>,
    ) -> Result<(String, Option<String>), String> {
        if let Some(url) = config.bridge_url.clone().or_else(Self::default_bridge_url) {
            return Ok((url, account_bridge_token.map(str::to_owned)));
        }
        if self.builtin_bridge_enabled.load(Ordering::Relaxed) {
            let bridge = self.ensure_builtin_bridge().await?;
            return Ok((bridge.base_url(), Some(bridge.bearer_token().to_owned())));
        }
        Err(BROWSER_BRIDGE_HINT.to_owned())
    }

    pub(crate) fn live_state(&self, account_id: &str) -> Option<LiveState> {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account_id)
            .cloned()
    }

    pub(crate) fn set_live_state(&self, account_id: &str, state: LiveState) {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account_id.to_owned(), state);
    }

    pub(crate) fn clear_live_state(&self, account_id: &str) {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
    }

    #[cfg(test)]
    pub(crate) fn clear_token_cache(&self) {
        self.token_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn invalidate_token_key(&self, cache_key: &str) {
        self.token_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(cache_key);
    }

    fn get_cached_token(&self, cache_key: &str) -> Option<String> {
        let now_ms = now();
        let guard = self.token_cache.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(cache_key)
            .filter(|entry| entry.expires_at_ms > now_ms)
            .map(|entry| entry.access_token.clone())
    }

    fn store_cached_token(&self, cache_key: String, token: &AccessTokenInfo) {
        let margin_secs = if token.expires_in_secs > TOKEN_EXPIRY_MARGIN_SECS * 2 {
            TOKEN_EXPIRY_MARGIN_SECS
        } else {
            (token.expires_in_secs / 5).max(1)
        };
        let valid_ms = token
            .expires_in_secs
            .saturating_sub(margin_secs)
            .max(1)
            .saturating_mul(1000);
        let expires_at_ms = now().saturating_add(valid_ms);
        self.token_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                cache_key,
                CachedAccessToken {
                    access_token: token.access_token.clone(),
                    expires_at_ms,
                },
            );
    }

    pub(crate) async fn wecom_fetch_access_token(
        &self,
        corp_id: &str,
        corp_secret: &str,
        force_refresh: bool,
    ) -> Result<AccessTokenInfo, String> {
        let cache_key = token_cache_key("wecom", corp_id, corp_secret);
        if !force_refresh && let Some(cached) = self.get_cached_token(&cache_key) {
            return Ok(AccessTokenInfo {
                access_token: cached,
                expires_in_secs: DEFAULT_TOKEN_EXPIRES_SECS,
            });
        }
        let encoded_id = utf8_percent_encode(corp_id, NON_ALPHANUMERIC).to_string();
        let encoded_secret = utf8_percent_encode(corp_secret, NON_ALPHANUMERIC).to_string();
        let url = format!(
            "{}/cgi-bin/gettoken?corpid={encoded_id}&corpsecret={encoded_secret}",
            self.wecom_api_base
        );
        let info = self
            .fetch_access_token_from_url(&url, "WeCom", &[corp_secret])
            .await?;
        self.store_cached_token(cache_key, &info);
        Ok(info)
    }

    pub(crate) async fn official_fetch_access_token(
        &self,
        app_id: &str,
        app_secret: &str,
        force_refresh: bool,
    ) -> Result<AccessTokenInfo, String> {
        let cache_key = token_cache_key("oa", app_id, app_secret);
        if !force_refresh && let Some(cached) = self.get_cached_token(&cache_key) {
            return Ok(AccessTokenInfo {
                access_token: cached,
                expires_in_secs: DEFAULT_TOKEN_EXPIRES_SECS,
            });
        }
        let encoded_id = utf8_percent_encode(app_id, NON_ALPHANUMERIC).to_string();
        let encoded_secret = utf8_percent_encode(app_secret, NON_ALPHANUMERIC).to_string();
        let url = format!(
            "{}/cgi-bin/token?grant_type=client_credential&appid={encoded_id}&secret={encoded_secret}",
            self.official_api_base
        );
        let info = self
            .fetch_access_token_from_url(&url, "WeChat Official Account", &[app_secret])
            .await?;
        self.store_cached_token(cache_key, &info);
        Ok(info)
    }

    async fn fetch_access_token_from_url(
        &self,
        url: &str,
        label: &str,
        secrets: &[&str],
    ) -> Result<AccessTokenInfo, String> {
        let resp = self.http.get(url).send().await.map_err(|err| {
            format!(
                "Could not reach {label} API: {}",
                sanitize_api_error(&err.without_url().to_string(), secrets)
            )
        })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|err| {
            format!(
                "Could not read {label} token response: {}",
                sanitize_api_error(&err.without_url().to_string(), secrets)
            )
        })?;
        if !status.is_success() {
            let clean = sanitize_api_error(&text, secrets);
            return Err(format!("{label} token endpoint returned HTTP {status}: {clean}"));
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|_| format!("{label} token endpoint returned unreadable JSON."))?;
        let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);
        if errcode != 0 {
            let errmsg = val
                .get("errmsg")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(format!(
                "{label} rejected credentials (errcode {errcode}): {}",
                sanitize_api_error(errmsg, secrets)
            ));
        }
        let access_token = val
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{label} token response missed access_token."))?
            .to_owned();
        let expires_in_secs = val
            .get("expires_in")
            .and_then(Value::as_i64)
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_TOKEN_EXPIRES_SECS);
        Ok(AccessTokenInfo {
            access_token,
            expires_in_secs,
        })
    }

    pub(crate) async fn wecom_send_message(
        &self,
        corp_id: &str,
        agent_id: i64,
        corp_secret: &str,
        chat_id: &str,
        is_group: bool,
        text: &str,
    ) -> Result<String, SendError> {
        let cache_key = token_cache_key("wecom", corp_id, corp_secret);
        let token_info = self
            .wecom_fetch_access_token(corp_id, corp_secret, false)
            .await
            .map_err(SendError::NotSent)?;
        let send_to_group = is_group || chat_id.to_ascii_lowercase().ends_with("@chatroom");
        let (path, payload) = if send_to_group {
            (
                "/cgi-bin/appchat/send",
                json!({
                    "chatid": chat_id,
                    "msgtype": "text",
                    "text": { "content": text },
                }),
            )
        } else {
            (
                "/cgi-bin/message/send",
                json!({
                    "touser": chat_id,
                    "msgtype": "text",
                    "agentid": agent_id,
                    "text": { "content": text },
                }),
            )
        };
        match self
            .post_wechat_api_message(
                &self.wecom_api_base,
                path,
                "WeCom",
                &token_info.access_token,
                &[corp_secret, &token_info.access_token],
                &payload,
            )
            .await
        {
            Ok(msg_id) => Ok(msg_id),
            Err(ApiPostErr::InvalidToken) => {
                self.invalidate_token_key(&cache_key);
                let fresh = self
                    .wecom_fetch_access_token(corp_id, corp_secret, true)
                    .await
                    .map_err(SendError::NotSent)?;
                self.post_wechat_api_message(
                    &self.wecom_api_base,
                    path,
                    "WeCom",
                    &fresh.access_token,
                    &[corp_secret, &fresh.access_token],
                    &payload,
                )
                .await
                .map_err(|err| match err {
                    ApiPostErr::Send(s) => s,
                    ApiPostErr::InvalidToken => {
                        SendError::NotSent("WeCom rejected refreshed access token.".to_owned())
                    }
                })
            }
            Err(ApiPostErr::Send(s)) => Err(s),
        }
    }

    pub(crate) async fn official_send_message(
        &self,
        app_id: &str,
        app_secret: &str,
        chat_id: &str,
        text: &str,
    ) -> Result<String, SendError> {
        let cache_key = token_cache_key("oa", app_id, app_secret);
        let token_info = self
            .official_fetch_access_token(app_id, app_secret, false)
            .await
            .map_err(SendError::NotSent)?;
        let payload = json!({
            "touser": chat_id,
            "msgtype": "text",
            "text": { "content": text },
        });
        match self
            .post_wechat_api_message(
                &self.official_api_base,
                "/cgi-bin/message/custom/send",
                "WeChat Official Account",
                &token_info.access_token,
                &[app_secret, &token_info.access_token],
                &payload,
            )
            .await
        {
            Ok(msg_id) => Ok(msg_id),
            Err(ApiPostErr::InvalidToken) => {
                self.invalidate_token_key(&cache_key);
                let fresh = self
                    .official_fetch_access_token(app_id, app_secret, true)
                    .await
                    .map_err(SendError::NotSent)?;
                self.post_wechat_api_message(
                    &self.official_api_base,
                    "/cgi-bin/message/custom/send",
                    "WeChat Official Account",
                    &fresh.access_token,
                    &[app_secret, &fresh.access_token],
                    &payload,
                )
                .await
                .map_err(|err| match err {
                    ApiPostErr::Send(s) => s,
                    ApiPostErr::InvalidToken => SendError::NotSent(
                        "WeChat Official Account rejected refreshed access token.".to_owned(),
                    ),
                })
            }
            Err(ApiPostErr::Send(s)) => Err(s),
        }
    }

    async fn post_wechat_api_message(
        &self,
        base: &str,
        path: &str,
        label: &str,
        access_token: &str,
        secrets: &[&str],
        payload: &Value,
    ) -> Result<String, ApiPostErr> {
        let encoded_tok = utf8_percent_encode(access_token, NON_ALPHANUMERIC).to_string();
        let url = format!("{base}{path}?access_token={encoded_tok}");
        let payload_str = serde_json::to_string(payload).map_err(|_| {
            ApiPostErr::Send(SendError::NotSent(format!(
                "Could not serialize {label} message payload."
            )))
        })?;
        let resp = match self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload_str)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let is_connect = err.is_connect();
                let msg = sanitize_api_error(&err.without_url().to_string(), secrets);
                if is_connect {
                    return Err(ApiPostErr::Send(SendError::NotSent(format!(
                        "Could not connect to {label} API: {msg}"
                    ))));
                }
                return Err(ApiPostErr::Send(SendError::Unconfirmed(format!(
                    "{label} API send interrupted: {msg}"
                ))));
            }
        };
        let status = resp.status();
        let body = match resp.text().await {
            Ok(b) => b,
            Err(err) => {
                return Err(ApiPostErr::Send(SendError::Unconfirmed(format!(
                    "Could not read {label} API response: {}",
                    sanitize_api_error(&err.without_url().to_string(), secrets)
                ))));
            }
        };
        if !status.is_success() {
            let clean = sanitize_api_error(&body, secrets);
            if status.is_client_error()
                && status != reqwest::StatusCode::REQUEST_TIMEOUT
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                return Err(ApiPostErr::Send(SendError::NotSent(format!(
                    "{label} API rejected send (HTTP {status}): {clean}"
                ))));
            }
            return Err(ApiPostErr::Send(SendError::Unconfirmed(format!(
                "{label} API returned ambiguous status (HTTP {status}): {clean}"
            ))));
        }
        let val: Value = serde_json::from_str(&body).map_err(|_| {
            ApiPostErr::Send(SendError::Unconfirmed(format!(
                "{label} API returned unreadable send receipt."
            )))
        })?;
        let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);
        if errcode != 0 {
            if is_invalid_token_errcode(errcode) {
                return Err(ApiPostErr::InvalidToken);
            }
            let errmsg = val
                .get("errmsg")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(ApiPostErr::Send(SendError::NotSent(format!(
                "{label} API rejected send (errcode {errcode}): {}",
                sanitize_api_error(errmsg, secrets)
            ))));
        }
        let msg_id = val
            .get("msgid")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("wx_{}", random_hex_id()));
        Ok(msg_id)
    }

    pub(crate) async fn bridge_start_session(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        secret: &AccountSecret,
    ) -> BridgeStartOutcome {
        let (account_bridge_token, session_token) = match secret {
            AccountSecret::BrowserBridge {
                bridge_token,
                session_token,
            } => (bridge_token.clone(), session_token.clone()),
            AccountSecret::Wecom { .. } | AccountSecret::OfficialAccount { .. } => (None, None),
        };
        let outcome = match self
            .resolve_bridge_target(config, account_bridge_token.as_deref())
            .await
        {
            Ok((bridge_url, bridge_token)) => {
                let url = format!(
                    "{}/sessions/{account_id}/start",
                    bridge_url.trim_end_matches('/')
                );
                let payload_str = serde_json::to_string(&json!({
                    "session_mode": config.session_mode,
                    "session_token": session_token,
                }))
                .unwrap_or_else(|_| "{}".to_owned());
                let mut req = self
                    .http
                    .post(&url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(payload_str);
                if let Some(tok) = bridge_token.as_deref().filter(|s| !s.is_empty()) {
                    req = req.bearer_auth(tok);
                }
                match req.send().await {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(body_text) = resp.text().await
                            && let Ok(val) = serde_json::from_str::<Value>(&body_text)
                        {
                            BridgeStartOutcome {
                                status: val["status"].as_str().unwrap_or("pairing").to_owned(),
                                qr: val["qr"].as_str().map(str::to_owned),
                                qr_expires_ms: val["qr_expires_ms"].as_i64(),
                                display_name: val["display_name"].as_str().map(str::to_owned),
                                account_handle: val["wxid"]
                                    .as_str()
                                    .or_else(|| val["account_handle"].as_str())
                                    .or_else(|| val["user_id"].as_str())
                                    .map(str::to_owned),
                                last_error: val["error"].as_str().map(str::to_owned),
                            }
                        } else {
                            BridgeStartOutcome {
                                status: "error".into(),
                                qr: None,
                                qr_expires_ms: None,
                                display_name: None,
                                account_handle: None,
                                last_error: Some("WeChat bridge returned unreadable JSON.".into()),
                            }
                        }
                    }
                    Ok(resp) => {
                        let status = resp.status();
                        let err_msg = resp
                            .text()
                            .await
                            .ok()
                            .and_then(|t| {
                                serde_json::from_str::<Value>(&t)
                                    .ok()
                                    .and_then(|v| v["error"].as_str().map(str::to_owned))
                            })
                            .unwrap_or_else(|| format!("WeChat bridge returned HTTP {status}."));
                        BridgeStartOutcome {
                            status: "error".into(),
                            qr: None,
                            qr_expires_ms: None,
                            display_name: None,
                            account_handle: None,
                            last_error: Some(err_msg),
                        }
                    }
                    Err(err) => BridgeStartOutcome {
                        status: "disconnected".into(),
                        qr: None,
                        qr_expires_ms: None,
                        display_name: None,
                        account_handle: None,
                        last_error: Some(format!("Could not reach WeChat bridge: {err}")),
                    },
                }
            }
            Err(err) => BridgeStartOutcome {
                status: if config.has_session {
                    "disconnected".into()
                } else {
                    "pairing".into()
                },
                qr: None,
                qr_expires_ms: None,
                display_name: None,
                account_handle: None,
                last_error: Some(err),
            },
        };
        self.set_live_state(
            account_id,
            LiveState {
                status: outcome.status.clone(),
                last_error: outcome.last_error.clone(),
                qr: outcome.qr.clone(),
                qr_expires_ms: outcome.qr_expires_ms,
            },
        );
        outcome
    }

    pub(crate) async fn bridge_status(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
    ) -> Result<BridgeStartOutcome, String> {
        let (bridge_url, resolved_token) = self
            .resolve_bridge_target(config, bridge_token)
            .await?;
        let url = format!(
            "{}/sessions/{account_id}/status",
            bridge_url.trim_end_matches('/')
        );
        let mut req = self.http.get(&url);
        if let Some(tok) = resolved_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("Could not reach WeChat bridge: {err}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("Could not read WeChat bridge status: {err}"))?;
        if !status.is_success() {
            return Err(format!("WeChat bridge status returned HTTP {status}."));
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|_| "WeChat bridge status returned unreadable JSON.".to_owned())?;
        let mut outcome = BridgeStartOutcome {
            status: val["status"].as_str().unwrap_or("disconnected").to_owned(),
            qr: val["qr"].as_str().map(str::to_owned),
            qr_expires_ms: val["qr_expires_ms"].as_i64(),
            display_name: val["display_name"].as_str().map(str::to_owned),
            account_handle: val["wxid"]
                .as_str()
                .or_else(|| val["account_handle"].as_str())
                .or_else(|| val["user_id"].as_str())
                .map(str::to_owned),
            last_error: val["error"].as_str().map(str::to_owned),
        };
        if outcome.status == "pairing" {
            if let Some(prev) = self.live_state(account_id).filter(|p| p.status == "pairing") {
                if outcome.qr.is_none() {
                    outcome.qr = prev.qr;
                }
                if outcome.qr_expires_ms.is_none() {
                    outcome.qr_expires_ms = prev.qr_expires_ms;
                }
            }
        } else {
            outcome.qr = None;
            outcome.qr_expires_ms = None;
        }
        self.set_live_state(
            account_id,
            LiveState {
                status: outcome.status.clone(),
                last_error: outcome.last_error.clone(),
                qr: outcome.qr.clone(),
                qr_expires_ms: outcome.qr_expires_ms,
            },
        );
        Ok(outcome)
    }

    pub(crate) async fn sync_bridge_once(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
    ) -> Result<SyncOutcome, String> {
        let sync_lock = self.sync_lock_for(account_id);
        let _sync_guard = sync_lock.lock().await;

        let (vault_key, bridge_json, ingest_groups) = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let row: Option<(String, Option<String>, Option<String>, bool, bool)> = db
                .query_row(
                    "SELECT mode, vault_token_key, bridge_config_json, ingest_groups, enabled
                     FROM wechat_accounts WHERE id = ?1",
                    [account_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get::<_, i64>(4)? != 0,
                        ))
                    },
                )
                .optional()
                .map_err(|_| "Could not load WeChat account.".to_owned())?;
            let Some((mode, key, bridge_json, ingest_groups, enabled)) = row else {
                return Err("WeChat account not found.".to_owned());
            };
            if mode != "browser_bridge" {
                return Err(
                    "Bridge sync is only available for Browser Box bridge accounts.".to_owned(),
                );
            }
            if !enabled {
                return Err(
                    "WeChat account is disconnected. Connect it before syncing.".to_owned(),
                );
            }
            (key, bridge_json, ingest_groups)
        };

        let config: BridgeConfig = bridge_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let account_bridge_token = if let Some(ref key) = vault_key {
            load_account_secret(&self.history, vault, key)?
                .and_then(|sec| match sec {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    AccountSecret::Wecom { .. } | AccountSecret::OfficialAccount { .. } => None,
                })
        } else {
            None
        };
        let (bridge_url, bridge_token) = self
            .resolve_bridge_target(&config, account_bridge_token.as_deref())
            .await?;

        let url = format!(
            "{}/sessions/{account_id}/sync",
            bridge_url.trim_end_matches('/')
        );
        let mut req = self.http.post(&url);
        if let Some(tok) = bridge_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("Could not reach WeChat bridge for sync: {err}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("Could not read WeChat bridge sync response: {err}"))?;
        if !status.is_success() {
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("WeChat bridge sync returned HTTP {status}."));
            return Err(detail);
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|_| "WeChat bridge sync returned unreadable JSON.".to_owned())?;
        let raw_messages = val
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut parsed_messages = Vec::with_capacity(raw_messages.len());
        let ts = now();
        for item in raw_messages {
            let Ok(m) = serde_json::from_value::<BridgeSyncMessage>(item.clone()) else {
                continue;
            };
            if m.id.trim().is_empty() || m.chat_id.trim().is_empty() {
                continue;
            }
            let trimmed_chat_type = m.chat_type.trim();
            let is_group = m.is_group
                || (!trimmed_chat_type.is_empty() && !trimmed_chat_type.eq_ignore_ascii_case("user"))
                || m.chat_id.to_ascii_lowercase().ends_with("@chatroom");
            parsed_messages.push(IngestMessage {
                id: m.id,
                chat_id: m.chat_id.clone(),
                chat_type: if is_group {
                    if trimmed_chat_type.is_empty()
                        || trimmed_chat_type.eq_ignore_ascii_case("user")
                    {
                        "group".to_owned()
                    } else {
                        trimmed_chat_type.to_ascii_lowercase()
                    }
                } else {
                    "user".to_owned()
                },
                chat_title: if m.chat_title.trim().is_empty() {
                    m.chat_id.clone()
                } else {
                    m.chat_title
                },
                is_group,
                sender_id: if m.sender_id.trim().is_empty() {
                    m.chat_id
                } else {
                    m.sender_id
                },
                sender_name: m.sender_name,
                from_me: m.from_me,
                body: m.body,
                media_type: m.media_type,
                reply_to_message_id: m.reply_to_message_id,
                timestamp_ms: m.timestamp_ms.unwrap_or(ts),
                raw_json: serde_json::to_string(&item).ok(),
            });
        }

        let mut synced_messages = 0usize;
        let mut newly_inserted = Vec::new();
        let changed = {
            let mut db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let tx = db
                .transaction()
                .map_err(|_| "Could not start WeChat sync transaction.".to_owned())?;
            let still_enabled: bool = tx
                .query_row(
                    "SELECT enabled FROM wechat_accounts WHERE id = ?1",
                    [account_id],
                    |r| Ok(r.get::<_, i64>(0)? != 0),
                )
                .optional()
                .map_err(|_| "Could not verify WeChat account state.".to_owned())?
                .unwrap_or(false);
            if !still_enabled {
                return Ok(SyncOutcome {
                    synced_messages: 0,
                    triggered_events: 0,
                });
            }
            for msg in parsed_messages {
                let outcome = upsert_message_row(&tx, account_id, &msg, ingest_groups)
                    .map_err(|_| "Could not persist WeChat message.".to_owned())?;
                if outcome.stored {
                    synced_messages += 1;
                }
                if outcome.inserted && !msg.from_me {
                    newly_inserted.push(msg);
                }
            }
            let changed = tx
                .execute(
                    "UPDATE wechat_accounts
                     SET last_sync_ms = ?2, last_connected_ms = ?2,
                         status = 'connected', last_error = NULL, updated_ms = ?2
                     WHERE id = ?1 AND enabled = 1",
                    params![account_id, ts],
                )
                .map_err(|_| "Could not update WeChat sync timestamp.".to_owned())?;
            if changed == 1 {
                tx.commit()
                    .map_err(|_| "Could not commit WeChat sync transaction.".to_owned())?;
            }
            changed
        };

        let mut triggered_events = 0usize;
        if changed == 1 {
            self.set_live_state(
                account_id,
                LiveState {
                    status: "connected".into(),
                    last_error: None,
                    qr: None,
                    qr_expires_ms: None,
                },
            );
            if synced_messages > 0 {
                self.history.notify_changed();
            }
            if !newly_inserted.is_empty() {
                triggered_events =
                    fire_inbound_triggers(&self.history, account_id, &newly_inserted);
            }
        }
        Ok(SyncOutcome {
            synced_messages: if changed == 1 { synced_messages } else { 0 },
            triggered_events,
        })
    }

    pub(crate) async fn bridge_send_message(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, SendError> {
        let (bridge_url, resolved_token) = self
            .resolve_bridge_target(config, bridge_token)
            .await
            .map_err(SendError::NotSent)?;
        let url = format!(
            "{}/sessions/{account_id}/send",
            bridge_url.trim_end_matches('/')
        );
        let payload_str = serde_json::to_string(&json!({
            "chat_id": chat_id,
            "text": text,
            "reply_to": reply_to,
        }))
        .map_err(|_| {
            SendError::NotSent("Could not serialize WeChat bridge send payload.".to_owned())
        })?;
        let mut req = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload_str);
        if let Some(tok) = resolved_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) if err.is_connect() => {
                return Err(SendError::NotSent(format!(
                    "Could not connect to WeChat bridge: {err}"
                )));
            }
            Err(err) => {
                return Err(SendError::Unconfirmed(format!(
                    "WeChat bridge send interrupted: {err}"
                )));
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status.is_client_error()
                && status != reqwest::StatusCode::REQUEST_TIMEOUT
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                return Err(SendError::NotSent(format!(
                    "WeChat bridge rejected send (HTTP {status}): {text}"
                )));
            }
            return Err(SendError::Unconfirmed(format!(
                "WeChat bridge returned ambiguous status (HTTP {status}): {text}"
            )));
        }
        let body_text = resp.text().await.map_err(|_| {
            SendError::Unconfirmed("WeChat bridge returned unreadable send receipt.".to_owned())
        })?;
        let val: Value = serde_json::from_str(&body_text).map_err(|_| {
            SendError::Unconfirmed("WeChat bridge returned unreadable send receipt.".to_owned())
        })?;
        val["message_id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| val["message_id"].as_i64().map(|n| n.to_string()))
            .ok_or_else(|| {
                SendError::Unconfirmed("WeChat bridge response missing message_id.".to_owned())
            })
    }

    pub(crate) async fn bridge_logout_remote(
        &self,
        account_id: &str,
        config: &BridgeConfig,
        bridge_token: Option<&str>,
    ) {
        let target = if let Some(url) = config.bridge_url.clone().or_else(Self::default_bridge_url)
        {
            Some((url, bridge_token.map(str::to_owned)))
        } else if let Some(bridge) = self.builtin_bridge.get() {
            Some((bridge.base_url(), Some(bridge.bearer_token().to_owned())))
        } else {
            delete_persisted_session(&secrets_dir(&self.history), account_id);
            None
        };
        let Some((bridge_url, resolved_token)) = target else {
            return;
        };
        let url = format!(
            "{}/sessions/{account_id}/logout",
            bridge_url.trim_end_matches('/')
        );
        let mut req = self.http.post(&url);
        if let Some(tok) = resolved_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let _ = req.send().await;
    }

    pub(crate) async fn send_message_for_account(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, SendError> {
        let (mode, vault_key, bridge_json, is_group_chat) = {
            let db = self.history.db().map_err(|_| {
                SendError::NotSent("Could not open workspace history.".to_owned())
            })?;
            let row: Option<(String, Option<String>, Option<String>, bool, String)> = db
                .query_row(
                    "SELECT mode, vault_token_key, bridge_config_json, enabled, status
                     FROM wechat_accounts WHERE id = ?1",
                    [account_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(|_| SendError::NotSent("Could not read WeChat account.".to_owned()))?;
            let Some((mode, key, bridge_json, enabled, status)) = row else {
                return Err(SendError::NotSent("WeChat account not found.".to_owned()));
            };
            if !enabled || status != "connected" {
                return Err(SendError::NotSent(
                    "WeChat account must be enabled and connected before sending.".to_owned(),
                ));
            }
            let key = key.ok_or_else(|| {
                SendError::NotSent("WeChat account has no stored credentials.".to_owned())
            })?;
            let chat_row: Option<(bool, String)> = db
                .query_row(
                    "SELECT is_group, chat_type FROM wechat_chats WHERE account_id = ?1 AND chat_id = ?2",
                    params![account_id, chat_id],
                    |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)),
                )
                .optional()
                .map_err(|_| SendError::NotSent("Could not read WeChat chat metadata.".to_owned()))?;
            let is_group_chat = chat_id.to_ascii_lowercase().ends_with("@chatroom")
                || chat_row
                    .is_some_and(|(grp, ctype)| grp || !ctype.eq_ignore_ascii_case("user"));
            (mode, key, bridge_json, is_group_chat)
        };

        let secret = load_account_secret(&self.history, vault, &vault_key)
            .map_err(SendError::NotSent)?
            .ok_or_else(|| {
                SendError::NotSent("WeChat credentials not found in secure storage.".to_owned())
            })?;

        match (mode.as_str(), secret) {
            (
                "wecom",
                AccountSecret::Wecom {
                    corp_id,
                    agent_id,
                    corp_secret,
                    ..
                },
            ) => {
                self.wecom_send_message(
                    &corp_id,
                    agent_id,
                    &corp_secret,
                    chat_id,
                    is_group_chat,
                    text,
                )
                .await
            }
            (
                "official_account",
                AccountSecret::OfficialAccount {
                    app_id,
                    app_secret,
                    ..
                },
            ) => {
                self.official_send_message(&app_id, &app_secret, chat_id, text)
                    .await
            }
            (
                "browser_bridge",
                AccountSecret::BrowserBridge { bridge_token, .. },
            ) => {
                let config: BridgeConfig = bridge_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str(raw).ok())
                    .unwrap_or_default();
                self.bridge_send_message(
                    account_id,
                    &config,
                    bridge_token.as_deref(),
                    chat_id,
                    text,
                    reply_to,
                )
                .await
            }
            _ => Err(SendError::NotSent(
                "WeChat credential type does not match account mode.".to_owned(),
            )),
        }
    }

    pub(crate) async fn poll_bridge_once(
        &self,
        account_id: &str,
        vault: Option<&Vault>,
    ) -> Result<bool, String> {
        let row: Option<(String, String, bool, Option<String>, Option<String>)> = {
            let db = self
                .history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            db.query_row(
                "SELECT mode, status, enabled, vault_token_key, bridge_config_json
                 FROM wechat_accounts WHERE id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get::<_, i64>(2)? != 0,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| "Could not load WeChat account.".to_owned())?
        };
        let Some((mode, db_status, enabled, vault_key, bridge_json)) = row else {
            return Ok(false);
        };
        if !enabled || mode != "browser_bridge" {
            return Ok(false);
        }

        let prev_live = self.live_state(account_id);
        let live_status = prev_live
            .as_ref()
            .map(|s| s.status.as_str())
            .unwrap_or(db_status.as_str());
        let is_pairing = db_status == "pairing" || live_status == "pairing";

        if !is_pairing && db_status == "connected" && live_status == "connected" {
            match self.sync_bridge_once(account_id, vault).await {
                Ok(_) => return Ok(true),
                Err(err) => {
                    let changed = if let Ok(db) = self.history.db() {
                        db.execute(
                            "UPDATE wechat_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1 AND enabled = 1",
                            params![account_id, err, now()],
                        )
                        .unwrap_or(0)
                    } else {
                        0
                    };
                    if changed == 1 {
                        self.set_live_state(
                            account_id,
                            LiveState {
                                status: "error".into(),
                                last_error: Some(err.clone()),
                                qr: None,
                                qr_expires_ms: None,
                            },
                        );
                    }
                    return Err(err);
                }
            }
        }

        let config: BridgeConfig = bridge_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let bridge_token = if let Some(ref key) = vault_key {
            load_account_secret(&self.history, vault, key)?
                .and_then(|sec| match sec {
                    AccountSecret::BrowserBridge { bridge_token, .. } => bridge_token,
                    AccountSecret::Wecom { .. } | AccountSecret::OfficialAccount { .. } => None,
                })
        } else {
            None
        };

        match self
            .bridge_status(account_id, &config, bridge_token.as_deref())
            .await
        {
            Ok(outcome) => {
                let ts = now();
                let changed = if let Ok(db) = self.history.db() {
                    db.execute(
                        "UPDATE wechat_accounts
                         SET status = ?2,
                             display_name = COALESCE(?3, display_name),
                             account_handle = COALESCE(?4, account_handle),
                             last_connected_ms = CASE WHEN ?2 = 'connected' THEN ?5 ELSE last_connected_ms END,
                             last_error = ?6,
                             updated_ms = ?5
                         WHERE id = ?1 AND enabled = 1",
                        params![
                            account_id,
                            outcome.status,
                            outcome.display_name,
                            outcome.account_handle,
                            ts,
                            outcome.last_error,
                        ],
                    )
                    .unwrap_or(0)
                } else {
                    0
                };
                if changed == 0 {
                    self.clear_live_state(account_id);
                    return Ok(false);
                }
                self.history.notify_changed();
                Ok(true)
            }
            Err(err) => {
                let changed = if let Ok(db) = self.history.db() {
                    db.execute(
                        "UPDATE wechat_accounts SET last_error = ?2, updated_ms = ?3 WHERE id = ?1 AND enabled = 1",
                        params![account_id, err, now()],
                    )
                    .unwrap_or(0)
                } else {
                    0
                };
                if changed == 1 {
                    if is_pairing {
                        let (qr, qr_expires_ms) = prev_live
                            .as_ref()
                            .map(|p| (p.qr.clone(), p.qr_expires_ms))
                            .unwrap_or((None, None));
                        self.set_live_state(
                            account_id,
                            LiveState {
                                status: "pairing".into(),
                                last_error: Some(err.clone()),
                                qr,
                                qr_expires_ms,
                            },
                        );
                    } else {
                        self.set_live_state(
                            account_id,
                            LiveState {
                                status: "error".into(),
                                last_error: Some(err.clone()),
                                qr: None,
                                qr_expires_ms: None,
                            },
                        );
                    }
                }
                Err(err)
            }
        }
    }

    pub(crate) fn start_poller(self: &Arc<Self>, account_id: &str, vault: Option<Vault>) {
        self.stop_poller(account_id);
        let (tx, mut rx) = watch::channel(false);
        self.pollers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account_id.to_owned(), tx);
        let mgr = Arc::clone(self);
        let id = account_id.to_owned();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut backoff_secs = BRIDGE_POLL_INTERVAL_SECS;
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    let poll_fut = mgr.poll_bridge_once(&id, vault.as_ref());
                    let res = tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() || *rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        res = poll_fut => res,
                    };
                    match res {
                        Ok(false) => break,
                        Ok(true) => {
                            let is_pairing = mgr
                                .live_state(&id)
                                .is_some_and(|s| s.status == "pairing");
                            backoff_secs = if is_pairing {
                                BRIDGE_PAIRING_POLL_INTERVAL_SECS
                            } else {
                                BRIDGE_POLL_INTERVAL_SECS
                            };
                        }
                        Err(_) => {
                            backoff_secs = (backoff_secs * 2).min(120);
                        }
                    }
                    let sleep = tokio::time::sleep(Duration::from_secs(backoff_secs));
                    tokio::select! {
                        _ = rx.changed() => {
                            if *rx.borrow() { break; }
                        }
                        _ = sleep => {}
                    }
                }
            });
        }
    }

    pub(crate) fn stop_poller(&self, account_id: &str) {
        if let Some(tx) = self
            .pollers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id)
        {
            let _ = tx.send(true);
        }
    }

    #[cfg(test)]
    pub(crate) fn has_active_poller(&self, account_id: &str) -> bool {
        self.pollers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(account_id)
    }

    pub(crate) fn start_enabled_accounts(self: &Arc<Self>, vault: Option<Vault>) {
        let Ok(db) = self.history.db() else {
            return;
        };
        let Ok(mut stmt) = db.prepare(
            "SELECT id, bridge_config_json FROM wechat_accounts
             WHERE mode = 'browser_bridge' AND enabled = 1 AND status != 'disconnected'",
        ) else {
            return;
        };
        let rows: Vec<(String, Option<String>)> = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        for (id, bridge_json) in rows {
            let cfg: BridgeConfig = bridge_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            if cfg.bridge_url.is_some() || self.bridge_ready() {
                self.start_poller(&id, vault.clone());
            }
        }
    }
}

enum ApiPostErr {
    InvalidToken,
    Send(SendError),
}

#[cfg(test)]
mod aes_crypto_tests {
    use super::*;

    fn hex_to_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn aes256_sbox_and_nist_fips_197_appendix_c3_vector() {
        for i in 0..=255u8 {
            assert_eq!(AES_INV_SBOX[AES_SBOX[i as usize] as usize], i);
        }
        let key: [u8; 32] =
            hex_to_bytes("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")
                .try_into()
                .unwrap();
        let pt: [u8; 16] = hex_to_bytes("00112233445566778899aabbccddeeff")
            .try_into()
            .unwrap();
        let expected_ct: [u8; 16] = hex_to_bytes("8ea2b7ca516745bfeafc49904b496089")
            .try_into()
            .unwrap();
        let rk = aes256_expand_key(&key);
        let ct = aes256_encrypt_block(&rk, &pt);
        assert_eq!(ct, expected_ct);
        let dec = aes256_decrypt_block(&rk, &ct);
        assert_eq!(dec, pt);
    }

    #[test]
    fn aes256_cbc_nist_sp800_38a_f25_vector() {
        let key: [u8; 32] =
            hex_to_bytes("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
                .try_into()
                .unwrap();
        let iv: [u8; 16] = hex_to_bytes("000102030405060708090a0b0c0d0e0f")
            .try_into()
            .unwrap();
        let plaintext = hex_to_bytes(
            "6bc1bee22e409f96e93d7e117393172a\
             ae2d8a571e03ac9c9eb76fac45af8e51\
             30c81c46a35ce411e5fbc1191a0a52ef\
             f69f2445df4f9b17ad2b417be66c3710",
        );
        let expected_ct = hex_to_bytes(
            "f58c4c04d6e5f1ba779eabfb5f7bfbd6\
             9cfc4e967edb808d679f777bc6702c7d\
             39f23369a9d9bacfa530e26304231461\
             b2eb05e2c39be9fcda6c19078c6a9d1b",
        );
        let ct = aes256_cbc_encrypt(&key, &iv, &plaintext);
        assert_eq!(ct, expected_ct);
        let dec = aes256_cbc_decrypt(&key, &iv, &ct);
        assert_eq!(dec, plaintext);
    }

    #[test]
    fn decode_encoding_aes_key_accepts_tencent_keys_and_rejects_invalid() {
        // Tencent official WXBizMsgCrypt doc example (non-zero trailing 2 bits on 'C')
        let key = decode_encoding_aes_key("jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C").unwrap();
        assert_eq!(key.len(), 32);

        // Zero trailing bits
        let key2 = decode_encoding_aes_key("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg").unwrap();
        assert_eq!(key2.len(), 32);

        // Too short / too long / non-alphanumeric
        assert!(decode_encoding_aes_key("short").is_err());
        assert!(decode_encoding_aes_key(&"A".repeat(44)).is_err());
        assert!(decode_encoding_aes_key(&format!("{}+", "A".repeat(42))).is_err());
        assert!(decode_encoding_aes_key(&format!("{}-", "A".repeat(42))).is_err());
    }

    #[test]
    fn wechat_callback_encrypt_decrypt_roundtrip_and_padding_edge_cases() {
        let aes_key = "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C";
        let corp_id = "wx5823bf96d3bd56c7";
        let rand16 = *b"0123456789abcdef";

        // Exact 32-byte boundary (20 + msg + corp_id = 32 -> 32 bytes of PKCS#7 padding)
        // 20 + len(corp_id=18) = 38; for 64 bytes total, msg_len = 26
        let boundary_msg = "abcdefghijklmnopqrstuvwxyz";
        let ct = encrypt_wechat_callback(aes_key, boundary_msg, corp_id, rand16).unwrap();
        let pt = decrypt_wechat_callback(aes_key, &ct, Some(corp_id)).unwrap();
        assert_eq!(pt, boundary_msg);

        // Receive ID mismatch
        let err = decrypt_wechat_callback(aes_key, &ct, Some("ww_other_corp")).unwrap_err();
        assert_eq!(err, DecryptCallbackError::ReceiveIdMismatch);

        // Corrupt padding byte inside CBC ciphertext
        let key = decode_encoding_aes_key(aes_key).unwrap();
        let iv: [u8; 16] = key[..16].try_into().unwrap();
        let mut bad_plain = vec![0u8; 32];
        bad_plain[31] = 33; // invalid pad > 32
        let bad_ct = base64::engine::general_purpose::STANDARD
            .encode(aes256_cbc_encrypt(&key, &iv, &bad_plain));
        assert!(matches!(
            decrypt_wechat_callback(aes_key, &bad_ct, Some(corp_id)),
            Err(DecryptCallbackError::InvalidPadding(_))
        ));

        // Inconsistent padding bytes (last byte = 4, but preceding byte != 4)
        let mut bad_plain2 = vec![0u8; 32];
        bad_plain2[28] = 4;
        bad_plain2[29] = 4;
        bad_plain2[30] = 3;
        bad_plain2[31] = 4;
        let bad_ct2 = base64::engine::general_purpose::STANDARD
            .encode(aes256_cbc_encrypt(&key, &iv, &bad_plain2));
        assert!(matches!(
            decrypt_wechat_callback(aes_key, &bad_ct2, Some(corp_id)),
            Err(DecryptCallbackError::InvalidPadding(_))
        ));
    }
}
