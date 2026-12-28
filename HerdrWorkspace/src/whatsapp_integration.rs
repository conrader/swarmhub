//! Native WhatsApp Integration: operator REST API, bot-callable MCP tools & CLI, per-bot grant
//! enforcement, FTS5 message search, and operator-approved immutable outbound drafts.

use crate::{
    Workspace, bots,
    helpers::{Action, cli as road},
    history::{History, now},
    whatsapp_accounts::{self, AccountPolicy, RELINK_REQUIRED},
    whatsapp_bridge::{
        BridgeManager, DeleteUnlinkedOutcome, IngestMessage, MediaInfo, MediaMessage,
        OutboundAttachment, ReplyQuote, SendError, StoredMedia, UNLINK_WARNING, is_file_kind,
        load_media, manager_for, random_hex_id, store_media, upsert_message_row,
    },
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post, put},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const MAX_CHATS_LIMIT: usize = 50;
const DEFAULT_CHATS_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 30;
const DEFAULT_SEARCH_LIMIT: usize = 15;
const MAX_READ_LIMIT: usize = 50;
const DEFAULT_READ_LIMIT: usize = 25;
const MAX_DRAFT_BODY_BYTES: usize = 16 * 1024;
const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
const MAX_ATTACHMENT_FILENAME_CHARS: usize = 180;
const MAX_LABEL_CHARS: usize = 80;
const MAX_REPLY_TO_CHARS: usize = 200;
const DEDUP_WINDOW_MS: i64 = 10 * 60 * 1_000;
const BOT_NOTICE_TTL_MS: i64 = 6 * 60 * 60 * 1_000;
/// How long a staged file without a waiting draft is kept: a send may still be reading it.
const SPOOL_GRACE_MS: i64 = 10 * 60 * 1_000;
const UNCONFIRMED_ERROR: &str = "Delivery unconfirmed. Check WhatsApp before resending.";
pub(crate) const STANDING_ALLOWLIST_FILE: &str = "wa-standing-allowlist.json";
const MAX_ALLOWLIST_FILE_BYTES: u64 = 64 * 1024;

static DISPATCHING_DRAFTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

struct DraftDispatchGuard(String);

impl DraftDispatchGuard {
    fn acquire(draft_id: &str) -> Option<Self> {
        let set = DISPATCHING_DRAFTS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(draft_id.to_owned()).then(|| Self(draft_id.to_owned()))
    }
}

impl Drop for DraftDispatchGuard {
    fn drop(&mut self) {
        if let Some(set) = DISPATCHING_DRAFTS.get() {
            set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
        }
    }
}

pub(crate) const CLI_USAGE: &str = "WhatsApp:
  swarmhub-herdr whatsapp chats [--account ID] [--limit N]
  swarmhub-herdr whatsapp search QUERY [--account ID] [--chat JID] [--limit N]
  swarmhub-herdr whatsapp read CHAT_JID [--account ID] [--limit N]
  swarmhub-herdr whatsapp media CHAT_JID MESSAGE_ID [--account ID]
  swarmhub-herdr whatsapp draft CHAT_JID [BODY] [--account ID] [--recipient NAME] [--reply-to MSG_ID] [--file PATH] [--filename NAME] [--voice-note] [--mode approval|auto|self_chat]
  swarmhub-herdr whatsapp send [--account ID] [--recipient NAME] [--reply-to MSG_ID] [--file PATH] [--filename NAME] [--voice-note] CHAT_JID [BODY]";

pub(crate) const SEND_CLI_USAGE: &str = "Usage:
  swarmhub-herdr whatsapp send [--account ID] [--recipient NAME] [--reply-to MSG_ID] [--file PATH] [--filename NAME] [--voice-note] CHAT_JID [BODY]

Send a WhatsApp message or file attachment directly (requires 'read_send' or 'send_only' grant):
  CHAT_JID          Destination JID (e.g. 15551234567@s.whatsapp.net, 123456789012345@lid, or 120363...@g.us)
  BODY              Message text, or optional caption when --file PATH is provided
  --file PATH       Attach a local image, video, audio file, PDF, or document (max 25 MiB; relative CLI paths resolve against cwd; MCP/API requires an absolute path)
  --filename NAME   Override the display filename for --file PATH
  --voice-note      Send --file PATH as a voice note (OGG/Opus only, without BODY)
  --account ID      WhatsApp account ID or label when multiple accounts are granted
  --recipient NAME  Optional human-readable recipient or group name
  --reply-to MSG_ID Optional WhatsApp message ID to quote-reply to";

/// Bot-callable WhatsApp operations. Excludes approve/account management; direct send requires an
/// explicit `read_send` or `send_only` grant from the operator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Command {
    Chats {
        #[serde(default)]
        account_id: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Search {
        #[serde(default)]
        account_id: Option<String>,
        query: String,
        #[serde(default)]
        chat_jid: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Read {
        #[serde(default)]
        account_id: Option<String>,
        chat_jid: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Downloads the file of one message, if that has not happened yet, and returns its local path.
    Media {
        #[serde(default)]
        account_id: Option<String>,
        chat_jid: String,
        message_id: String,
    },
    Draft {
        #[serde(default)]
        account_id: Option<String>,
        chat_jid: String,
        #[serde(default)]
        recipient_name: Option<String>,
        /// Message text, or an optional caption when `file_path` is given.
        #[serde(default)]
        body: String,
        /// Optional WhatsApp message ID to quote-reply to.
        #[serde(default)]
        reply_to: Option<String>,
        /// `approval` (default): queue in `whatsapp_outbound_drafts` with an actionable draft
        /// approval card in the calling bot's chat (or send directly if the `(chat_jid, bot)` pair
        /// is pre-approved in `wa-standing-allowlist.json`).
        /// `auto`: require a standing-allowlist match and fail closed if not allowlisted.
        /// `self_chat`: also preview the draft into the owner's own self-chat (requires
        /// `self_chat_drafts = 1`); never delivers to third parties.
        #[serde(default)]
        mode: Option<String>,
        /// Optional local file to attach (up to 25 MiB). It is copied now: the approved draft sends that copy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        /// Optional display filename override for the attached file.
        #[serde(default, alias = "file_name", skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        /// Send the file as a voice note (OGG/Opus only).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        as_voice_note: bool,
    },
    Send {
        #[serde(default)]
        account_id: Option<String>,
        chat_jid: String,
        #[serde(default)]
        recipient_name: Option<String>,
        #[serde(default)]
        body: String,
        /// Optional WhatsApp message ID to quote-reply to.
        #[serde(default)]
        reply_to: Option<String>,
        /// Optional local file path to attach (images, videos, audio, PDFs, or documents up to 25 MiB).
        #[serde(default)]
        file_path: Option<String>,
        /// Optional display filename override for the attached file.
        #[serde(default, alias = "file_name")]
        filename: Option<String>,
        /// Send the file as a voice note (OGG/Opus only).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        as_voice_note: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BotGrant {
    pub bot_name: String,
    pub access: String,
    pub allow_groups: bool,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OutboundDraft {
    pub id: String,
    pub account_id: String,
    pub bot_name: String,
    pub chat_jid: String,
    pub recipient_name: String,
    pub body: String,
    pub reply_to: Option<String>,
    pub status: String,
    pub card_id: Option<String>,
    pub provider_msg_id: Option<String>,
    pub decided_by: Option<String>,
    pub policy_ref: Option<String>,
    pub sent_ms: Option<i64>,
    pub error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_mimetype: Option<String>,
    /// `image`, `video`, `audio`, `voice` or `document`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
    /// The staged copy. Server-internal, so neither the app nor a bot sees it.
    #[serde(skip)]
    file_path: Option<String>,
    #[serde(skip)]
    file_sha256: Option<String>,
}

impl OutboundDraft {
    /// The staged file and its caption, or `None` for a plain message. `body` ends with the marker line that
    /// names the file. Without it the text no longer says what would be sent, so nothing is.
    fn attachment(&self, body: &str) -> Result<Option<(OutboundAttachment, String)>, String> {
        let Some(file_path) = self.file_path.clone() else {
            return Ok(None);
        };
        let (Some(file_name), Some(mimetype), Some(media_type), Some(size_bytes)) = (
            self.file_name.clone(),
            self.file_mimetype.clone(),
            self.file_kind.clone(),
            self.file_size.and_then(|size| u64::try_from(size).ok()),
        ) else {
            return Err("The draft's file details are incomplete. Create a new draft.".into());
        };
        let attachment = OutboundAttachment {
            file_path,
            mimetype,
            file_name,
            media_type,
            size_bytes,
        };
        let marker = attachment_marker(&attachment);
        let caption = body
            .trim_end()
            .strip_suffix(marker.as_str())
            .and_then(|rest| if rest.is_empty() { Some("") } else { rest.strip_suffix('\n') })
            .ok_or_else(|| {
                format!(
                    "The edited draft no longer ends with its file line `{marker}`; blocked for safety. Create a new draft to change or drop the file."
                )
            })?;
        let caption = validate_optional_caption(caption.trim_end())?;
        if !caption.is_empty() && matches!(attachment.media_type.as_str(), "audio" | "voice") {
            return Err("WhatsApp audio cannot carry text. Send the text as its own message.".into());
        }
        Ok(Some((attachment, caption)))
    }

    /// The body after the operator edited it on the card.
    fn edited_body(&self, raw: &str) -> Result<String, String> {
        let normalized = raw.replace("\r\n", "\n");
        match self.attachment(&normalized)? {
            Some((attachment, caption)) => Ok(format_attachment_audit_body(&caption, &attachment)),
            None => validate_draft_body(raw),
        }
    }
}

fn default_allowlist_version() -> u32 {
    1
}

/// Operator-configured standing allowlist (`wa-standing-allowlist.json`, next to `workspace.sqlite3`).
/// Absent or empty by default so clean installs never auto-send to any third party.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StandingAllowlistFile {
    #[serde(default = "default_allowlist_version")]
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<StandingAllowlistEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StandingAllowlistEntry {
    pub chat_jid: String,
    pub label: String,
    pub policy_ref: String,
    pub allowed_bots: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AccountSummary {
    pub id: String,
    pub label: String,
    pub phone_number: Option<String>,
    pub jid: Option<String>,
    pub status: String,
    pub enabled: bool,
    pub ingest_groups: bool,
    pub self_chat_drafts: bool,
    pub last_connected_ms: Option<i64>,
    pub last_error: Option<String>,
    pub cleanup_failed: bool,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub chat_count: i64,
    pub message_count: i64,
    pub qr: Option<String>,
    pub qr_expires_ms: Option<i64>,
    pub pairing_code: Option<String>,
    pub pairing_code_expires_ms: Option<i64>,
    #[serde(flatten)]
    pub policy: AccountPolicy,
    pub owner_bot_name: Option<String>,
    /// The phone unlinked this bot's number: show "Link again".
    pub needs_relink: bool,
    /// Unknown senders waiting for the person's decision.
    pub contact_requests: i64,
    pub grants: Vec<BotGrant>,
    pub pending_drafts: Vec<OutboundDraft>,
}

#[derive(Clone, Debug, Serialize)]
struct AccountsResponse {
    accounts: Vec<AccountSummary>,
    bots: Vec<String>,
    bridge_ready: bool,
    bridge_dir: String,
    bridge_hint: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct QrResponse {
    account_id: String,
    status: String,
    qr: Option<String>,
    expires_ms: Option<i64>,
    pairing_code: Option<String>,
    pairing_code_expires_ms: Option<i64>,
    pairing_phone: Option<String>,
    last_error: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAccountBody {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    ingest_groups: Option<bool>,
    #[serde(default)]
    self_chat_drafts: Option<bool>,
    /// Links by a code for this phone number instead of the QR.
    #[serde(default)]
    pairing_phone: Option<String>,
    #[serde(default)]
    purpose: Option<String>,
    /// The owner's id; its name works too.
    #[serde(default, alias = "owner_bot")]
    owner_bot_id: Option<String>,
    #[serde(default)]
    contact_policy: Option<String>,
    #[serde(default)]
    inbound_wake_enabled: Option<bool>,
    #[serde(default, deserialize_with = "whatsapp_accounts::present")]
    rate_limit_account_10m: Option<Option<i64>>,
    #[serde(default, deserialize_with = "whatsapp_accounts::present")]
    rate_limit_chat_10m: Option<Option<i64>>,
    #[serde(default, deserialize_with = "whatsapp_accounts::present")]
    active_hours: Option<Option<whatsapp_accounts::ActiveHours>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchAccountBody {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    ingest_groups: Option<bool>,
    #[serde(default)]
    self_chat_drafts: Option<bool>,
    #[serde(default)]
    purpose: Option<String>,
    /// The owner's id; its name works too.
    #[serde(default, alias = "owner_bot")]
    owner_bot_id: Option<String>,
    #[serde(default)]
    contact_policy: Option<String>,
    #[serde(default)]
    inbound_wake_enabled: Option<bool>,
    #[serde(default, deserialize_with = "whatsapp_accounts::present")]
    rate_limit_account_10m: Option<Option<i64>>,
    #[serde(default, deserialize_with = "whatsapp_accounts::present")]
    rate_limit_chat_10m: Option<Option<i64>>,
    #[serde(default, deserialize_with = "whatsapp_accounts::present")]
    active_hours: Option<Option<whatsapp_accounts::ActiveHours>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantEntryInput {
    bot_name: String,
    access: String,
    #[serde(default)]
    allow_groups: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PutGrantsBody {
    Batch { grants: Vec<GrantEntryInput> },
    Single(GrantEntryInput),
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectDraftBody {
    #[serde(default)]
    dismiss_approved: bool,
    #[serde(default)]
    reason: Option<String>,
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new()
        .route(
            "/api/integrations/whatsapp/accounts",
            get(list_accounts_http).post(create_account_http),
        )
        .route(
            "/api/integrations/whatsapp/accounts/{id}",
            patch(patch_account_http).delete(delete_account_http),
        )
        .route("/api/integrations/whatsapp/accounts/{id}/qr", get(account_qr_http))
        .route("/api/integrations/whatsapp/accounts/{id}/connect", post(connect_account_http))
        .route("/api/integrations/whatsapp/accounts/{id}/disconnect", post(disconnect_account_http))
        .route("/api/integrations/whatsapp/accounts/{id}/logout", post(logout_account_http))
        .route("/api/integrations/whatsapp/accounts/{id}/grants", put(put_grants_http))
        .route("/api/integrations/whatsapp/drafts/{id}/approve", post(approve_draft_http))
        .route("/api/integrations/whatsapp/drafts/{id}/reject", post(reject_draft_http))
        .merge(whatsapp_accounts::routes())
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn validate_label(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_LABEL_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!(
            "Account label must be 1 to {MAX_LABEL_CHARS} plain characters."
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_access(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok("none"),
        "read" => Ok("read"),
        "read_draft" => Ok("read_draft"),
        "send_only" => Ok("send_only"),
        "read_send" => Ok("read_send"),
        _ => Err("access must be 'none', 'read', 'read_draft', 'send_only', or 'read_send'.".into()),
    }
}

fn access_allows_read(access: &str) -> bool {
    matches!(access, "read" | "read_draft" | "read_send")
}

fn access_allows_draft(access: &str) -> bool {
    matches!(access, "read_draft" | "read_send" | "send_only")
}

fn access_allows_direct_send(access: &str) -> bool {
    matches!(access, "read_send" | "send_only")
}

fn validate_chat_jid(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let valid = trimmed.split_once('@').is_some_and(|(user, domain)| {
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        match domain {
            "s.whatsapp.net" | "lid" => digits(user),
            "g.us" => digits(user) || user.split_once('-').is_some_and(|(a,b)| digits(a) && digits(b)),
            _ => false,
        }
    });
    if !valid || trimmed.len() > 160 || raw != trimmed
    {
        return Err("chat_jid must be a WhatsApp user or group JID without whitespace.".into());
    }
    Ok(trimmed.to_owned())
}

fn validate_draft_body(raw: &str) -> Result<String, String> {
    let normalized = raw.replace("\r\n", "\n");
    if normalized.trim().is_empty() {
        return Err("Draft body must not be empty.".into());
    }
    if normalized.len() > MAX_DRAFT_BODY_BYTES {
        return Err(format!(
            "Draft body must be at most {} bytes.",
            MAX_DRAFT_BODY_BYTES
        ));
    }
    if normalized
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err("Draft body contains invalid control characters.".into());
    }
    Ok(normalized)
}

fn validate_reply_to(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if raw != trimmed
        || trimmed.is_empty()
        || trimmed.len() > MAX_REPLY_TO_CHARS
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-@/+=".contains(&b))
    {
        return Err(
            "reply_to must be a clean non-empty WhatsApp message ID without whitespace or control characters."
                .into(),
        );
    }
    Ok(trimmed.to_owned())
}

fn validate_optional_caption(raw: &str) -> Result<String, String> {
    let normalized = raw.replace("\r\n", "\n");
    if normalized.trim().is_empty() {
        return Ok(String::new());
    }
    if normalized.len() > MAX_DRAFT_BODY_BYTES {
        return Err(format!(
            "Caption must be at most {} bytes.",
            MAX_DRAFT_BODY_BYTES
        ));
    }
    if normalized
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err("Caption contains invalid control characters.".into());
    }
    Ok(normalized)
}

fn validate_explicit_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.chars().count() > MAX_ATTACHMENT_FILENAME_CHARS
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!(
            "Attachment filename must be 1 to {MAX_ATTACHMENT_FILENAME_CHARS} plain characters without path separators or control characters."
        ));
    }
    Ok(trimmed.to_owned())
}

fn sanitize_attachment_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .take(MAX_ATTACHMENT_FILENAME_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "attachment".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn lexically_normalize_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let is_abs = replaced.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for segment in replaced.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if is_abs {
                stack.pop();
            } else if let Some(&last) = stack.last()
                && last != ".."
                && last != "~"
            {
                stack.pop();
            } else {
                stack.push("..");
            }
        } else {
            stack.push(segment);
        }
    }
    if is_abs {
        format!("/{}", stack.join("/"))
    } else if stack.is_empty() {
        ".".to_owned()
    } else {
        stack.join("/")
    }
}

fn is_blocked_attachment_path(raw: &str) -> bool {
    let normalized = lexically_normalize_path(raw);
    let lower = normalized.to_ascii_lowercase();
    let without_tilde = lower
        .strip_prefix("~/")
        .or_else(|| lower.strip_prefix('~'))
        .unwrap_or(lower.as_str());

    for prefix in [
        "/etc",
        "/private/etc",
        "/proc",
        "/sys",
        "/dev",
        "/system",
        "/private/var/db/dslocal",
        "/var/db/dslocal",
        "/private/var/root",
        "/var/root",
        "/root",
    ] {
        if lower == prefix || lower.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }

    for fragment in [
        "/.config/swarmhub-herdr",
        "/.config/gh/",
        "/.config/gcloud/",
        "/library/keychains/",
    ] {
        if lower.contains(fragment)
            || without_tilde.starts_with(fragment.trim_start_matches('/'))
        {
            return true;
        }
    }

    let segments: Vec<&str> = without_tilde
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    for &seg in &segments {
        if matches!(
            seg,
            ".ssh" | ".aws" | ".gnupg" | ".kube" | ".docker" | "keychains" | "swarmhub-herdr"
        ) {
            return true;
        }
    }

    if let Some(&base) = segments.last() {
        if matches!(
            base,
            "workspace.sqlite3"
                | "workspace.sqlite3-wal"
                | "workspace.sqlite3-shm"
                | "vault.key"
                | "creds.json"
                | "wa-standing-allowlist.json"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | "authorized_keys"
                | "known_hosts"
                | ".npmrc"
                | ".netrc"
                | ".pypirc"
                | "credentials"
                | "credentials.json"
                | "secrets.json"
                | "secrets.yaml"
                | "secrets.yml"
                | "secrets.toml"
                | "shadow"
                | "passwd"
                | "master.passwd"
                | "sudoers"
                | ".env"
        ) || base.starts_with(".env.")
            || base.ends_with(".env")
            || base.starts_with("id_rsa.")
            || base.starts_with("id_ed25519.")
            || base.starts_with("id_ecdsa.")
            || base.ends_with(".pem")
            || base.ends_with(".key")
            || base.ends_with(".p12")
            || base.ends_with(".pfx")
            || base.ends_with(".kdbx")
            || base.ends_with(".keychain")
            || base.ends_with(".keychain-db")
            || base.ends_with(".sqlite3")
            || base.ends_with(".sqlite3-wal")
            || base.ends_with(".sqlite3-shm")
        {
            return true;
        }
    }

    false
}

fn infer_mime_type(path: &FsPath, file_name: &str, head: &[u8]) -> &'static str {
    let ext = FsPath::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .or_else(|| path.extension().and_then(|e| e.to_str()))
        .map(|s| s.to_ascii_lowercase());
    let ext_str = ext.as_deref().unwrap_or("");

    // Magic-byte sniffing first.
    if head.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        return "image/jpeg";
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return "image/webp";
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        return "audio/wav";
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        return match ext_str {
            "m4a" => "audio/mp4",
            "mov" => "video/quicktime",
            _ => "video/mp4",
        };
    }
    if head.starts_with(b"ID3") {
        return "audio/mpeg";
    }
    if head.starts_with(b"OggS") {
        return "audio/ogg";
    }
    if head.starts_with(b"\x1F\x8B") {
        return "application/gzip";
    }
    if head.starts_with(b"PK\x03\x04")
        || head.starts_with(b"PK\x05\x06")
        || head.starts_with(b"PK\x07\x08")
    {
        return match ext_str {
            "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            _ => "application/zip",
        };
    }

    // Extension fallback.
    match ext_str {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "doc" => "application/msword",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xls" => "application/vnd.ms-excel",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "ppt" => "application/vnd.ms-powerpoint",
        "txt" | "log" | "md" | "markdown" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "zip" => "application/zip",
        "gz" | "gzip" => "application/gzip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "amr" => "audio/amr",
        "3gp" => "video/3gpp",
        _ => "application/octet-stream",
    }
}

struct SpoolFileGuard {
    path: Option<PathBuf>,
}

impl Drop for SpoolFileGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
        }
    }
}

struct StagedAttachment {
    attachment: OutboundAttachment,
    sha256: String,
    is_opus: bool,
    spool_guard: SpoolFileGuard,
}

impl StagedAttachment {
    /// How WhatsApp shows the file. Audio has no caption there, so audio with a caption goes as a document.
    fn choose_kind(&mut self, has_caption: bool, as_voice_note: bool) -> Result<(), String> {
        let mimetype = self.attachment.mimetype.as_str();
        let ogg_opus = mimetype == "audio/ogg" && self.is_opus;
        if as_voice_note {
            if !ogg_opus {
                return Err(
                    "A voice note must be an OGG/Opus file. Convert it first, for example with `ffmpeg -i in.mp3 -ac 1 -c:a libopus out.ogg`."
                        .into(),
                );
            }
            if has_caption {
                return Err("A voice note cannot carry text. Send the text as its own message.".into());
            }
        }
        let kind = match mimetype {
            _ if as_voice_note => "voice",
            "image/jpeg" | "image/png" | "image/webp" => "image",
            "video/mp4" | "video/3gpp" => "video",
            "audio/mpeg" | "audio/mp4" | "audio/aac" | "audio/amr" if !has_caption => "audio",
            "audio/ogg" if ogg_opus && !has_caption => "audio",
            _ => "document",
        };
        self.attachment.media_type = kind.to_owned();
        if ogg_opus {
            self.attachment.mimetype = "audio/ogg; codecs=opus".to_owned();
        }
        Ok(())
    }

    /// The staged copy now belongs to a stored draft and stays until that draft is done.
    fn keep(mut self) -> OutboundAttachment {
        self.spool_guard.path = None;
        self.attachment.clone()
    }
}

fn file_sha256(path: &FsPath) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => context.update(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    let digest = context.finish();
    let bytes: &[u8] = digest.as_ref();
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn outbound_spool_dir(history: &History) -> Option<PathBuf> {
    Some(history.file().parent()?.join("whatsapp").join("outbound-spool"))
}

/// The file that was approved is the file that is sent.
fn check_staged_file(attachment: &OutboundAttachment, sha256: Option<&str>) -> Result<(), String> {
    let path = FsPath::new(&attachment.file_path);
    let intact = fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.len() == attachment.size_bytes)
        && sha256.is_some()
        && file_sha256(path).ok().as_deref() == sha256;
    if intact {
        Ok(())
    } else {
        Err("The draft's file is gone or was changed. Create a new draft.".into())
    }
}

fn remove_staged_file(history: &History, path: &str) {
    let path = FsPath::new(path);
    if path.parent().is_some() && path.parent() == outbound_spool_dir(history).as_deref() {
        let _ = fs::remove_file(path);
    }
}

/// Deletes staged files that no draft needs any more: those of drafts that were sent, rejected, withdrawn or
/// failed, and of removed accounts.
pub(crate) fn sweep_outbound_spool(history: &History, now_ms: i64) {
    let Some(entries) = outbound_spool_dir(history).and_then(|dir| fs::read_dir(dir).ok()) else {
        return;
    };
    let cutoff = now_ms.saturating_sub(SPOOL_GRACE_MS);
    let old: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|age| i64::try_from(age.as_millis()).ok())
                .is_some_and(|at_ms| at_ms < cutoff)
        })
        .map(|entry| entry.path())
        .collect();
    if old.is_empty() {
        return;
    }
    let Ok(db) = history.db() else { return };
    for path in old {
        let needed = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_outbound_drafts
                               WHERE file_path = ?1
                                 AND (status = 'pending' OR (status = 'approved' AND error IS NULL)
                                      OR updated_ms > ?2))",
                params![path.to_str(), cutoff],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(true);
        if !needed {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Stages the file a bot wants to send. The caller has checked the bot's grant.
fn stage_attachment(
    history: &History,
    raw_path: &str,
    filename: Option<&str>,
    caption: &str,
    as_voice_note: bool,
) -> Result<StagedAttachment, String> {
    let mut staged = validate_attachment_file(raw_path, filename, history.file().parent())?;
    staged.choose_kind(!caption.is_empty(), as_voice_note)?;
    Ok(staged)
}

fn check_file_arguments(
    file_path: Option<&str>,
    filename: Option<&str>,
    as_voice_note: bool,
) -> Result<(), String> {
    if file_path.is_some() {
        return Ok(());
    }
    if filename.is_some() {
        return Err("`filename` requires `file_path`.".into());
    }
    if as_voice_note {
        return Err("`as_voice_note` requires `file_path`.".into());
    }
    Ok(())
}

/// Records the staged file on its draft row.
fn save_draft_file(
    tx: &Transaction<'_>,
    draft_id: &str,
    staged: &StagedAttachment,
) -> Result<(), String> {
    let attachment = &staged.attachment;
    tx.execute(
        "UPDATE whatsapp_outbound_drafts
         SET file_path = ?2, file_name = ?3, file_mimetype = ?4, file_kind = ?5, file_size = ?6, file_sha256 = ?7
         WHERE id = ?1",
        params![
            draft_id,
            attachment.file_path,
            attachment.file_name,
            attachment.mimetype,
            attachment.media_type,
            i64::try_from(attachment.size_bytes).unwrap_or(i64::MAX),
            staged.sha256,
        ],
    )
    .map_err(|_| "Could not store the WhatsApp draft's file.".to_owned())?;
    Ok(())
}

fn attachment_json(attachment: &OutboundAttachment) -> Value {
    json!({
        "file_name": attachment.file_name,
        "mimetype": attachment.mimetype,
        "media_type": attachment.media_type,
        "size_bytes": attachment.size_bytes,
    })
}

fn read_head_bytes(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

fn is_protected_state_subpath(path: &FsPath, state_dir: &FsPath) -> bool {
    let sd_norm = state_dir.to_str().map(lexically_normalize_path);
    let canon_sd = fs::canonicalize(state_dir).ok();
    for protected in ["whatsapp", "vault", "browser_box"] {
        if path.starts_with(state_dir.join(protected)) {
            return true;
        }
        if let Some(ref sd_n) = sd_norm
            && path.starts_with(FsPath::new(sd_n).join(protected))
        {
            return true;
        }
        if let Some(ref csd) = canon_sd
            && path.starts_with(csd.join(protected))
        {
            return true;
        }
    }
    false
}

fn validate_attachment_file(
    raw_path: &str,
    raw_filename: Option<&str>,
    state_dir: Option<&FsPath>,
) -> Result<StagedAttachment, String> {
    if raw_path.trim().is_empty() {
        return Err("Attachment file_path must not be empty.".into());
    }
    if raw_path.contains('\0') || raw_path.chars().any(char::is_control) {
        return Err("Attachment file_path contains invalid control characters.".into());
    }
    let trimmed = raw_path.trim();
    let lexical_normalized = lexically_normalize_path(trimmed);
    if is_blocked_attachment_path(&lexical_normalized) {
        return Err("Attachment path is blocked for security reasons.".into());
    }
    if !FsPath::new(trimmed).is_absolute() {
        return Err(
            "Attachment file_path must be an absolute path (for CLI usage, relative --file paths are resolved automatically against your current directory)."
                .into(),
        );
    }
    if let Some(sd) = state_dir
        && is_protected_state_subpath(FsPath::new(&lexical_normalized), sd)
    {
        return Err("Attachment path is blocked for security reasons.".into());
    }

    let explicit_name = match raw_filename {
        Some(name) => Some(validate_explicit_filename(name)?),
        None => None,
    };

    let lmeta = fs::symlink_metadata(FsPath::new(trimmed)).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => "Attachment file not found.".to_owned(),
        io::ErrorKind::PermissionDenied => "Attachment file is not readable.".to_owned(),
        _ => "Attachment file could not be accessed.".to_owned(),
    })?;
    if lmeta.file_type().is_symlink() {
        return Err("Attachment path must not be a symbolic link.".into());
    }
    if !lmeta.is_file() {
        return Err(
            "Attachment path must be a regular file (directories, FIFOs, and devices are not allowed)."
                .into(),
        );
    }

    let canonical = fs::canonicalize(FsPath::new(trimmed))
        .map_err(|_| "Could not resolve attachment file path.".to_owned())?;
    let canonical_str = canonical
        .to_str()
        .ok_or_else(|| "Attachment path must be valid UTF-8.".to_owned())?;
    if is_blocked_attachment_path(canonical_str) {
        return Err("Attachment path is blocked for security reasons.".into());
    }
    if let Some(sd) = state_dir
        && is_protected_state_subpath(&canonical, sd)
    {
        return Err("Attachment path is blocked for security reasons.".into());
    }

    // On Unix, open with O_NOFOLLOW | O_NONBLOCK to prevent symlink races and FIFO blocking.
    let mut open_opts = OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = open_opts
        .open(&canonical)
        .map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => "Attachment file not found.".to_owned(),
            io::ErrorKind::PermissionDenied => "Attachment file is not readable.".to_owned(),
            _ => "Could not open attachment file.".to_owned(),
        })?;
    let meta = file
        .metadata()
        .map_err(|_| "Could not inspect attachment file.".to_owned())?;
    if !meta.is_file() {
        return Err(
            "Attachment path must be a regular file (directories, FIFOs, and devices are not allowed)."
                .into(),
        );
    }
    let initial_size = meta.len();
    if initial_size == 0 {
        return Err("Attachment file is empty (0 bytes).".into());
    }
    if initial_size > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "Attachment file exceeds the 25 MiB limit ({initial_size} bytes)."
        ));
    }

    // Read magic-byte header and copy bounded bytes from THIS exact open handle into a private
    // 0600 spool file so worker.mjs never reopens the caller-controlled path (closes TOCTOU gap).
    let mut head = [0u8; 64];
    let head_len = read_head_bytes(&mut file, &mut head)
        .map_err(|_| "Could not read attachment file.".to_owned())?;
    if head_len == 0 {
        return Err("Attachment file is empty (0 bytes).".into());
    }

    let spool_dir = match state_dir {
        Some(sd) => {
            let dir = sd.join("whatsapp").join("outbound-spool");
            fs::create_dir_all(&dir)
                .map_err(|_| "Could not create private attachment spool directory.".to_owned())?;
            #[cfg(unix)]
            {
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            }
            dir
        }
        None => std::env::temp_dir(),
    };
    let spool_path = spool_dir.join(format!("wa-spool-{}.tmp", random_hex_id()));
    let spool_path_str = spool_path
        .to_str()
        .ok_or_else(|| "Attachment spool path must be valid UTF-8.".to_owned())?
        .to_owned();
    let mut spool_opts = OpenOptions::new();
    spool_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        spool_opts.mode(0o600);
    }
    let mut spool_file = spool_opts
        .open(&spool_path)
        .map_err(|_| "Could not create private attachment spool file.".to_owned())?;
    let spool_guard = SpoolFileGuard { path: Some(spool_path.clone()) };

    spool_file
        .write_all(&head[..head_len])
        .map_err(|_| "Could not write attachment spool file.".to_owned())?;
    let remaining_limit = (MAX_ATTACHMENT_BYTES + 1).saturating_sub(head_len as u64);
    let copied_rest = io::copy(&mut file.take(remaining_limit), &mut spool_file)
        .map_err(|_| "Could not copy attachment into private spool file.".to_owned())?;
    let size_bytes = (head_len as u64).saturating_add(copied_rest);
    if size_bytes == 0 {
        return Err("Attachment file is empty (0 bytes).".into());
    }
    if size_bytes > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "Attachment file exceeds the 25 MiB limit ({size_bytes} bytes)."
        ));
    }
    spool_file
        .flush()
        .map_err(|_| "Could not flush attachment spool file.".to_owned())?;
    drop(spool_file);
    let sha256 = file_sha256(&spool_path)
        .map_err(|_| "Could not read the attachment spool file.".to_owned())?;

    let file_name = match explicit_name {
        Some(name) => name,
        None => {
            let base = canonical
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("attachment");
            sanitize_attachment_filename(base)
        }
    };

    let mimetype = infer_mime_type(&canonical, &file_name, &head[..head_len]);
    let media_type = if matches!(mimetype, "image/jpeg" | "image/png" | "image/webp") {
        "image"
    } else {
        "document"
    };

    Ok(StagedAttachment {
        attachment: OutboundAttachment {
            file_path: spool_path_str,
            mimetype: mimetype.to_owned(),
            file_name,
            media_type: media_type.to_owned(),
            size_bytes,
        },
        sha256,
        is_opus: head[..head_len].windows(8).any(|window| window == b"OpusHead"),
        spool_guard,
    })
}

fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let size = bytes as f64;
    if size < KB {
        format!("{bytes} B")
    } else if size < KB * KB {
        format!("{:.0} KB", size / KB)
    } else {
        format!("{:.1} MB", size / KB / KB)
    }
}

/// The line that names the file on the approval card, in the drafts list and in the duplicate guard. It is part
/// of the text because every app version shows that, while an unknown header line would break the card.
fn attachment_marker(attachment: &OutboundAttachment) -> String {
    let kind = match attachment.media_type.as_str() {
        "voice" => "voice note",
        other => other,
    };
    format!("[{kind}: {}, {}]", attachment.file_name, human_size(attachment.size_bytes))
}

fn format_attachment_audit_body(caption: &str, attachment: &OutboundAttachment) -> String {
    let marker = attachment_marker(attachment);
    if caption.is_empty() {
        marker
    } else {
        format!("{caption}\n{marker}")
    }
}

fn normalize_dedup_body(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn load_standing_allowlist(history: &History) -> Result<StandingAllowlistFile, String> {
    let path = history.file().with_file_name(STANDING_ALLOWLIST_FILE);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(StandingAllowlistFile {
                version: 1,
                entries: Vec::new(),
            });
        }
        Err(_) => {
            return Err(format!(
                "Could not read {STANDING_ALLOWLIST_FILE}; refusing standing-policy auto-send."
            ));
        }
    };
    let mut raw = String::new();
    let mut limited = file.take(MAX_ALLOWLIST_FILE_BYTES + 1);
    limited
        .read_to_string(&mut raw)
        .map_err(|_| format!("Could not read {STANDING_ALLOWLIST_FILE} as UTF-8."))?;
    if raw.len() as u64 > MAX_ALLOWLIST_FILE_BYTES {
        return Err(format!(
            "{STANDING_ALLOWLIST_FILE} exceeds the {MAX_ALLOWLIST_FILE_BYTES}-byte limit."
        ));
    }
    let mut parsed: StandingAllowlistFile = serde_json::from_str(&raw)
        .map_err(|_| format!("{STANDING_ALLOWLIST_FILE} is not valid JSON or has unknown fields."))?;
    validate_and_normalize_standing_allowlist(&mut parsed)?;
    Ok(parsed)
}

fn validate_and_normalize_standing_allowlist(policy: &mut StandingAllowlistFile) -> Result<(), String> {
    if policy.version != 1 {
        return Err(format!(
            "Unsupported {STANDING_ALLOWLIST_FILE} version {} (expected 1).",
            policy.version
        ));
    }
    let mut seen_jids = HashSet::new();
    for entry in &mut policy.entries {
        let jid = validate_chat_jid(&entry.chat_jid)
            .map_err(|e| format!("Invalid {STANDING_ALLOWLIST_FILE} chat_jid: {e}"))?;
        if !seen_jids.insert(jid.clone()) {
            return Err(format!(
                "Duplicate chat_jid '{}' in {STANDING_ALLOWLIST_FILE}.",
                entry.chat_jid
            ));
        }
        entry.chat_jid = jid;
        let label = entry.label.trim().to_owned();
        if label.is_empty() || label.chars().count() > 120 || label.chars().any(char::is_control) {
            return Err(format!(
                "Invalid label for '{}' in {STANDING_ALLOWLIST_FILE}.",
                entry.chat_jid
            ));
        }
        entry.label = label;
        let policy_ref = entry.policy_ref.trim().to_owned();
        if policy_ref.is_empty()
            || policy_ref.chars().count() > 64
            || policy_ref.chars().any(char::is_control)
        {
            return Err(format!(
                "Invalid policy_ref for '{}' in {STANDING_ALLOWLIST_FILE}.",
                entry.chat_jid
            ));
        }
        entry.policy_ref = policy_ref;
        if entry.allowed_bots.is_empty() {
            return Err(format!(
                "Entry '{}' in {STANDING_ALLOWLIST_FILE} must specify at least one allowed bot.",
                entry.chat_jid
            ));
        }
        for bot in &mut entry.allowed_bots {
            let trimmed = bot.trim().to_owned();
            if trimmed.is_empty()
                || trimmed == "*"
                || trimmed.chars().count() > 80
                || trimmed.chars().any(char::is_control)
            {
                return Err(format!(
                    "Invalid allowed_bots entry for '{}' in {STANDING_ALLOWLIST_FILE}.",
                    entry.chat_jid
                ));
            }
            *bot = trimmed;
        }
    }
    Ok(())
}

fn match_standing_allowlist<'a>(
    policy: &'a StandingAllowlistFile,
    chat_jid: &str,
    bot: &bots::Bot,
) -> Option<&'a StandingAllowlistEntry> {
    policy.entries.iter().find(|entry| {
        entry.chat_jid == chat_jid
            && entry.allowed_bots.iter().any(|allowed| {
                let allowed = allowed.trim();
                allowed.eq_ignore_ascii_case(&bot.name)
                    || allowed.eq_ignore_ascii_case(&bot.id)
                    || allowed.eq_ignore_ascii_case(&bot.agent_name)
            })
    })
}

fn account_summary(
    db: &Connection,
    bridge: &BridgeManager,
    account_id: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<AccountSummary>> {
    let row = db
        .query_row(
            "SELECT id, label, phone_number, jid, status, enabled, ingest_groups,
                    self_chat_drafts, last_connected_ms, last_error, created_ms, updated_ms
             FROM whatsapp_accounts WHERE id = ?1",
            [account_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)? != 0,
                    row.get::<_, i64>(6)? != 0,
                    row.get::<_, i64>(7)? != 0,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, i64>(10)?,
                    row.get::<_, i64>(11)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        label,
        phone_number,
        jid,
        mut status,
        enabled,
        ingest_groups,
        self_chat_drafts,
        last_connected_ms,
        mut last_error,
        created_ms,
        updated_ms,
    )) = row
    else {
        return Ok(None);
    };

    if let Some(live) = bridge.live_state(&id) {
        status = live.status;
        if live.last_error.is_some() || status == "connected" {
            last_error = live.last_error;
        }
    }

    let qr_state = bridge.current_qr(&id, now_ms);
    let chat_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM whatsapp_chats WHERE account_id = ?1",
        [&id],
        |row| row.get(0),
    )?;
    let message_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM whatsapp_messages WHERE account_id = ?1",
        [&id],
        |row| row.get(0),
    )?;

    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access, allow_groups, updated_ms
         FROM whatsapp_bot_grants WHERE account_id = ?1 ORDER BY lower(bot_name) ASC",
    )?;
    let grants = grant_stmt
        .query_map([&id], |row| {
            Ok(BotGrant {
                bot_name: row.get(0)?,
                access: row.get(1)?,
                allow_groups: row.get::<_, i64>(2)? != 0,
                updated_ms: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut draft_stmt = db.prepare(&format!(
        "SELECT {DRAFT_SELECT_COLS}
         FROM whatsapp_outbound_drafts
         WHERE account_id = ?1 AND status IN ('pending', 'approved')
         ORDER BY created_ms DESC"
    ))?;
    let pending_drafts = draft_stmt
        .query_map([&id], read_draft_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let policy = AccountPolicy::load(db, &id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let owner_bot_name = match policy.owner() {
        Some(owner) => db.query_row("SELECT name FROM bots WHERE id=?1", [owner], |row| row.get(0)).optional()?,
        None => None,
    };
    let contact_requests = db.query_row(
        "SELECT count(*) FROM whatsapp_account_contacts WHERE account_id=?1 AND status='request'",
        [&id],
        |row| row.get(0),
    )?;
    let pairing_code = bridge.current_pairing_code(&id, now_ms);
    let cleanup_failed = status == "logged_out" && bridge.auth_dir(&id).try_exists().unwrap_or(true);
    Ok(Some(AccountSummary {
        cleanup_failed,
        needs_relink: status == RELINK_REQUIRED,
        policy,
        owner_bot_name,
        contact_requests,
        pairing_code_expires_ms: pairing_code.as_ref().map(|code| code.expires_ms),
        pairing_code: pairing_code.map(|code| code.code),
        id,
        label,
        phone_number,
        jid,
        status,
        enabled,
        ingest_groups,
        self_chat_drafts,
        last_connected_ms,
        last_error,
        created_ms,
        updated_ms,
        chat_count,
        message_count,
        qr: qr_state.as_ref().map(|q| q.qr.clone()),
        qr_expires_ms: qr_state.as_ref().map(|q| q.expires_ms),
        grants,
        pending_drafts,
    }))
}

fn read_draft_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboundDraft> {
    Ok(OutboundDraft {
        id: row.get(0)?,
        account_id: row.get(1)?,
        bot_name: row.get(2)?,
        chat_jid: row.get(3)?,
        recipient_name: row.get(4)?,
        body: row.get(5)?,
        reply_to: row.get(6)?,
        status: row.get(7)?,
        card_id: row.get(8)?,
        provider_msg_id: row.get(9)?,
        decided_by: row.get(10)?,
        policy_ref: row.get(11)?,
        sent_ms: row.get(12)?,
        error: row.get(13)?,
        created_ms: row.get(14)?,
        updated_ms: row.get(15)?,
        file_name: row.get(16)?,
        file_mimetype: row.get(17)?,
        file_kind: row.get(18)?,
        file_size: row.get(19)?,
        file_path: row.get(20)?,
        file_sha256: row.get(21)?,
    })
}

fn list_account_summaries(
    db: &Connection,
    bridge: &BridgeManager,
    now_ms: i64,
) -> rusqlite::Result<Vec<AccountSummary>> {
    let mut stmt = db.prepare("SELECT id FROM whatsapp_accounts ORDER BY created_ms ASC")?;
    let ids = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(summary) = account_summary(db, bridge, &id, now_ms)? {
            out.push(summary);
        }
    }
    Ok(out)
}

async fn list_accounts_http(State(w): State<Workspace>) -> Response {
    let bridge = manager_for(&w.history);
    let avail = bridge.availability_async().await;
    let now_ms = now();
    let _ = bridge.prune_stale_accounts(now_ms, false);
    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    let accounts = match list_account_summaries(&db, &bridge, now_ms) {
        Ok(list) => list,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load WhatsApp accounts.",
            );
        }
    };
    let bot_names: Vec<String> = bots::all(&db)
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.name)
        .collect();
    Json(AccountsResponse {
        accounts,
        bots: bot_names,
        bridge_ready: avail.ready,
        bridge_dir: avail.bridge_dir,
        bridge_hint: avail.hint,
    })
    .into_response()
}

async fn create_account_http(
    State(w): State<Workspace>,
    Json(body): Json<CreateAccountBody>,
) -> Response {
    let label = match body.label.as_deref() {
        Some(raw) => match validate_label(raw) {
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => "Personal".to_owned(),
    };
    let ingest_groups = body.ingest_groups.unwrap_or(true);
    let self_chat_drafts = body.self_chat_drafts.unwrap_or(true);
    let pairing_phone = match body.pairing_phone.as_deref().map(whatsapp_accounts::e164_digits).transpose() {
        Ok(phone) => phone,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };
    let ownership = whatsapp_accounts::OwnershipChange {
        purpose: body.purpose,
        owner_bot: body.owner_bot_id,
        contact_policy: body.contact_policy,
        inbound_wake_enabled: body.inbound_wake_enabled,
        rate_limit_account_10m: body.rate_limit_account_10m,
        rate_limit_chat_10m: body.rate_limit_chat_10m,
        active_hours: body.active_hours,
    };
    let id = random_hex_id();
    let ts = now();

    let bridge = manager_for(&w.history);
    if let Err((status, err)) =
        bridge.create_and_connect_account(&id, &label, ingest_groups, self_chat_drafts, &ownership, ts)
    {
        return json_error(status, err);
    }
    if let Some(phone) = &pairing_phone
        && let Err(err) = bridge.request_pairing_code(&id, phone)
    {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => (StatusCode::CREATED, Json(summary)).into_response(),
        _ => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Created account could not be loaded."),
    }
}

async fn account_qr_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let now_ms = now();
    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT status, last_error FROM whatsapp_accounts WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .unwrap_or(None);
    let Some((db_status, db_error)) = row else {
        return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
    };
    let bridge = manager_for(&w.history);
    let live = bridge.live_state(&id);
    let qr = bridge.current_qr(&id, now_ms);
    let pairing_code = bridge.current_pairing_code(&id, now_ms);
    let status = live.as_ref().map(|s| s.status.clone()).unwrap_or(db_status);
    let last_error = live
        .as_ref()
        .and_then(|s| s.last_error.clone())
        .or(db_error);

    Json(QrResponse {
        account_id: id,
        status,
        qr: qr.as_ref().map(|q| q.qr.clone()),
        expires_ms: qr.as_ref().map(|q| q.expires_ms),
        pairing_code: pairing_code.as_ref().map(|code| code.code.clone()),
        pairing_code_expires_ms: pairing_code.as_ref().map(|code| code.expires_ms),
        pairing_phone: pairing_code.and_then(|code| code.phone),
        last_error,
    })
    .into_response()
}

async fn connect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
        }
    }

    let bridge = manager_for(&w.history);
    if let Err(err) = bridge.connect(&id) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
    }
}

async fn disconnect_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let bridge = manager_for(&w.history);
    let prior = {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        match account_summary(&db, &bridge, &id, now()) {
            Ok(Some(summary)) => summary,
            Ok(None) => return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not load WhatsApp account.",
                );
            }
        }
    };
    let deleted = match bridge.disconnect(&id) {
        Ok(deleted) => deleted,
        Err(reason) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    if deleted {
        let mut summary = prior;
        summary.status = "disconnected".into();
        summary.enabled = false;
        summary.qr = None;
        summary.qr_expires_ms = None;
        summary.last_error = None;
        summary.updated_ms = now();
        let mut response = json!(summary);
        response["deleted"] = json!(true);
        return Json(response).into_response();
    }
    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
    }
}

async fn logout_account_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let bridge = manager_for(&w.history);
    let prior = {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        match account_summary(&db, &bridge, &id, now()) {
            Ok(Some(summary)) => summary,
            Ok(None) => return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not load WhatsApp account.",
                );
            }
        }
    };
    let remote_unlinked = match bridge.logout(&id).await {
        Ok(confirmed) => confirmed,
        Err(reason) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => {
            let mut response = json!(summary);
            response["remote_unlinked"] = json!(remote_unlinked);
            response["deleted"] = json!(false);
            Json(response).into_response()
        }
        Ok(None) => {
            let was_linked = prior.jid.is_some() || prior.phone_number.is_some();
            let mut summary = prior;
            summary.status = "logged_out".into();
            summary.enabled = false;
            summary.jid = None;
            summary.phone_number = None;
            summary.last_connected_ms = None;
            summary.last_error = (was_linked && !remote_unlinked).then(|| UNLINK_WARNING.to_owned());
            summary.cleanup_failed = false;
            summary.qr = None;
            summary.qr_expires_ms = None;
            summary.chat_count = 0;
            summary.message_count = 0;
            summary.grants.clear();
            summary.pending_drafts.clear();
            summary.updated_ms = now();
            let mut response = json!(summary);
            response["remote_unlinked"] = json!(remote_unlinked);
            response["deleted"] = json!(true);
            Json(response).into_response()
        }
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not load WhatsApp account."),
    }
}

#[derive(Debug, Default, Deserialize)]
struct DeleteAccountQuery {
    #[serde(default)]
    only_unlinked: Option<String>,
}

impl DeleteAccountQuery {
    fn is_only_unlinked(&self) -> bool {
        matches!(
            self.only_unlinked.as_deref().map(str::trim),
            Some("1" | "true" | "TRUE" | "yes")
        )
    }
}

async fn delete_account_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Query(query): Query<DeleteAccountQuery>,
) -> Response {
    let bridge = manager_for(&w.history);
    if query.is_only_unlinked() {
        return match bridge.delete_if_unlinked(&id).await {
            Ok(DeleteUnlinkedOutcome::NotFound) => {
                json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.")
            }
            Ok(DeleteUnlinkedOutcome::AlreadyLinked) => Json(json!({
                "id": id,
                "deleted": false,
                "already_linked": true,
                "remote_unlinked": false,
                "last_error": Value::Null,
            }))
            .into_response(),
            Ok(DeleteUnlinkedOutcome::Deleted) => Json(json!({
                "id": id,
                "deleted": true,
                "already_linked": false,
                "remote_unlinked": false,
                "last_error": Value::Null,
            }))
            .into_response(),
            Err(reason) => json_error(StatusCode::INTERNAL_SERVER_ERROR, reason),
        };
    }

    let was_linked = {
        let Ok(db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        let row: Option<(Option<String>, Option<String>)> = db
            .query_row(
                "SELECT jid, phone_number FROM whatsapp_accounts WHERE id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .unwrap_or(None);
        let Some((jid, phone)) = row else {
            return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
        };
        jid.is_some() || phone.is_some()
    };
    let remote_unlinked = match bridge.logout(&id).await {
        Ok(confirmed) => confirmed,
        Err(reason) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    // Logging out keeps a bot's number and its history. Here the person asked to delete it.
    let kept = w.history.db().ok().and_then(|db| AccountPolicy::load(&db, &id).ok().flatten());
    if kept.is_some_and(|policy| policy.is_bot())
        && let Err(reason) = bridge.delete_unlinked_bot_account(&id)
    {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, reason);
    }
    let removed_in_db = match w.history.db() {
        Ok(db) => match account_summary(&db, &bridge, &id, now()) {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not verify WhatsApp account deletion.",
                );
            }
        },
        Err(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        }
    };
    Json(json!({
        "id": id,
        "deleted": removed_in_db,
        "remote_unlinked": remote_unlinked,
        "last_error": (was_linked && !remote_unlinked).then_some(UNLINK_WARNING),
    }))
    .into_response()
}

async fn patch_account_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<PatchAccountBody>,
) -> Response {
    let validated_label = match body.label.as_deref() {
        Some(raw) => match validate_label(raw) {
            Ok(v) => Some(v),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        },
        None => None,
    };

    let ingest_groups = body.ingest_groups;
    let ownership = whatsapp_accounts::OwnershipChange {
        purpose: body.purpose,
        owner_bot: body.owner_bot_id,
        contact_policy: body.contact_policy,
        inbound_wake_enabled: body.inbound_wake_enabled,
        rate_limit_account_10m: body.rate_limit_account_10m,
        rate_limit_chat_10m: body.rate_limit_chat_10m,
        active_hours: body.active_hours,
    };
    let mut should_disconnect = false;
    {
        let Ok(mut db) = w.history.db() else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
        };
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
        }
        let ts = now();
        let enabled_i = body.enabled.map(|v| if v { 1 } else { 0 });
        let ingest_groups_i = body.ingest_groups.map(|v| if v { 1 } else { 0 });
        let self_chat_i = body.self_chat_drafts.map(|v| if v { 1 } else { 0 });
        let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not update WhatsApp account.");
        };
        if !ownership.is_empty()
            && let Err((status, reason)) = whatsapp_accounts::apply_ownership(&tx, &id, &ownership, ts)
        {
            return json_error(status, reason);
        }
        if tx
            .execute(
                "UPDATE whatsapp_accounts
                 SET label = COALESCE(?2, label),
                     enabled = COALESCE(?3, enabled),
                     ingest_groups = COALESCE(?4, ingest_groups),
                     self_chat_drafts = COALESCE(?5, self_chat_drafts),
                     updated_ms = ?6
                 WHERE id = ?1",
                params![id, validated_label, enabled_i, ingest_groups_i, self_chat_i, ts],
            )
            .is_err()
            || tx.commit().is_err()
        {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not update WhatsApp account.");
        }
        if body.enabled == Some(false) {
            should_disconnect = true;
        }
    }

    let bridge = manager_for(&w.history);
    let prior_for_disconnect = if should_disconnect {
        w.history
            .db()
            .ok()
            .and_then(|db| account_summary(&db, &bridge, &id, now()).ok().flatten())
    } else {
        None
    };
    if should_disconnect {
        match bridge.disconnect(&id) {
            Ok(true) => {
                if let Some(mut summary) = prior_for_disconnect {
                    summary.status = "disconnected".into();
                    summary.enabled = false;
                    summary.qr = None;
                    summary.qr_expires_ms = None;
                    summary.last_error = None;
                    summary.updated_ms = now();
                    let mut response = json!(summary);
                    response["deleted"] = json!(true);
                    return Json(response).into_response();
                }
            }
            Ok(false) => {}
            Err(reason) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, reason),
        }
    } else if let Some(ingest_groups) = ingest_groups {
        bridge.set_ingest_groups(&id, ingest_groups);
    }

    let Ok(db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
    }
}

async fn put_grants_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    Json(body): Json<PutGrantsBody>,
) -> Response {
    let entries = match body {
        PutGrantsBody::Batch { grants } => grants,
        PutGrantsBody::Single(entry) => vec![entry],
    };
    if entries.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "Provide at least one bot grant.");
    }

    let mut normalized = Vec::with_capacity(entries.len());
    for entry in entries {
        let bot_name = entry.bot_name.trim().to_owned();
        if bot_name.is_empty() || bot_name.chars().count() > 80 || bot_name.chars().any(char::is_control) {
            return json_error(StatusCode::BAD_REQUEST, "bot_name must be 1 to 80 plain characters.");
        }
        let access = match validate_access(&entry.access) {
            Ok(v) => v,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
        };
        normalized.push((bot_name, access, entry.allow_groups));
    }

    let Ok(mut db) = w.history.db() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open workspace history.");
    };
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
            [&id],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return json_error(StatusCode::NOT_FOUND, "WhatsApp account not found.");
    }

    let ts = now();
    let Ok(tx) = db.transaction() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not start grant update transaction.");
    };
    if !tx.query_row(
        "SELECT jid IS NOT NULL AND status='connected' AND enabled=1 FROM whatsapp_accounts WHERE id=?1",
        [&id], |r| r.get::<_, bool>(0),
    ).unwrap_or(false) {
        return json_error(StatusCode::CONFLICT, "Pair a WhatsApp identity before granting access.");
    }
    for (bot_name, access, allow_groups) in normalized {
        if tx
            .execute(
                "INSERT INTO whatsapp_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                   access = excluded.access,
                   allow_groups = excluded.allow_groups,
                   updated_ms = excluded.updated_ms",
                params![id, bot_name, access, if allow_groups { 1 } else { 0 }, ts],
            )
            .is_err()
        {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not save bot grant.");
        }
    }
    if tx.commit().is_err() {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not commit bot grants.");
    }
    w.history.notify_changed();

    let bridge = manager_for(&w.history);
    match account_summary(&db, &bridge, &id, now()) {
        Ok(Some(summary)) => Json(summary).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "WhatsApp account not found."),
    }
}

const DRAFT_SELECT_COLS: &str =
    "id, account_id, bot_name, chat_jid, recipient_name, body, reply_to, status,
     card_id, provider_msg_id, decided_by, policy_ref, sent_ms, error, created_ms, updated_ms,
     file_name, file_mimetype, file_kind, file_size, file_path, file_sha256";

fn check_send_guards(
    tx: &Transaction<'_>,
    account_id: &str,
    chat_jid: &str,
    draft_id: &str,
    body: &str,
    now_ms: i64,
) -> Result<(), (StatusCode, String)> {
    let target_norm = normalize_dedup_body(body);
    let dedup_cutoff = now_ms.saturating_sub(DEDUP_WINDOW_MS);
    {
        let mut stmt = tx
            .prepare(
                "SELECT body FROM whatsapp_outbound_drafts
                 WHERE account_id = ?1 AND chat_jid = ?2 AND id != ?3
                   AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
                   AND COALESCE(sent_ms, updated_ms) >= ?4",
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not check WhatsApp duplicate guard.".to_owned(),
                )
            })?;
        let recent = stmt
            .query_map(params![account_id, chat_jid, draft_id, dedup_cutoff], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not query recent WhatsApp sends.".to_owned(),
                )
            })?;
        for item in recent {
            let prior = item.map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not decode recent WhatsApp sends.".to_owned(),
                )
            })?;
            if normalize_dedup_body(&prior) == target_norm {
                return Err((
                    StatusCode::CONFLICT,
                    "Duplicate WhatsApp message blocked: identical message or attachment was sent to this chat within the last 10 minutes."
                        .to_owned(),
                ));
            }
        }
    }

    let policy = AccountPolicy::load(tx, account_id).ok().flatten().ok_or_else(|| {
        (StatusCode::INTERNAL_SERVER_ERROR, "Could not check the WhatsApp send limits.".to_owned())
    })?;
    let (account_limit, chat_limit) = policy.send_limits();
    let every = |limit: whatsapp_accounts::SendLimit| if limit.per() == "hour" { "hourly " } else { "" };
    let total_hour: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM whatsapp_outbound_drafts
             WHERE account_id = ?1 AND id != ?2
               AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
               AND COALESCE(sent_ms, updated_ms) >= ?3",
            params![account_id, draft_id, now_ms.saturating_sub(account_limit.window_ms)],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check WhatsApp hourly rate limit.".to_owned(),
            )
        })?;
    if total_hour >= account_limit.count {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "WhatsApp {}rate limit exceeded ({} messages/{} total).",
                every(account_limit), account_limit.count, account_limit.per()
            ),
        ));
    }

    let recipient_hour: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM whatsapp_outbound_drafts
             WHERE account_id = ?1 AND chat_jid = ?2 AND id != ?3
               AND (status = 'sent' OR (status = 'approved' AND error IS NOT NULL))
               AND COALESCE(sent_ms, updated_ms) >= ?4",
            params![account_id, chat_jid, draft_id, now_ms.saturating_sub(chat_limit.window_ms)],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not check WhatsApp per-recipient rate limit.".to_owned(),
            )
        })?;
    if recipient_hour >= chat_limit.count {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "WhatsApp per-recipient rate limit exceeded ({} messages/{} to this chat).",
                chat_limit.count, chat_limit.per()
            ),
        ));
    }
    Ok(())
}

fn notify_bot_draft_outcome(db: &Connection, bot_name: &str, text: &str, now_ms: i64) {
    let bot_row: Option<(String, bool)> = db
        .query_row(
            "SELECT id, sleeping FROM bots
             WHERE lower(name) = lower(?1) OR lower(id) = lower(?1) OR lower(agent_name) = lower(?1)
             LIMIT 1",
            [bot_name],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
        )
        .optional()
        .ok()
        .flatten();
    let Some((bot_id, sleeping)) = bot_row else {
        return;
    };
    let (state, detail): (&str, Option<&str>) = if sleeping {
        ("dropped", Some("Skipped while bot is sleeping."))
    } else {
        ("pending", None)
    };
    let _ = db.execute(
        "INSERT INTO bot_outbox (bot, text, cause, state, detail, created_ms, give_up_ms)
         VALUES (?1, ?2, 'notice', ?3, ?4, ?5, ?6)",
        params![bot_id, text, state, detail, now_ms, now_ms + BOT_NOTICE_TTL_MS],
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DraftClaimMode {
    /// Claim a `pending` draft (operator HTTP approval or standing-policy auto-send).
    Pending,
    /// Claim a durably staged `approved` draft (`error IS NULL`) created inside a `card_life` tx.
    StagedApproved,
}

/// Durably persists a card-approved WhatsApp draft (`status = 'approved'`, `edited_body`, `error = NULL`)
/// inside the caller's `bot_cards` SQLite write transaction so a crash/restart after commit recovers
/// pending approved sends without ever re-sending unconfirmed (`error IS NOT NULL`) deliveries.
pub(crate) fn stage_card_approved_draft(
    db: &Connection,
    now_ms: i64,
    approval: &bots::card_life::CardDraftApproval,
) -> rusqlite::Result<()> {
    let linked: Option<OutboundDraft> = db
        .query_row(
            &format!(
                "SELECT {DRAFT_SELECT_COLS} FROM whatsapp_outbound_drafts
                 WHERE card_id = ?1 AND status = 'pending' LIMIT 1"
            ),
            [approval.card_id.to_string()],
            read_draft_row,
        )
        .optional()?;
    let Some(draft) = linked else {
        return Ok(());
    };
    let (draft_id, bot_name, chat_jid) = (&draft.id, &draft.bot_name, &draft.chat_jid);
    let validated_edit: Option<String> = if let Some(ref raw_edited) = approval.edited_body {
        let recipient_changed = match (&approval.edited_to, &approval.original_to) {
            (Some(edited_to), Some(original_to)) => edited_to.trim() != original_to.trim(),
            _ => false,
        };
        let channel_changed = match (&approval.edited_channel, &approval.original_channel) {
            (Some(edited_ch), Some(original_ch)) => {
                !edited_ch.trim().eq_ignore_ascii_case(original_ch.trim())
            }
            _ => false,
        };
        if recipient_changed || channel_changed {
            let reason = if recipient_changed {
                "Edited draft changed recipient; blocked for safety. Create a new draft for a different chat."
            } else {
                "Edited draft changed channel; blocked for safety."
            };
            db.execute(
                "UPDATE whatsapp_outbound_drafts
                 SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                 WHERE id = ?1 AND status = 'pending'",
                params![draft_id, reason, now_ms],
            )?;
            let notice = format!(
                "[From SwarmHub] WhatsApp draft #{draft_id} to {chat_jid} was NOT sent: {reason}"
            );
            notify_bot_draft_outcome(db, bot_name, &notice, now_ms);
            return Ok(());
        }
        match draft.edited_body(raw_edited) {
            Ok(body) => Some(body),
            Err(reason) => {
                db.execute(
                    "UPDATE whatsapp_outbound_drafts
                     SET status = 'failed', decided_by = 'operator', error = ?2, updated_ms = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![draft_id, reason, now_ms],
                )?;
                let notice = format!(
                    "[From SwarmHub] WhatsApp draft #{draft_id} to {chat_jid} was NOT sent: {reason}"
                );
                notify_bot_draft_outcome(db, bot_name, &notice, now_ms);
                return Ok(());
            }
        }
    } else {
        None
    };

    if let Some(final_body) = validated_edit {
        db.execute(
            "UPDATE whatsapp_outbound_drafts
             SET status = 'approved', body = ?2, decided_by = 'operator', error = NULL, updated_ms = ?3
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, final_body, now_ms],
        )?;
    } else {
        db.execute(
            "UPDATE whatsapp_outbound_drafts
             SET status = 'approved', decided_by = 'operator', error = NULL, updated_ms = ?2
             WHERE id = ?1 AND status = 'pending'",
            params![draft_id, now_ms],
        )?;
    }
    Ok(())
}

/// Returns IDs of durably approved WhatsApp drafts awaiting initial bridge dispatch (`error IS NULL`).
/// Drafts already handed to the bridge carry `error = UNCONFIRMED_ERROR` and are never returned here.
pub(crate) fn ready_approved_draft_ids(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT id FROM whatsapp_outbound_drafts
         WHERE status = 'approved' AND error IS NULL
         ORDER BY updated_ms ASC, created_ms ASC",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}

/// Unified claim-and-send pipeline shared by operator HTTP approvals, operator chat card clicks
/// (`"Send it"` / `"Send this edited draft"`), and standing-allowlist auto-sends.
///
/// Claim once before dispatch. Enforces connected sender identity, valid JID/body/reply_to,
/// 10-minute duplicate text guard, and rolling hourly rate limits (`10` total / `3` per recipient).
#[allow(clippy::too_many_arguments)]
async fn execute_claimed_draft(
    history: &History,
    bridge: &Arc<BridgeManager>,
    draft_id: &str,
    decided_by: &str,
    policy_ref: Option<&str>,
    body_override: Option<&str>,
    notify_bot: bool,
    claim_mode: DraftClaimMode,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let ts = now();
    let (draft, owner, final_body, reply_quote, attachment) = {
        let mut db = history.db().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open workspace history.".to_owned(),
            )
        })?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not open draft approval transaction.".to_owned(),
                )
            })?;
        let existing = tx
            .query_row(
                &format!("SELECT {DRAFT_SELECT_COLS} FROM whatsapp_outbound_drafts WHERE id = ?1"),
                [draft_id],
                read_draft_row,
            )
            .optional()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read WhatsApp draft.".to_owned(),
                )
            })?;
        let Some(existing) = existing else {
            return Err((StatusCode::NOT_FOUND, "WhatsApp draft not found.".to_owned()));
        };
        match claim_mode {
            DraftClaimMode::Pending => {
                if existing.status != "pending" {
                    return Err((
                        StatusCode::CONFLICT,
                        format!(
                            "Draft is already '{}' and cannot be approved again.",
                            existing.status
                        ),
                    ));
                }
            }
            DraftClaimMode::StagedApproved => {
                if existing.status != "approved" || existing.error.is_some() {
                    return Err((
                        StatusCode::CONFLICT,
                        format!(
                            "Draft is already '{}' and cannot be dispatched again.",
                            existing.status
                        ),
                    ));
                }
            }
        }
        validate_chat_jid(&existing.chat_jid).map_err(|e| (StatusCode::CONFLICT, e))?;
        let raw_body = body_override.unwrap_or(&existing.body);
        let attachment = existing
            .attachment(raw_body)
            .map_err(|e| (StatusCode::CONFLICT, e))?;
        let final_body = if attachment.is_some() {
            raw_body.to_owned()
        } else {
            validate_draft_body(raw_body).map_err(|e| (StatusCode::BAD_REQUEST, e))?
        };
        if let Some(ref reply_to) = existing.reply_to {
            validate_reply_to(reply_to).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        }
        let owner: String = tx
            .query_row(
                "SELECT jid FROM whatsapp_accounts WHERE id=?1 AND enabled=1 AND status='connected' AND jid IS NOT NULL",
                [&existing.account_id],
                |r| r.get(0),
            )
            .map_err(|_| {
                (
                    StatusCode::CONFLICT,
                    "Connect the verified sender before approving.".to_owned(),
                )
            })?;
        // A person or the standing list approved this message, so only a blocked contact stops it.
        match whatsapp_accounts::outbound_refusal(&tx, &existing.account_id, &existing.chat_jid, true) {
            Ok(None) => {}
            Ok(Some(reason)) => return Err((StatusCode::FORBIDDEN, reason)),
            Err(_) => {
                return Err((StatusCode::INTERNAL_SERVER_ERROR, "Could not check the WhatsApp contacts.".to_owned()));
            }
        }
        check_send_guards(&tx, &existing.account_id, &existing.chat_jid, draft_id, &final_body, ts)?;
        let reply_quote: Option<ReplyQuote> = if let Some(ref reply_id) = existing.reply_to {
            let resolved: Option<(String, bool, String)> = tx
                .query_row(
                    "SELECT sender_jid, from_me, body FROM whatsapp_messages
                     WHERE account_id = ?1 AND chat_jid = ?2 AND id = ?3 LIMIT 1",
                    params![existing.account_id, existing.chat_jid, reply_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)? != 0,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .ok()
                .flatten();
            let (sender_jid, from_me, body) = match resolved {
                Some((sender_jid, from_me, body)) => {
                    let participant = if !sender_jid.trim().is_empty() {
                        Some(sender_jid)
                    } else if from_me && existing.chat_jid.ends_with("@g.us") {
                        Some(owner.clone())
                    } else {
                        None
                    };
                    (participant, Some(from_me), Some(body))
                }
                None => (None, None, None),
            };
            Some(ReplyQuote {
                id: reply_id.clone(),
                sender_jid,
                from_me,
                body,
            })
        } else {
            None
        };
        let claimed = match claim_mode {
            DraftClaimMode::Pending => tx.execute(
                "UPDATE whatsapp_outbound_drafts
                 SET status = 'approved',
                     body = ?2,
                     decided_by = ?3,
                     policy_ref = COALESCE(?4, policy_ref),
                     error = ?5,
                     updated_ms = ?6
                 WHERE id = ?1 AND status = 'pending'",
                params![draft_id, final_body, decided_by, policy_ref, UNCONFIRMED_ERROR, ts],
            ),
            DraftClaimMode::StagedApproved => tx.execute(
                "UPDATE whatsapp_outbound_drafts
                 SET body = ?2,
                     decided_by = COALESCE(decided_by, ?3),
                     policy_ref = COALESCE(?4, policy_ref),
                     error = ?5,
                     updated_ms = ?6
                 WHERE id = ?1 AND status = 'approved' AND error IS NULL",
                params![draft_id, final_body, decided_by, policy_ref, UNCONFIRMED_ERROR, ts],
            ),
        }
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not mark draft approved.".to_owned(),
            )
        })?;
        if claimed == 0 {
            return Err((
                StatusCode::CONFLICT,
                "Draft was already acted on.".to_owned(),
            ));
        }
        if let Some(card_id) = existing.card_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
            let _ = bots::card_life::close_draft_card(&tx, ts, card_id, "answered", None);
        }
        tx.commit().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not commit draft approval.".to_owned(),
            )
        })?;
        (existing, owner, final_body, reply_quote, attachment)
    };
    history.notify_changed();

    // A dismissal during dispatch must not suppress the eventual receipt or failure.
    // Only the caller that claimed this pending draft reaches these updates.
    let wire_body = attachment.as_ref().map_or(final_body.as_str(), |(_, caption)| caption.as_str());
    let wire_attachment = attachment.as_ref().map(|(att, _)| att);
    let intact = wire_attachment.map_or(Ok(()), |att| {
        check_staged_file(att, draft.file_sha256.as_deref())
    });
    let outcome = match intact {
        Ok(()) => {
            bridge
                .send_message_with_options(
                    &draft.account_id,
                    &owner,
                    &draft.chat_jid,
                    wire_body,
                    reply_quote.as_ref(),
                    wire_attachment,
                )
                .await
        }
        Err(reason) => Err(SendError::NotSent(reason)),
    };
    // A claimed draft is never sent again, so its copy of the file has done its work.
    if let Some(att) = wire_attachment {
        remove_staged_file(history, &att.file_path);
    }
    match outcome {
        Ok(msg_id) => {
            let done_ms = now();
            let db = history.db().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Message sent, but could not record receipt in history.".to_owned(),
                )
            })?;
            if !matches!(
                db.execute(
                    "UPDATE whatsapp_outbound_drafts
                     SET status = 'sent', provider_msg_id = ?2, sent_ms = ?3, error = NULL, updated_ms = ?3
                     WHERE id = ?1 AND status IN ('approved', 'rejected')",
                    params![draft_id, msg_id, done_ms],
                ),
                Ok(1)
            ) {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "WhatsApp confirmed message {msg_id}, but the receipt could not be saved. Do not resend."
                    ),
                ));
            }
            // Record the sent message locally so chat history reflects it immediately.
            let (stored_body, stored_media_type, stored_raw_json) = match &attachment {
                Some((att, caption)) => {
                    let display_body = if !caption.is_empty() {
                        caption.clone()
                    } else {
                        att.file_name.clone()
                    };
                    let meta = json!({ "attachment": attachment_json(att) }).to_string();
                    (display_body, Some(att.media_type.clone()), Some(meta))
                }
                None => (final_body.clone(), None, None),
            };
            if upsert_message_row(
                &db,
                &draft.account_id,
                &IngestMessage {
                    id: msg_id.clone(),
                    chat_jid: draft.chat_jid.clone(),
                    chat_name: None,
                    is_group: draft.chat_jid.ends_with("@g.us"),
                    sender_jid: owner.clone(),
                    sender_name: "Me".into(),
                    from_me: true,
                    body: stored_body,
                    media_type: stored_media_type,
                    timestamp_ms: done_ms,
                    raw_json: stored_raw_json,
                    history: false,
                    sender_alt_jid: None,
                },
                draft.chat_jid.ends_with("@g.us"),
            )
            .is_err()
            {
                eprintln!(
                    "WhatsApp receipt saved for draft {draft_id}, but local chat history update failed."
                );
            }
            if let Some(att) = wire_attachment {
                let _ = store_media(
                    &db,
                    &draft.account_id,
                    &MediaMessage {
                        id: msg_id.clone(),
                        chat_jid: draft.chat_jid.clone(),
                        sender_jid: owner.clone(),
                        from_me: true,
                        timestamp_ms: done_ms,
                    },
                    &MediaInfo {
                        kind: att.media_type.clone(),
                        mimetype: Some(att.mimetype.clone()),
                        file_name: Some(att.file_name.clone()),
                        file_size: Some(att.size_bytes),
                        is_voice: att.media_type == "voice",
                        descriptor: None,
                    },
                    done_ms,
                );
            }
            if notify_bot {
                let target = if draft.recipient_name.is_empty() || draft.recipient_name == draft.chat_jid {
                    draft.chat_jid.clone()
                } else {
                    format!("{} ({})", draft.recipient_name, draft.chat_jid)
                };
                let notice = format!(
                    "[From SwarmHub] WhatsApp draft #{draft_id} sent to {target}. Receipt: {msg_id} (decided_by={decided_by})."
                );
                notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ms);
            }
            history.notify_changed();
            let updated = db
                .query_row(
                    &format!("SELECT {DRAFT_SELECT_COLS} FROM whatsapp_outbound_drafts WHERE id = ?1"),
                    [draft_id],
                    read_draft_row,
                )
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not reload sent draft.".to_owned(),
                    )
                })?;
            Ok(updated)
        }
        Err(SendError::Unconfirmed(reason)) => {
            if notify_bot && let Ok(db) = history.db() {
                let notice = format!(
                    "[From SwarmHub] WhatsApp draft #{draft_id} to {} delivery is unconfirmed ({reason}). Check WhatsApp before resending.",
                    draft.chat_jid
                );
                notify_bot_draft_outcome(&db, &draft.bot_name, &notice, now());
                history.notify_changed();
            }
            Err((
                StatusCode::BAD_GATEWAY,
                format!("Delivery unconfirmed ({reason}). Check WhatsApp before resending."),
            ))
        }
        Err(SendError::NotSent(reason)) => {
            let done_ms = now();
            let recorded = history.db().is_ok_and(|db| {
                let ok = matches!(
                    db.execute(
                        "UPDATE whatsapp_outbound_drafts
                         SET status = 'failed', error = ?2, updated_ms = ?3
                         WHERE id = ?1 AND status IN ('approved', 'rejected')",
                        params![draft_id, reason, done_ms],
                    ),
                    Ok(1)
                );
                if ok && notify_bot {
                    let notice = format!(
                        "[From SwarmHub] WhatsApp draft #{draft_id} to {} was NOT sent: {reason}",
                        draft.chat_jid
                    );
                    notify_bot_draft_outcome(&db, &draft.bot_name, &notice, done_ms);
                }
                ok
            });
            if !recorded {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("WhatsApp did not send ({reason}), but the failure could not be saved."),
                ));
            }
            history.notify_changed();
            Err((StatusCode::BAD_GATEWAY, reason))
        }
    }
}

/// Claim once before dispatch. The durable approved claim stays visible
/// and cannot be retried if delivery is uncertain.
pub(crate) async fn approve_draft(
    history: &History,
    bridge: &Arc<BridgeManager>,
    draft_id: &str,
) -> Result<OutboundDraft, (StatusCode, String)> {
    execute_claimed_draft(
        history,
        bridge,
        draft_id,
        "operator",
        None,
        None,
        true,
        DraftClaimMode::Pending,
    )
    .await
}

/// Executes WhatsApp sends for durably staged `approved` (`error IS NULL`) drafts answered by
/// the operator in a bot chat or recovered after a crash/restart.
pub(crate) async fn dispatch_card_approved_drafts(
    history: &History,
    bridge: &Arc<BridgeManager>,
    draft_ids: Vec<String>,
) {
    for draft_id in draft_ids {
        let Some(_guard) = DraftDispatchGuard::acquire(&draft_id) else {
            continue;
        };
        let staged: Option<(String, String)> = history.db().ok().and_then(|db| {
            db.query_row(
                "SELECT bot_name, chat_jid FROM whatsapp_outbound_drafts
                 WHERE id = ?1 AND status = 'approved' AND error IS NULL LIMIT 1",
                [&draft_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()
        });
        let Some((bot_name, chat_jid)) = staged else {
            continue;
        };
        if let Err((_status, reason)) = execute_claimed_draft(
            history,
            bridge,
            &draft_id,
            "operator",
            None,
            None,
            true,
            DraftClaimMode::StagedApproved,
        )
        .await
        {
            // If blocked pre-claim (e.g. 10m duplicate guard, hourly rate limit, disconnected, or validation),
            // mark the staged draft failed and notify the calling bot so it does not stay stuck.
            if let Ok(db) = history.db() {
                let ts = now();
                if matches!(
                    db.execute(
                        "UPDATE whatsapp_outbound_drafts
                         SET status = 'failed', decided_by = COALESCE(decided_by, 'operator'), error = ?2, updated_ms = ?3
                         WHERE id = ?1 AND status = 'approved' AND error IS NULL",
                        params![draft_id, reason, ts],
                    ),
                    Ok(1)
                ) {
                    let notice = format!(
                        "[From SwarmHub] WhatsApp draft #{draft_id} to {chat_jid} was NOT sent: {reason}"
                    );
                    notify_bot_draft_outcome(&db, &bot_name, &notice, ts);
                    history.notify_changed();
                }
            }
        }
    }
}

pub(crate) fn reject_draft(
    history: &History,
    draft_id: &str,
    reason: Option<&str>,
    dismiss_approved: bool,
) -> Result<OutboundDraft, (StatusCode, String)> {
    let ts = now();
    let db = history.db().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not open workspace history.".to_owned(),
        )
    })?;
    let existing = db
        .query_row(
            "SELECT status, card_id, file_path FROM whatsapp_outbound_drafts WHERE id = ?1",
            [draft_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read WhatsApp draft.".to_owned(),
            )
        })?;
    let Some((status, card_id, file_path)) = existing else {
        return Err((StatusCode::NOT_FOUND, "WhatsApp draft not found.".to_owned()));
    };
    let expected = if dismiss_approved { "approved" } else { "pending" };
    if status != expected {
        return Err((
            StatusCode::CONFLICT,
            format!("Draft is already '{status}' and cannot be rejected."),
        ));
    }
    let clean_reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(240).collect::<String>());
    // Dismissal acknowledges uncertainty without implying the send was cancelled.
    let changed = db
        .execute(
            "UPDATE whatsapp_outbound_drafts
             SET status = 'rejected',
                 decided_by = COALESCE(decided_by, 'operator'),
                 error = CASE WHEN status = 'approved' THEN error ELSE ?2 END,
                 updated_ms = ?3
             WHERE id = ?1 AND status = ?4",
            params![draft_id, clean_reason, ts, expected],
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reject draft.".to_owned(),
            )
        })?;
    if changed == 0 {
        return Err((StatusCode::CONFLICT, "Draft was already acted on.".to_owned()));
    }
    if let Some(cid) = card_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
        let note = clean_reason.as_deref().unwrap_or("Rejected by operator");
        let _ = bots::card_life::close_draft_card(&db, ts, cid, "withdrawn", Some(note));
    }
    // An approved draft that is being dismissed may still be on its way; its sender removes the file.
    if let Some(path) = file_path.filter(|_| !dismiss_approved) {
        remove_staged_file(history, &path);
    }
    history.notify_changed();
    db.query_row(
        &format!("SELECT {DRAFT_SELECT_COLS} FROM whatsapp_outbound_drafts WHERE id = ?1"),
        [draft_id],
        read_draft_row,
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reload rejected draft.".to_owned(),
        )
    })
}

async fn approve_draft_http(State(w): State<Workspace>, Path(id): Path<String>) -> Response {
    let bridge = manager_for(&w.history);
    match approve_draft(&w.history, &bridge, &id).await {
        Ok(draft) => Json(draft).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn reject_draft_http(
    State(w): State<Workspace>,
    Path(id): Path<String>,
    body: Option<Json<RejectDraftBody>>,
) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    match reject_draft(&w.history, &id, body.reason.as_deref(), body.dismiss_approved) {
        Ok(draft) => Json(draft).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

// ---------------------------------------------------------------------------
// Bot-callable execution (MCP tools + CLI via authenticated launch key)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequiredCapability {
    Read,
    Draft,
    DirectSend,
}

#[derive(Clone, Debug)]
struct ResolvedGrant {
    account_id: String,
    account_label: String,
    account_phone: Option<String>,
    account_jid: Option<String>,
    account_status: String,
    account_enabled: bool,
    self_chat_drafts: bool,
    access: String,
    allow_groups: bool,
}

/// Precedence rank for matching a `whatsapp_bot_grants.bot_name` row against a bot's identifiers.
/// Lower rank wins when deduplicating multiple alias rows for the same `account_id`:
/// exact `bot.name` > case-insensitive `bot.name` > `bot.id` > `bot.agent_name`.
fn bot_grant_match_rank(
    grant_bot_name: &str,
    bot_name: &str,
    bot_id: Option<&str>,
    bot_agent_name: Option<&str>,
) -> Option<u8> {
    if grant_bot_name == bot_name {
        Some(0)
    } else if grant_bot_name.eq_ignore_ascii_case(bot_name) {
        Some(1)
    } else if bot_id.is_some_and(|id| !id.is_empty() && grant_bot_name == id) {
        Some(2)
    } else if bot_id.is_some_and(|id| !id.is_empty() && grant_bot_name.eq_ignore_ascii_case(id)) {
        Some(3)
    } else if bot_agent_name.is_some_and(|agent| !agent.is_empty() && grant_bot_name == agent) {
        Some(4)
    } else if bot_agent_name
        .is_some_and(|agent| !agent.is_empty() && grant_bot_name.eq_ignore_ascii_case(agent))
    {
        Some(5)
    } else {
        None
    }
}

fn resolve_bot_grant(
    db: &Connection,
    bot: &bots::Bot,
    requested_account: Option<&str>,
    capability: RequiredCapability,
) -> Result<ResolvedGrant, String> {
    let mut stmt = db
        .prepare(
            "SELECT a.id, a.label, a.phone_number, a.jid, a.status, a.enabled, a.self_chat_drafts,
                    g.access, g.allow_groups, g.bot_name
             FROM whatsapp_bot_grants g
             JOIN whatsapp_accounts a ON a.id = g.account_id
             WHERE (
                 lower(g.bot_name) = lower(?1)
                 OR (?2 != '' AND lower(g.bot_name) = lower(?2))
                 OR (?3 != '' AND lower(g.bot_name) = lower(?3))
             )
             ORDER BY a.created_ms ASC, a.id ASC, g.bot_name ASC",
        )
        .map_err(|_| "Could not check WhatsApp permissions.".to_owned())?;
    let raw_granted: Vec<(ResolvedGrant, String)> = stmt
        .query_map(params![bot.name, bot.id, bot.agent_name], |row| {
            Ok((
                ResolvedGrant {
                    account_id: row.get(0)?,
                    account_label: row.get(1)?,
                    account_phone: row.get(2)?,
                    account_jid: row.get(3)?,
                    account_status: row.get(4)?,
                    account_enabled: row.get::<_, i64>(5)? != 0,
                    self_chat_drafts: row.get::<_, i64>(6)? != 0,
                    access: row.get(7)?,
                    allow_groups: row.get::<_, i64>(8)? != 0,
                },
                row.get::<_, String>(9)?,
            ))
        })
        .map_err(|_| "Could not read WhatsApp grants.".to_owned())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Could not decode WhatsApp grants.".to_owned())?;

    // Deduplicate alias rows for the same account_id (preferring bot.name > bot.id > bot.agent_name)
    // before filtering out 'none', so an explicit 'none' revocation on a higher-precedence key
    // cleanly overrides stale lower-precedence alias rows.
    let mut deduped: Vec<(u8, ResolvedGrant)> = Vec::with_capacity(raw_granted.len());
    let mut index_by_account: HashMap<String, usize> = HashMap::new();
    for (grant, grant_bot_name) in raw_granted {
        let Some(rank) = bot_grant_match_rank(
            &grant_bot_name,
            &bot.name,
            Some(&bot.id),
            Some(&bot.agent_name),
        ) else {
            continue;
        };
        if let Some(&idx) = index_by_account.get(&grant.account_id) {
            if rank < deduped[idx].0 {
                deduped[idx] = (rank, grant);
            }
        } else {
            let idx = deduped.len();
            index_by_account.insert(grant.account_id.clone(), idx);
            deduped.push((rank, grant));
        }
    }
    let granted: Vec<ResolvedGrant> = deduped
        .into_iter()
        .map(|(_, g)| g)
        .filter(|g| g.access != "none")
        .collect();

    // A bot with its own number uses that one unless it names another. An own number that is offline is an error,
    // never a reason to write from somebody else's.
    let own: Option<(String, String, String)> = db
        .query_row(
            "SELECT id, label, status FROM whatsapp_accounts WHERE purpose = 'bot' AND owner_bot_id = ?1",
            [&bot.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| "Could not check WhatsApp permissions.".to_owned())?;

    let selected = if let Some(raw_id) = requested_account.map(str::trim).filter(|s| !s.is_empty()) {
        let mut matches = granted.into_iter().filter(|g| {
            g.account_id == raw_id
                || g.account_label.eq_ignore_ascii_case(raw_id)
                || g.account_phone
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(raw_id))
        });
        let first = matches.next();
        if matches.next().is_some() {
            return Err("Ambiguous WhatsApp account. Specify a unique account ID.".into());
        }
        first.ok_or_else(|| {
            format!(
                "Permission denied: bot '{}' does not have WhatsApp access to account '{}'.",
                bot.name, raw_id
            )
        })?
    } else if let Some((id, label, status)) = own {
        let grant = granted.into_iter().find(|g| g.account_id == id);
        let ready = grant.as_ref().is_some_and(|g| {
            g.account_enabled
                && g.account_jid.is_some()
                && (status == "connected"
                    || (matches!(capability, RequiredCapability::Read) && status == "reconnecting"))
        });
        match grant {
            Some(grant) if ready => grant,
            Some(grant) if !grant.account_enabled => {
                return Err(format!(
                    "Your own WhatsApp number '{label}' ({id}) is disabled. No other account was used in its place."
                ));
            }
            _ => {
                let next = match status.as_str() {
                    RELINK_REQUIRED => "The person has to link it again in Integrations.",
                    "connected" => "The person has not granted you access to it.",
                    _ => "Retry shortly, or ask the person to check it in Integrations.",
                };
                return Err(format!(
                    "Your own WhatsApp number '{label}' ({id}) cannot be used now (status: '{status}'). {next} \
                     No other account was used in its place; name one with `account_id` only if the person wants that."
                ));
            }
        }
    } else {
        let pool: Vec<ResolvedGrant> = if granted.len() > 1 {
            let active: Vec<ResolvedGrant> = granted
                .iter()
                .filter(|g| g.account_enabled && g.account_jid.is_some())
                .cloned()
                .collect();
            if active.is_empty() {
                granted
            } else {
                let connected: Vec<ResolvedGrant> = active
                    .iter()
                    .filter(|g| g.account_status == "connected")
                    .cloned()
                    .collect();
                if connected.is_empty() {
                    active
                } else {
                    connected
                }
            }
        } else {
            granted
        };
        match pool.len() {
            0 => {
                return Err(format!(
                    "Permission denied: bot '{}' has no granted WhatsApp account. Ask the operator to grant access in Integrations.",
                    bot.name
                ));
            }
            1 => pool.into_iter().next().unwrap(),
            _ => {
                let choices = pool
                    .iter()
                    .map(|g| format!("{} ({})", g.account_id, g.account_label))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "Multiple WhatsApp accounts are granted ({choices}). Specify `account_id`."
                ));
            }
        }
    };

    match capability {
        RequiredCapability::Read => {
            if !access_allows_read(&selected.access) {
                return Err(format!(
                    "Permission denied: bot '{}' has '{}' access on WhatsApp account '{}' (requires 'read', 'read_draft', or 'read_send' to read chats).",
                    bot.name, selected.access, selected.account_label
                ));
            }
        }
        RequiredCapability::Draft => {
            if !access_allows_draft(&selected.access) {
                return Err(format!(
                    "Permission denied: bot '{}' has '{}' access on WhatsApp account '{}' (requires 'read_draft', 'read_send', or 'send_only' to create drafts).",
                    bot.name, selected.access, selected.account_label
                ));
            }
        }
        RequiredCapability::DirectSend => {
            if !access_allows_direct_send(&selected.access) {
                return Err(format!(
                    "Permission denied: bot '{}' has '{}' access on WhatsApp account '{}' (requires 'read_send' or 'send_only' to send directly; use whatsapp_draft for human-reviewed drafts).",
                    bot.name, selected.access, selected.account_label
                ));
            }
        }
    }

    if !selected.account_enabled {
        return Err(format!(
            "WhatsApp account '{}' ({}) is disabled. Re-enable it in Integrations.",
            selected.account_label, selected.account_id
        ));
    }
    if selected.account_jid.is_none() {
        return Err(format!(
            "WhatsApp account '{}' ({}) is not paired yet (status: '{}'). Pair it in Integrations.",
            selected.account_label, selected.account_id, selected.account_status
        ));
    }
    let allowed_status = match capability {
        RequiredCapability::Read => {
            matches!(selected.account_status.as_str(), "connected" | "reconnecting")
        }
        RequiredCapability::Draft | RequiredCapability::DirectSend => {
            selected.account_status == "connected"
        }
    };
    if !allowed_status {
        return Err(format!(
            "WhatsApp account '{}' ({}) is currently {} (not connected); retry shortly.",
            selected.account_label, selected.account_id, selected.account_status
        ));
    }
    Ok(selected)
}

fn attach_reconnecting_status(mut payload: Value, grant: &ResolvedGrant) -> String {
    if grant.account_status == "reconnecting" {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("status".into(), json!("reconnecting"));
            obj.insert(
                "note".into(),
                json!("Account is temporarily reconnecting; serving cached SQLite history."),
            );
        }
    }
    payload.to_string()
}

fn insert_media_fields(fields: &mut serde_json::Map<String, Value>, media: &StoredMedia) {
    for (key, value) in media.fields() {
        fields.insert(key.to_owned(), value);
    }
    if let Some(error) = media.error.as_deref().filter(|_| media.path().is_none()) {
        fields.insert("media_error".to_owned(), json!(error));
    }
}

fn chat_is_group(db: &Connection, account_id: &str, chat_jid: &str) -> bool {
    if chat_jid.ends_with("@g.us") {
        return true;
    }
    db.query_row(
        "SELECT is_group FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
        params![account_id, chat_jid],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some_and(|v| v != 0)
}

/// Converts user search text into a safe FTS5 MATCH query by quoting each whitespace token.
fn build_fts_query(raw: &str) -> Result<String, String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|tok| tok.replace('"', "\"\""))
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{tok}\""))
        .collect();
    if tokens.is_empty() {
        return Err("Search query must not be empty.".into());
    }
    if tokens.len() > 24 {
        return Err("Search query has too many terms (max 24).".into());
    }
    Ok(tokens.join(" "))
}

const MAX_MATCHED_CHATS_FOR_SEARCH: usize = 100;
const MAX_HYBRID_GROUPS_FOR_SEARCH: usize = 8;

struct SearchHit {
    id: String,
    chat_jid: String,
    chat_name: String,
    is_group: bool,
    sender_jid: String,
    sender_name: String,
    from_me: bool,
    body: String,
    media_type: Option<String>,
    timestamp_ms: i64,
}

impl SearchHit {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            chat_jid: row.get(1)?,
            chat_name: row.get(2)?,
            is_group: row.get::<_, i64>(3)? != 0,
            sender_jid: row.get(4)?,
            sender_name: row.get(5)?,
            from_me: row.get::<_, i64>(6)? != 0,
            body: row.get(7)?,
            media_type: row.get(8)?,
            timestamp_ms: row.get(9)?,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "chat_jid": self.chat_jid,
            "chat_name": self.chat_name,
            "is_group": self.is_group,
            "sender_jid": self.sender_jid,
            "sender_name": self.sender_name,
            "from_me": self.from_me,
            "body": self.body,
            "media_type": self.media_type,
            "timestamp_ms": self.timestamp_ms,
        })
    }
}

fn search_whatsapp_messages(
    db: &Connection,
    account_id: &str,
    allow_groups: bool,
    chat_filter: Option<&str>,
    raw_query: &str,
    fts_query: &str,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let allow_groups_i: i64 = if allow_groups { 1 } else { 0 };
    let mut hits_by_key: HashMap<(String, String), SearchHit> = HashMap::new();

    // 1. Standard FTS5 search over message body and sender_name.
    {
        let mut stmt = db
            .prepare(
                "SELECT m.id, m.chat_jid, COALESCE(c.name, m.chat_jid), COALESCE(c.is_group, 0),
                        m.sender_jid, m.sender_name, m.from_me, m.body, m.media_type, m.timestamp_ms
                 FROM whatsapp_messages_fts f
                 JOIN whatsapp_messages m ON m.rowid = f.rowid
                 LEFT JOIN whatsapp_chats c ON c.account_id = m.account_id AND c.jid = m.chat_jid
                 WHERE whatsapp_messages_fts MATCH ?1
                   AND m.account_id = ?2
                   AND (?3 IS NULL OR m.chat_jid = ?3)
                   AND (?4 = 1 OR (COALESCE(c.is_group, 0) = 0 AND m.chat_jid NOT LIKE '%@g.us'))
                 ORDER BY m.timestamp_ms DESC
                 LIMIT ?5",
            )
            .map_err(|e| format!("Could not prepare WhatsApp search: {e}"))?;
        let rows = stmt
            .query_map(
                params![fts_query, account_id, chat_filter, allow_groups_i, limit as i64],
                SearchHit::from_row,
            )
            .map_err(|e| format!("WhatsApp search failed: {e}"))?;
        for row in rows {
            let hit = row.map_err(|e| format!("Could not decode WhatsApp search results: {e}"))?;
            hits_by_key
                .entry((hit.chat_jid.clone(), hit.id.clone()))
                .or_insert(hit);
        }
    }

    // 2. Match accessible chats by chat/group name (case-insensitive substring / tokenized match).
    let query_tokens: Vec<String> = raw_query
        .split_whitespace()
        .map(|tok| tok.to_lowercase())
        .filter(|tok| !tok.is_empty())
        .collect();
    if !query_tokens.is_empty() {
        let mut chat_candidates: Vec<(String, String)> = Vec::new();

        {
            let mut chat_stmt = db
                .prepare(
                    "SELECT jid, name
                     FROM whatsapp_chats
                     WHERE account_id = ?1
                       AND (?2 IS NULL OR jid = ?2)
                       AND (?3 = 1 OR (is_group = 0 AND jid NOT LIKE '%@g.us'))
                     ORDER BY COALESCE(last_message_ms, 0) DESC",
                )
                .map_err(|e| format!("Could not prepare WhatsApp chat-name search: {e}"))?;
            let chat_rows = chat_stmt
                .query_map(params![account_id, chat_filter, allow_groups_i], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| format!("WhatsApp chat-name search failed: {e}"))?;

            for row in chat_rows {
                let (jid, name) =
                    row.map_err(|e| format!("Could not decode WhatsApp chats for search: {e}"))?;
                chat_candidates.push((jid, name));
            }
        }

        let (full_match_jids, hybrid_groups) =
            classify_chat_name_matches(&query_tokens, &chat_candidates);

        // 2a. Recent messages in chats whose name matches all query tokens.
        if !full_match_jids.is_empty() {
            let placeholders = (0..full_match_jids.len())
                .map(|idx| format!("?{}", idx + 3))
                .collect::<Vec<_>>()
                .join(", ");
            let limit_param = full_match_jids.len() + 3;
            let sql = format!(
                "SELECT m.id, m.chat_jid, COALESCE(c.name, m.chat_jid), COALESCE(c.is_group, 0),
                        m.sender_jid, m.sender_name, m.from_me, m.body, m.media_type, m.timestamp_ms
                 FROM whatsapp_messages m
                 LEFT JOIN whatsapp_chats c ON c.account_id = m.account_id AND c.jid = m.chat_jid
                 WHERE m.account_id = ?1
                   AND (?2 = 1 OR (COALESCE(c.is_group, 0) = 0 AND m.chat_jid NOT LIKE '%@g.us'))
                   AND m.chat_jid IN ({placeholders})
                 ORDER BY m.timestamp_ms DESC
                 LIMIT ?{limit_param}"
            );
            let mut sql_params: Vec<rusqlite::types::Value> =
                Vec::with_capacity(full_match_jids.len() + 3);
            sql_params.push(rusqlite::types::Value::Text(account_id.to_owned()));
            sql_params.push(rusqlite::types::Value::Integer(allow_groups_i));
            for jid in &full_match_jids {
                sql_params.push(rusqlite::types::Value::Text(jid.clone()));
            }
            sql_params.push(rusqlite::types::Value::Integer(limit as i64));

            let mut stmt = db
                .prepare(&sql)
                .map_err(|e| format!("Could not prepare WhatsApp chat-name message query: {e}"))?;
            let rows = stmt
                .query_map(params_from_iter(sql_params), SearchHit::from_row)
                .map_err(|e| format!("WhatsApp chat-name message query failed: {e}"))?;
            for row in rows {
                let hit =
                    row.map_err(|e| format!("Could not decode WhatsApp chat-name results: {e}"))?;
                hits_by_key
                    .entry((hit.chat_jid.clone(), hit.id.clone()))
                    .or_insert(hit);
            }
        }

        // 2b. Hybrid matches: some query tokens match chat name, remaining tokens match FTS5 inside those chats.
        for (remaining_raw, jids) in hybrid_groups {
            let Ok(rem_fts) = build_fts_query(&remaining_raw) else {
                continue;
            };
            let placeholders = (0..jids.len())
                .map(|idx| format!("?{}", idx + 4))
                .collect::<Vec<_>>()
                .join(", ");
            let limit_param = jids.len() + 4;
            let sql = format!(
                "SELECT m.id, m.chat_jid, COALESCE(c.name, m.chat_jid), COALESCE(c.is_group, 0),
                        m.sender_jid, m.sender_name, m.from_me, m.body, m.media_type, m.timestamp_ms
                 FROM whatsapp_messages_fts f
                 JOIN whatsapp_messages m ON m.rowid = f.rowid
                 LEFT JOIN whatsapp_chats c ON c.account_id = m.account_id AND c.jid = m.chat_jid
                 WHERE whatsapp_messages_fts MATCH ?1
                   AND m.account_id = ?2
                   AND (?3 = 1 OR (COALESCE(c.is_group, 0) = 0 AND m.chat_jid NOT LIKE '%@g.us'))
                   AND m.chat_jid IN ({placeholders})
                 ORDER BY m.timestamp_ms DESC
                 LIMIT ?{limit_param}"
            );
            let mut sql_params: Vec<rusqlite::types::Value> = Vec::with_capacity(jids.len() + 4);
            sql_params.push(rusqlite::types::Value::Text(rem_fts));
            sql_params.push(rusqlite::types::Value::Text(account_id.to_owned()));
            sql_params.push(rusqlite::types::Value::Integer(allow_groups_i));
            for jid in &jids {
                sql_params.push(rusqlite::types::Value::Text(jid.clone()));
            }
            sql_params.push(rusqlite::types::Value::Integer(limit as i64));

            let mut stmt = db
                .prepare(&sql)
                .map_err(|e| format!("Could not prepare WhatsApp hybrid search: {e}"))?;
            let rows = stmt
                .query_map(params_from_iter(sql_params), SearchHit::from_row)
                .map_err(|e| format!("WhatsApp hybrid search failed: {e}"))?;
            for row in rows {
                let hit =
                    row.map_err(|e| format!("Could not decode WhatsApp hybrid results: {e}"))?;
                hits_by_key
                    .entry((hit.chat_jid.clone(), hit.id.clone()))
                    .or_insert(hit);
            }
        }
    }

    let mut merged: Vec<SearchHit> = hits_by_key.into_values().collect();
    merged.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| b.id.cmp(&a.id))
            .then_with(|| b.chat_jid.cmp(&a.chat_jid))
    });
    merged.truncate(limit);
    Ok(merged.iter().map(SearchHit::to_json).collect())
}

fn classify_chat_name_matches(
    query_tokens: &[String],
    chat_candidates: &[(String, String)],
) -> (Vec<String>, BTreeMap<String, Vec<String>>) {
    let mut full_match_jids: Vec<String> = Vec::new();
    let mut hybrid_groups: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (jid, name) in chat_candidates {
        let lower_name = name.trim().to_lowercase();
        if lower_name.is_empty() {
            continue;
        }
        if query_tokens
            .iter()
            .all(|tok| lower_name.contains(tok.as_str()))
        {
            if full_match_jids.len() < MAX_MATCHED_CHATS_FOR_SEARCH {
                full_match_jids.push(jid.clone());
            }
        } else if query_tokens.len() > 1 {
            let mut matched_any = false;
            let mut remaining: Vec<&str> = Vec::new();
            for tok in query_tokens {
                if tok.chars().count() >= 2 && lower_name.contains(tok.as_str()) {
                    matched_any = true;
                } else {
                    remaining.push(tok.as_str());
                }
            }
            if matched_any && !remaining.is_empty() {
                let key = remaining.join(" ");
                if let Some(entry) = hybrid_groups.get_mut(&key) {
                    if entry.len() < MAX_MATCHED_CHATS_FOR_SEARCH {
                        entry.push(jid.clone());
                    }
                } else if hybrid_groups.len() < MAX_HYBRID_GROUPS_FOR_SEARCH {
                    hybrid_groups.insert(key, vec![jid.clone()]);
                }
            }
        }
    }
    (full_match_jids, hybrid_groups)
}

/// Normalizes a Baileys user JID such as `15551234567:4@s.whatsapp.net` to `15551234567@s.whatsapp.net`
/// for owner self-chat delivery.
pub(crate) fn normalize_self_jid(raw_jid: &str) -> Option<String> {
    let (user, domain) = raw_jid.split_once('@')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut parts = user.split(':');
    let base = parts.next()?;
    if domain != "s.whatsapp.net" || !digits(base)
        || parts.next().is_some_and(|device| !digits(device)) || parts.next().is_some()
    {
        return None;
    }
    Some(format!("{base}@{domain}"))
}

pub(crate) async fn bot_command_async(
    w: &Workspace,
    key: &str,
    command: Command,
) -> Result<String, String> {
    let bot = {
        let db = w
            .history
            .db()
            .map_err(|_| "Could not open workspace history.".to_owned())?;
        match bots::of_launch(&db, key).map_err(|_| "Could not verify bot identity.".to_owned())? {
            bots::Who::Bot(bot) => *bot,
            bots::Who::Helper => {
                return Err("Helpers cannot access WhatsApp tools directly. Report back to your parent bot.".into());
            }
            bots::Who::Nobody => {
                return Err("This terminal is not registered to a SwarmHub bot.".into());
            }
        }
    };
    let bridge = manager_for(&w.history);
    execute_bot_command_for_launch(&w.history, &bridge, &bot, Some(key), command).await
}

/// JSON-RPC MCP tool definitions for WhatsApp (never approve).
pub(crate) fn mcp_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "whatsapp_chats",
            "description": "List recent WhatsApp chats accessible to this bot (enforces per-bot access grants and group-chat permissions).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label when multiple accounts are granted." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of recent chats to return (default 20, max 50)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_search",
            "description": "Search WhatsApp messages in chats accessible to this bot by message body, sender name, or chat/group name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search terms to match against message body, sender name, or chat/group name." },
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label." },
                    "chat_jid": { "type": "string", "description": "Optional chat JID to scope the search to one conversation." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Maximum matching messages to return (default 15, max 30)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_read",
            "description": "Read recent messages in a specific WhatsApp chat JID (chronological order, bounded limit <= 50). A message with an image, voice note, video or document also has `media_path` (a local file to open with your file, image or transcription tools), `media_filename`, `media_mimetype`, `media_size` and `media_status`. When `media_status` is 'available', download the file with whatsapp_media.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_jid": { "type": "string", "description": "WhatsApp chat JID (e.g. 15551234567@s.whatsapp.net or 120363...@g.us)." },
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum messages to read (default 25, max 50)." }
                },
                "required": ["chat_jid"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_media",
            "description": "Download the image, voice note, video or document of one WhatsApp message (max 25 MiB) and return its local file path as `media_path`. Open that path with your file or image tools, or transcribe it if it is audio.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_jid": { "type": "string", "description": "WhatsApp chat JID of the message." },
                    "message_id": { "type": "string", "description": "The message's `id` from whatsapp_read or whatsapp_search." },
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label." }
                },
                "required": ["chat_jid", "message_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_draft",
            "description": "Create an outbound WhatsApp draft (text, a file, or both) linked to an actionable approval card in this bot's chat (or send directly if the target chat and bot are pre-approved in the operator's standing allowlist). Requires 'read_draft', 'read_send', or 'send_only' access.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_jid": { "type": "string", "description": "Destination WhatsApp chat JID." },
                    "body": { "type": "string", "description": "Exact plain-text message body, or an optional caption when file_path is given (required without file_path)." },
                    "file_path": { "type": "string", "description": "Optional absolute local file path to attach (max 25 MiB). The file is copied now, and exactly that copy is sent after approval." },
                    "file_name": { "type": "string", "description": "Optional display filename override for the attached file (defaults to the file's basename)." },
                    "as_voice_note": { "type": "boolean", "description": "Send the file as a voice note. It must be OGG/Opus, and body must be empty." },
                    "recipient_name": { "type": "string", "description": "Optional human-readable recipient or group name." },
                    "reply_to": { "type": "string", "description": "Optional WhatsApp message ID to quote-reply to." },
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label." },
                    "mode": {
                        "type": "string",
                        "enum": ["approval", "auto", "self_chat"],
                        "description": "'approval' (default) posts an approval card in this bot's chat (or auto-sends if allowlisted); 'auto' requires a standing-allowlist match (fails closed otherwise); 'self_chat' also sends a preview to the owner's own self-chat if enabled."
                    }
                },
                "required": ["chat_jid"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_send",
            "description": "Send a message or file attachment (images, videos, audio, PDFs, or documents up to 25 MiB) directly via a connected WhatsApp account granted 'read_send' or 'send_only' to this bot (rate-limited, deduplicated, and audited). Provide `body`, `file_path`, or both (`body` becomes the media caption). Bots with only 'read_draft' must use whatsapp_draft instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_jid": { "type": "string", "description": "Destination WhatsApp chat JID (e.g. 15551234567@s.whatsapp.net, 123456789012345@lid, or 120363...@g.us)." },
                    "body": { "type": "string", "description": "Optional plain-text message body or media caption (required when file_path is omitted)." },
                    "file_path": { "type": "string", "description": "Optional absolute local file path to an image, video, audio file, PDF, or document to attach (max 25 MiB)." },
                    "file_name": { "type": "string", "description": "Optional display filename override for the attached file (defaults to the file's basename)." },
                    "filename": { "type": "string", "description": "Same as file_name." },
                    "as_voice_note": { "type": "boolean", "description": "Send the file as a voice note. It must be OGG/Opus, and body must be empty." },
                    "recipient_name": { "type": "string", "description": "Optional human-readable recipient or group name." },
                    "reply_to": { "type": "string", "description": "Optional WhatsApp message ID to quote-reply to." },
                    "account_id": { "type": "string", "description": "Optional WhatsApp account ID or label." }
                },
                "required": ["chat_jid"],
                "additionalProperties": false
            }
        }),
    ]
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_whatsapp_draft_card_markdown(
    chat_jid: &str,
    recipient: &str,
    from_label: &str,
    body: &str,
    reply_to: Option<&str>,
) -> String {
    let safe_recipient = sanitize_header_value(recipient);
    let to_header = if safe_recipient.is_empty() || safe_recipient == chat_jid {
        chat_jid.to_owned()
    } else {
        format!("{safe_recipient} ({chat_jid})")
    };
    let safe_from = sanitize_header_value(from_label);
    let mut max_ticks = 2usize;
    let mut run = 0usize;
    for ch in body.chars() {
        if ch == '`' {
            run += 1;
            max_ticks = max_ticks.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(max_ticks + 1);
    let mut out = String::new();
    if let Some(msg_id) = reply_to {
        out.push_str(&format!("WhatsApp draft (replying to message {msg_id}):\n\n"));
    }
    out.push_str(&format!("{fence}draft\nchannel: WhatsApp\n"));
    if !safe_from.is_empty() {
        out.push_str(&format!("from: {safe_from}\n"));
    }
    out.push_str(&format!("to: {to_header}\n\n{body}\n{fence}"));
    out
}

fn create_approval_card_in_tx(
    tx: &Transaction<'_>,
    bot: &bots::Bot,
    launch_key: Option<&str>,
    draft_id: &str,
    card_text: &str,
    ts: i64,
) -> Result<i64, String> {
    let lookup_by_key = |key: &str| -> Result<Option<(String, String, String, i64, String)>, String> {
        tx.query_row(
            "SELECT launch_key, core_id, address, created_ms, agent
             FROM journal WHERE launch_key = ?1 LIMIT 1",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|_| "Could not look up bot launch session.".to_owned())
    };

    let mut resolved_launch: Option<(String, String, String, i64, String)> = None;
    if let Some(key) = launch_key.map(str::trim).filter(|k| !k.is_empty()) {
        resolved_launch = lookup_by_key(key)?;
    }
    if resolved_launch.is_none()
        && let Some(key) = bot.noted_launch.as_deref().map(str::trim).filter(|k| !k.is_empty())
    {
        resolved_launch = lookup_by_key(key)?;
    }
    if resolved_launch.is_none() {
        resolved_launch = tx
            .query_row(
                "SELECT launch_key, core_id, address, created_ms, agent
                 FROM journal WHERE launch_key IS NOT NULL AND agent = ?1
                 ORDER BY id DESC LIMIT 1",
                [&bot.agent_name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|_| "Could not look up bot launch session.".to_owned())?;
    }

    let (resolved_key, reply_id) = if let Some((key, core_id, address, created_ms, agent)) = resolved_launch {
        let reply_id: i64 = tx
            .query_row(
                "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'reply', 'received', ?6, 'whatsapp_draft', ?7)
                 RETURNING id",
                params![key, core_id, address, created_ms, agent, card_text, ts],
                |r| r.get(0),
            )
            .map_err(|_| "Could not post WhatsApp draft card to bot chat.".to_owned())?;
        (key, reply_id)
    } else {
        let fallback_key = launch_key
            .or(bot.noted_launch.as_deref())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("wa-draft-{draft_id}"));
        let reply_id: i64 = tx
            .query_row(
                "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                 VALUES (NULL, 'whatsapp', ?1, ?2, ?3, 'reply', 'received', ?4, 'whatsapp_draft', ?2)
                 RETURNING id",
                params![bot.id, ts, bot.agent_name, card_text],
                |r| r.get(0),
            )
            .map_err(|_| "Could not post WhatsApp draft card to bot chat.".to_owned())?;
        (fallback_key, reply_id)
    };

    bots::card_life::record_draft_for_reply(tx, bot, &resolved_key, reply_id, card_text, ts)
        .map_err(|_| "Could not record WhatsApp draft approval card.".to_owned())?
        .ok_or_else(|| "Could not parse WhatsApp draft approval card.".to_owned())
}

/// Core bot tool executor (separated from `Workspace` so unit tests can exercise it directly).
pub(crate) async fn execute_bot_command(
    history: &History,
    bridge: &Arc<BridgeManager>,
    bot: &bots::Bot,
    command: Command,
) -> Result<String, String> {
    execute_bot_command_for_launch(history, bridge, bot, bot.noted_launch.as_deref(), command).await
}

pub(crate) async fn execute_bot_command_for_launch(
    history: &History,
    bridge: &Arc<BridgeManager>,
    bot: &bots::Bot,
    launch_key: Option<&str>,
    command: Command,
) -> Result<String, String> {
    match command {
        Command::Chats { account_id, limit } => {
            let limit = limit.unwrap_or(DEFAULT_CHATS_LIMIT).clamp(1, MAX_CHATS_LIMIT);
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            let mut stmt = db
                .prepare(
                    "SELECT jid, name, is_group, last_message_ms, unread_count
                     FROM whatsapp_chats
                     WHERE account_id = ?1 AND (?2 = 1 OR is_group = 0)
                     ORDER BY COALESCE(last_message_ms, 0) DESC
                     LIMIT ?3",
                )
                .map_err(|_| "Could not query WhatsApp chats.".to_owned())?;
            let rows: Vec<Value> = stmt
                .query_map(
                    params![grant.account_id, if grant.allow_groups { 1 } else { 0 }, limit as i64],
                    |row| {
                        Ok(json!({
                            "jid": row.get::<_, String>(0)?,
                            "name": row.get::<_, String>(1)?,
                            "is_group": row.get::<_, i64>(2)? != 0,
                            "last_message_ms": row.get::<_, Option<i64>>(3)?,
                            "unread_count": row.get::<_, i64>(4)?,
                        }))
                    },
                )
                .map_err(|_| "Could not list WhatsApp chats.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode WhatsApp chats.".to_owned())?;

            Ok(attach_reconnecting_status(
                json!({
                    "account_id": grant.account_id,
                    "account_label": grant.account_label,
                    "chats": rows,
                }),
                &grant,
            ))
        }
        Command::Search {
            account_id,
            query,
            chat_jid,
            limit,
        } => {
            let limit = limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT);
            let fts_query = build_fts_query(&query)?;
            let chat_filter = match chat_jid {
                Some(raw) => Some(validate_chat_jid(&raw)?),
                None => None,
            };
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            if let Some(ref jid) = chat_filter
                && !grant.allow_groups
                && chat_is_group(&db, &grant.account_id, jid)
            {
                return Err("Permission denied: group chat access is disabled for this bot.".into());
            }

            let hits = search_whatsapp_messages(
                &db,
                &grant.account_id,
                grant.allow_groups,
                chat_filter.as_deref(),
                &query,
                &fts_query,
                limit,
            )?;

            Ok(attach_reconnecting_status(
                json!({
                    "account_id": grant.account_id,
                    "query": query.trim(),
                    "matches": hits,
                }),
                &grant,
            ))
        }
        Command::Read {
            account_id,
            chat_jid,
            limit,
        } => {
            let chat_jid = validate_chat_jid(&chat_jid)?;
            let limit = limit.unwrap_or(DEFAULT_READ_LIMIT).clamp(1, MAX_READ_LIMIT);
            let db = history
                .db()
                .map_err(|_| "Could not open workspace history.".to_owned())?;
            let grant = resolve_bot_grant(&db, bot, account_id.as_deref(), RequiredCapability::Read)?;
            if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_jid) {
                return Err("Permission denied: group chat access is disabled for this bot.".into());
            }

            let chat_name: String = db
                .query_row(
                    "SELECT name FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
                    params![grant.account_id, chat_jid],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or_else(|| chat_jid.clone());

            let mut stmt = db
                .prepare(
                    "SELECT id, sender_jid, sender_name, from_me, body, media_type, timestamp_ms
                     FROM whatsapp_messages
                     WHERE account_id = ?1 AND chat_jid = ?2
                     ORDER BY timestamp_ms DESC
                     LIMIT ?3",
                )
                .map_err(|_| "Could not read WhatsApp messages.".to_owned())?;
            let mut messages: Vec<Value> = stmt
                .query_map(params![grant.account_id, chat_jid, limit as i64], |row| {
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "sender_jid": row.get::<_, String>(1)?,
                        "sender_name": row.get::<_, String>(2)?,
                        "from_me": row.get::<_, i64>(3)? != 0,
                        "body": row.get::<_, String>(4)?,
                        "media_type": row.get::<_, Option<String>>(5)?,
                        "timestamp_ms": row.get::<_, i64>(6)?,
                    }))
                })
                .map_err(|_| "Could not query WhatsApp messages.".to_owned())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "Could not decode WhatsApp messages.".to_owned())?;
            messages.reverse();

            let mut downloadable = false;
            for message in &mut messages {
                let Some(fields) = message.as_object_mut() else { continue };
                if !fields.get("media_type").and_then(Value::as_str).is_some_and(is_file_kind) {
                    continue;
                }
                let Some(id) = fields.get("id").and_then(Value::as_str).map(str::to_owned) else {
                    continue;
                };
                let media = load_media(&db, &grant.account_id, &chat_jid, &id)
                    .map_err(|_| "Could not read the files of WhatsApp messages.".to_owned())?;
                let Some(media) = media else { continue };
                downloadable |= media.state() == "available";
                insert_media_fields(fields, &media);
            }
            let mut out = json!({
                "account_id": grant.account_id,
                "chat_jid": chat_jid,
                "chat_name": chat_name,
                "messages": messages,
            });
            if downloadable && let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "media_note".to_owned(),
                    json!("`media_path` is a local file. Where `media_status` is \"available\", call `whatsapp_media` with the chat_jid and the message id to download it."),
                );
            }

            Ok(attach_reconnecting_status(out, &grant))
        }
        Command::Media {
            account_id,
            chat_jid,
            message_id,
        } => {
            let chat_jid = validate_chat_jid(&chat_jid)?;
            let message_id = message_id.trim().to_owned();
            if message_id.is_empty()
                || message_id.chars().count() > MAX_REPLY_TO_CHARS
                || message_id.chars().any(char::is_control)
            {
                return Err("`message_id` must be the `id` of a message from whatsapp_read.".into());
            }
            // Grant, group rule and message, read together: before the download and again after it.
            let readable = |account: Option<&str>| -> Result<(ResolvedGrant, StoredMedia), String> {
                let db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let grant = resolve_bot_grant(&db, bot, account, RequiredCapability::Read)?;
                if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_jid) {
                    return Err("Permission denied: group chat access is disabled for this bot.".into());
                }
                let media = load_media(&db, &grant.account_id, &chat_jid, &message_id)
                    .map_err(|_| "Could not read the WhatsApp message.".to_owned())?
                    .ok_or("No message with this `message_id` is stored for this WhatsApp chat.")?;
                Ok((grant, media))
            };
            let (grant, media) = readable(account_id.as_deref())?;
            if !media.has_file() {
                return Err("This WhatsApp message has no file.".into());
            }
            let path = bridge.fetch_media(&grant.account_id, &media).await?;
            let (grant, media) = readable(Some(grant.account_id.as_str()))?;
            let mut out = json!({
                "account_id": grant.account_id,
                "chat_jid": chat_jid,
                "message_id": message_id,
                "sender_name": media.sender_name,
                "from_me": media.message.from_me,
                "timestamp_ms": media.message.timestamp_ms,
                "media_type": media.kind,
            });
            if let Some(obj) = out.as_object_mut() {
                insert_media_fields(obj, &media);
                obj.insert("media_path".to_owned(), json!(path.to_str()));
            }
            Ok(attach_reconnecting_status(out, &grant))
        }
        Command::Draft {
            account_id,
            chat_jid,
            recipient_name,
            body: raw_body,
            reply_to,
            mode,
            file_path,
            filename,
            as_voice_note,
        } => {
            let chat_jid = validate_chat_jid(&chat_jid)?;
            check_file_arguments(file_path.as_deref(), filename.as_deref(), as_voice_note)?;
            let text = if file_path.is_some() {
                validate_optional_caption(&raw_body)?
            } else {
                validate_draft_body(&raw_body)?
            };
            drop(raw_body);
            let reply_to = match reply_to {
                Some(raw) => Some(validate_reply_to(&raw)?),
                None => None,
            };
            let mode = mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("approval")
                .to_ascii_lowercase();
            if !matches!(mode.as_str(), "approval" | "auto" | "self_chat") {
                return Err("Draft `mode` must be 'approval', 'auto', or 'self_chat'.".into());
            }

            let allowlist = if mode == "self_chat" {
                None
            } else {
                Some(load_standing_allowlist(history)?)
            };
            let standing_match = allowlist
                .as_ref()
                .and_then(|policy| match_standing_allowlist(policy, &chat_jid, bot))
                .cloned();

            if mode == "auto" && standing_match.is_none() {
                return Err(format!(
                    "Permission denied: ({}, {}) is not allowlisted in {STANDING_ALLOWLIST_FILE}.",
                    chat_jid, bot.name
                ));
            }

            let staged = match file_path.as_deref() {
                Some(raw_path) => {
                    // Verify the grant before touching the filesystem (no file-existence oracle).
                    {
                        let db = history
                            .db()
                            .map_err(|_| "Could not open workspace history.".to_owned())?;
                        let grant = resolve_bot_grant(
                            &db,
                            bot,
                            account_id.as_deref(),
                            RequiredCapability::Draft,
                        )?;
                        if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_jid) {
                            return Err(
                                "Permission denied: group chat drafting is disabled for this bot.".into(),
                            );
                        }
                    }
                    sweep_outbound_spool(history, now());
                    Some(stage_attachment(history, raw_path, filename.as_deref(), &text, as_voice_note)?)
                }
                None => None,
            };
            let body = match staged.as_ref() {
                Some(staged) => format_attachment_audit_body(&text, &staged.attachment),
                None => text,
            };

            let draft_id = random_hex_id();
            let ts = now();

            if let Some(entry) = standing_match {
                let (grant, resolved_recipient) = {
                    let mut db = history
                        .db()
                        .map_err(|_| "Could not open workspace history.".to_owned())?;
                    let tx = db
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(|_| "Could not start WhatsApp draft transaction.".to_owned())?;
                    let grant = resolve_bot_grant(&tx, bot, account_id.as_deref(), RequiredCapability::Draft)?;
                    if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_jid) {
                        return Err(
                            "Permission denied: group chat drafting is disabled for this bot.".into(),
                        );
                    }
                    let recipient = if access_allows_read(&grant.access) {
                        tx.query_row(
                            "SELECT name FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
                            params![grant.account_id, chat_jid],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()
                        .map_err(|_| "Could not resolve WhatsApp chat.".to_owned())?
                        .filter(|s| !s.trim().is_empty())
                    } else {
                        None
                    }
                    .or_else(|| {
                        recipient_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| entry.label.clone());

                    tx.execute(
                        "INSERT INTO whatsapp_outbound_drafts
                            (id, account_id, bot_name, chat_jid, recipient_name, body, reply_to,
                             status, card_id, decided_by, policy_ref, created_ms, updated_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', NULL, 'standing-policy', ?8, ?9, ?9)",
                        params![
                            draft_id,
                            grant.account_id,
                            bot.name,
                            chat_jid,
                            recipient,
                            body,
                            reply_to,
                            entry.policy_ref,
                            ts,
                        ],
                    )
                    .map_err(|_| "Could not store WhatsApp outbound draft.".to_owned())?;
                    if let Some(staged) = staged.as_ref() {
                        save_draft_file(&tx, &draft_id, staged)?;
                    }
                    tx.commit()
                        .map_err(|_| "Could not commit WhatsApp outbound draft.".to_owned())?;
                    (grant, recipient)
                };

                match execute_claimed_draft(
                    history,
                    bridge,
                    &draft_id,
                    "standing-policy",
                    Some(&entry.policy_ref),
                    None,
                    false,
                    DraftClaimMode::Pending,
                )
                .await
                {
                    Ok(sent) => {
                        let mut out = json!({
                            "draft_id": sent.id,
                            "account_id": grant.account_id,
                            "chat_jid": sent.chat_jid,
                            "recipient_name": resolved_recipient,
                            "reply_to": sent.reply_to,
                            "status": sent.status,
                            "mode": mode,
                            "card_id": Value::Null,
                            "provider_msg_id": sent.provider_msg_id,
                            "decided_by": sent.decided_by,
                            "policy_ref": sent.policy_ref,
                            "sent_ms": sent.sent_ms,
                            "note": format!("Sent directly under standing-policy ({}).", entry.policy_ref),
                        });
                        if let Some(staged) = staged.as_ref()
                            && let Some(obj) = out.as_object_mut()
                        {
                            obj.insert("attachment".to_owned(), attachment_json(&staged.attachment));
                        }
                        return Ok(out.to_string());
                    }
                    Err((_status, reason)) => {
                        if let Ok(db) = history.db() {
                            let _ = db.execute(
                                "UPDATE whatsapp_outbound_drafts
                                 SET status = 'failed', error = ?2, updated_ms = ?3
                                 WHERE id = ?1 AND status = 'pending'",
                                params![draft_id, reason, now()],
                            );
                            history.notify_changed();
                        }
                        return Err(reason);
                    }
                }
            }

            let (grant, resolved_recipient, card_id) = {
                let mut db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| "Could not start WhatsApp draft transaction.".to_owned())?;
                let grant = resolve_bot_grant(&tx, bot, account_id.as_deref(), RequiredCapability::Draft)?;
                if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_jid) {
                    return Err("Permission denied: group chat drafting is disabled for this bot.".into());
                }
                let recipient = if access_allows_read(&grant.access) {
                    tx.query_row(
                        "SELECT name FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
                        params![grant.account_id, chat_jid],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "Could not resolve WhatsApp chat.")?
                    .filter(|s| !s.trim().is_empty())
                } else {
                    None
                }
                .or_else(|| recipient_name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()))
                .unwrap_or_else(|| chat_jid.clone());

                let from_label = grant
                    .account_phone
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&grant.account_label);
                let card_text = format_whatsapp_draft_card_markdown(
                    &chat_jid,
                    &recipient,
                    from_label,
                    &body,
                    reply_to.as_deref(),
                );
                let card_id =
                    create_approval_card_in_tx(&tx, bot, launch_key, &draft_id, &card_text, ts)?;
                let card_id_str = card_id.to_string();

                tx.execute(
                    "INSERT INTO whatsapp_outbound_drafts
                        (id, account_id, bot_name, chat_jid, recipient_name, body, reply_to,
                         status, card_id, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9, ?9)",
                    params![
                        draft_id,
                        grant.account_id,
                        bot.name,
                        chat_jid,
                        recipient,
                        body,
                        reply_to,
                        card_id_str,
                        ts,
                    ],
                )
                .map_err(|_| "Could not store WhatsApp outbound draft.".to_owned())?;
                if let Some(staged) = staged.as_ref() {
                    save_draft_file(&tx, &draft_id, staged)?;
                    // The card's one-line summary is cut short. It names the file even after a long caption.
                    tx.execute(
                        "UPDATE bot_cards SET question = question || ' … ' || ?2
                         WHERE id = ?1 AND instr(question, ?2) = 0",
                        params![card_id, attachment_marker(&staged.attachment)],
                    )
                    .map_err(|_| "Could not name the file on the WhatsApp draft card.".to_owned())?;
                }
                tx.commit()
                    .map_err(|_| "Could not commit WhatsApp outbound draft.".to_owned())?;
                history.notify_changed();
                (grant, recipient, card_id_str)
            };
            let attachment = staged.map(StagedAttachment::keep);

            let mut self_chat_msg_id: Option<String> = None;
            let mut self_chat_note: Option<String> = None;
            if mode == "self_chat" {
                if !grant.self_chat_drafts {
                    self_chat_note = Some(
                        "Self-chat drafts are disabled for this account; queued for operator approval instead."
                            .into(),
                    );
                } else {
                    if let Some(owner) = grant.account_jid.as_deref()
                        && let Some(self_jid) = normalize_self_jid(owner)
                    {
                        let preview = format!(
                            "[SwarmHub Draft #{draft_id} by {} for {} ({})]\n\n{}",
                            bot.name, resolved_recipient, chat_jid, body
                        );
                        match bridge.send_message(&grant.account_id, owner, &self_jid, &preview).await {
                            Ok(msg_id) => {
                                self_chat_msg_id = Some(msg_id);
                                self_chat_note = Some(
                                    "Preview posted to your self-chat. Sending to the recipient still requires explicit operator approval."
                                        .into(),
                                );
                            }
                            Err(SendError::NotSent(err) | SendError::Unconfirmed(err)) => {
                                self_chat_note = Some(format!(
                                    "Could not post self-chat preview ({err}); draft remains queued for operator approval."
                                ));
                            }
                        }
                    } else {
                        self_chat_note = Some(
                            "Owner JID is not available yet; draft remains queued for operator approval."
                                .into(),
                        );
                    }
                }
            }

            let mut out = json!({
                "draft_id": draft_id,
                "card_id": card_id,
                "account_id": grant.account_id,
                "chat_jid": chat_jid,
                "recipient_name": resolved_recipient,
                "reply_to": reply_to,
                "status": "pending",
                "mode": mode,
                "self_chat_msg_id": self_chat_msg_id,
                "note": self_chat_note.unwrap_or_else(|| "Draft approval card posted in chat. Click 'Send it' to deliver via WhatsApp.".into()),
            });
            if let Some(attachment) = attachment.as_ref()
                && let Some(obj) = out.as_object_mut()
            {
                obj.insert("attachment".to_owned(), attachment_json(attachment));
            }
            Ok(out.to_string())
        }
        Command::Send {
            account_id,
            chat_jid,
            recipient_name,
            body: raw_body,
            reply_to,
            file_path,
            filename,
            as_voice_note,
        } => {
            let chat_jid = validate_chat_jid(&chat_jid)?;
            let reply_to = match reply_to {
                Some(raw) => Some(validate_reply_to(&raw)?),
                None => None,
            };
            let has_file = file_path.is_some();
            check_file_arguments(file_path.as_deref(), filename.as_deref(), as_voice_note)?;
            if !has_file && raw_body.trim().is_empty() {
                return Err("Provide a non-empty `body` or `file_path` to send.".into());
            }
            let validated_body = if has_file {
                validate_optional_caption(&raw_body)?
            } else {
                validate_draft_body(&raw_body)?
            };
            drop(raw_body);

            // Verify direct-send authorization before touching the filesystem (no file-existence oracle).
            {
                let db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let grant = resolve_bot_grant(
                    &db,
                    bot,
                    account_id.as_deref(),
                    RequiredCapability::DirectSend,
                )?;
                if !grant.allow_groups && chat_is_group(&db, &grant.account_id, &chat_jid) {
                    return Err(
                        "Permission denied: group chat sending is disabled for this bot.".into(),
                    );
                }
            }

            let staged_attachment = match file_path.as_deref() {
                Some(raw_path) => Some(stage_attachment(
                    history,
                    raw_path,
                    filename.as_deref(),
                    &validated_body,
                    as_voice_note,
                )?),
                None => None,
            };
            let audit_body = match staged_attachment.as_ref() {
                Some(staged) => format_attachment_audit_body(&validated_body, &staged.attachment),
                None => validated_body.clone(),
            };

            let draft_id = random_hex_id();
            let ts = now();

            let (grant, resolved_recipient) = {
                let mut db = history
                    .db()
                    .map_err(|_| "Could not open workspace history.".to_owned())?;
                let tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| "Could not start WhatsApp send transaction.".to_owned())?;
                let grant = resolve_bot_grant(
                    &tx,
                    bot,
                    account_id.as_deref(),
                    RequiredCapability::DirectSend,
                )?;
                if !grant.allow_groups && chat_is_group(&tx, &grant.account_id, &chat_jid) {
                    return Err(
                        "Permission denied: group chat sending is disabled for this bot.".into(),
                    );
                }
                if let Some(reason) = whatsapp_accounts::outbound_refusal(&tx, &grant.account_id, &chat_jid, false)
                    .map_err(|_| "Could not check the WhatsApp contacts.".to_owned())?
                {
                    return Err(reason);
                }
                check_send_guards(&tx, &grant.account_id, &chat_jid, &draft_id, &audit_body, ts)
                    .map_err(|(_status, reason)| reason)?;
                let recipient = if access_allows_read(&grant.access) {
                    tx.query_row(
                        "SELECT name FROM whatsapp_chats WHERE account_id = ?1 AND jid = ?2",
                        params![grant.account_id, chat_jid],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|_| "Could not resolve WhatsApp chat.".to_owned())?
                    .filter(|s| !s.trim().is_empty())
                } else {
                    None
                }
                .or_else(|| {
                    recipient_name
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| chat_jid.clone());

                tx.execute(
                    "INSERT INTO whatsapp_outbound_drafts
                        (id, account_id, bot_name, chat_jid, recipient_name, body, reply_to,
                         status, card_id, decided_by, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', NULL, 'bot_direct_send', ?8, ?8)",
                    params![
                        draft_id,
                        grant.account_id,
                        bot.name,
                        chat_jid,
                        recipient,
                        audit_body,
                        reply_to,
                        ts,
                    ],
                )
                .map_err(|_| "Could not store WhatsApp send audit record.".to_owned())?;
                if let Some(staged) = staged_attachment.as_ref() {
                    save_draft_file(&tx, &draft_id, staged)?;
                }
                tx.commit()
                    .map_err(|_| "Could not commit WhatsApp send audit record.".to_owned())?;
                (grant, recipient)
            };

            match execute_claimed_draft(
                history,
                bridge,
                &draft_id,
                "bot_direct_send",
                None,
                None,
                false,
                DraftClaimMode::Pending,
            )
            .await
            {
                Ok(sent) => {
                    let mut out = json!({
                        "draft_id": sent.id,
                        "account_id": grant.account_id,
                        "chat_jid": sent.chat_jid,
                        "recipient_name": resolved_recipient,
                        "reply_to": sent.reply_to,
                        "status": sent.status,
                        "provider_msg_id": sent.provider_msg_id,
                        "decided_by": sent.decided_by,
                        "sent_ms": sent.sent_ms,
                    });
                    if let Some(staged) = staged_attachment.as_ref()
                        && let Some(obj) = out.as_object_mut()
                    {
                        obj.insert("attachment".to_owned(), attachment_json(&staged.attachment));
                    }
                    Ok(out.to_string())
                }
                Err((_status, reason)) => {
                    if let Ok(db) = history.db() {
                        let _ = db.execute(
                            "UPDATE whatsapp_outbound_drafts
                             SET status = 'failed', error = ?2, updated_ms = ?3
                             WHERE id = ?1 AND status = 'pending'",
                            params![draft_id, reason, now()],
                        );
                        history.notify_changed();
                    }
                    Err(reason)
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CLI: `swarmhub-herdr whatsapp chats|search|read|media|draft|send`
// ---------------------------------------------------------------------------

pub(crate) fn cli_help_text(args: &[String]) -> Option<&'static str> {
    let first = args.first().map(String::as_str)?;
    if matches!(first, "--help" | "-h" | "help") {
        return Some(CLI_USAGE);
    }
    let has_help = args[1..]
        .iter()
        .any(|a| matches!(a.as_str(), "--help" | "-h"));
    if has_help {
        return match first {
            "send" => Some(SEND_CLI_USAGE),
            "chats" | "search" | "read" | "media" | "draft" => Some(CLI_USAGE),
            _ => None,
        };
    }
    None
}

fn resolve_cli_command_paths_with_cwd(command: &mut Command, cwd: &FsPath) -> Result<(), String> {
    if let Command::Send {
        file_path: Some(raw_path),
        ..
    }
    | Command::Draft {
        file_path: Some(raw_path),
        ..
    } = command
    {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err("Missing value after --file.".into());
        }
        let updated = if !FsPath::new(trimmed).is_absolute() {
            let resolved = cwd.join(trimmed);
            resolved
                .to_str()
                .ok_or_else(|| "Resolved --file path must be valid UTF-8.".to_owned())?
                .to_owned()
        } else {
            trimmed.to_owned()
        };
        *raw_path = updated;
    }
    Ok(())
}

fn resolve_cli_command_paths(command: &mut Command) -> Result<(), String> {
    let needs_cwd = matches!(
        command,
        Command::Send {
            file_path: Some(raw_path),
            ..
        } | Command::Draft {
            file_path: Some(raw_path),
            ..
        } if !FsPath::new(raw_path.trim()).is_absolute()
    );
    if needs_cwd {
        let cwd = std::env::current_dir().map_err(|_| {
            "Could not determine current working directory to resolve --file path.".to_owned()
        })?;
        resolve_cli_command_paths_with_cwd(command, &cwd)
    } else if let Command::Send {
        file_path: Some(raw_path),
        ..
    }
    | Command::Draft {
        file_path: Some(raw_path),
        ..
    } = command
    {
        let trimmed = raw_path.trim().to_owned();
        if trimmed.is_empty() {
            return Err("Missing value after --file.".into());
        }
        *raw_path = trimmed;
        Ok(())
    } else {
        Ok(())
    }
}

pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    if let Some(help) = cli_help_text(&args) {
        println!("{help}");
        return Ok(());
    }
    let mut command = parse_cli(&args)?;
    resolve_cli_command_paths(&mut command)?;
    let timeout = match &command {
        Command::Send { file_path: Some(_), .. } | Command::Draft { file_path: Some(_), .. } => {
            std::time::Duration::from_secs(150)
        }
        _ => std::time::Duration::from_secs(60),
    };
    let said = road::ask(
        Action::Bot(bots::cli::Ask::Whatsapp { command }),
        timeout,
    )
    .map_err(bots::cli::worded)?;
    println!("{}", said.text);
    Ok(())
}

pub(crate) fn parse_cli(args: &[String]) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(CLI_USAGE.into());
    };
    let rest = &args[1..];
    match sub {
        "chats" => {
            let mut account_id = None;
            let mut limit = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(
                            rest.get(i)
                                .ok_or("Missing value after --account.")?
                                .clone(),
                        );
                    }
                    "--limit" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --limit.")?;
                        limit = Some(v.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
                    }
                    other => return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}")),
                }
                i += 1;
            }
            Ok(Command::Chats { account_id, limit })
        }
        "search" => {
            let mut account_id = None;
            let mut chat_jid = None;
            let mut limit = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("Missing value after --account.")?.clone());
                    }
                    "--chat" => {
                        i += 1;
                        chat_jid = Some(rest.get(i).ok_or("Missing value after --chat.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --limit.")?;
                        limit = Some(v.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            let query = positional.join(" ").trim().to_owned();
            if query.is_empty() {
                return Err(format!("Provide a search query.\n{CLI_USAGE}"));
            }
            Ok(Command::Search {
                account_id,
                query,
                chat_jid,
                limit,
            })
        }
        "read" => {
            let mut account_id = None;
            let mut limit = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("Missing value after --account.")?.clone());
                    }
                    "--limit" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --limit.")?;
                        limit = Some(v.parse::<usize>().map_err(|_| "--limit must be a positive integer.")?);
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            let Some(chat_jid) = positional.into_iter().next() else {
                return Err(format!("Provide CHAT_JID.\n{CLI_USAGE}"));
            };
            Ok(Command::Read {
                account_id,
                chat_jid,
                limit,
            })
        }
        "media" => {
            let mut account_id = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("Missing value after --account.")?.clone());
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            let [chat_jid, message_id] = positional.as_slice() else {
                return Err(format!("Provide CHAT_JID and MESSAGE_ID.\n{CLI_USAGE}"));
            };
            Ok(Command::Media {
                account_id,
                chat_jid: chat_jid.clone(),
                message_id: message_id.clone(),
            })
        }
        "draft" => {
            let mut account_id = None;
            let mut recipient_name = None;
            let mut reply_to = None;
            let mut mode = None;
            let mut file_path = None;
            let mut filename = None;
            let mut as_voice_note = false;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("Missing value after --account.")?.clone());
                    }
                    "--recipient" => {
                        i += 1;
                        recipient_name = Some(rest.get(i).ok_or("Missing value after --recipient.")?.clone());
                    }
                    "--reply-to" => {
                        i += 1;
                        reply_to = Some(rest.get(i).ok_or("Missing value after --reply-to.")?.clone());
                    }
                    "--mode" => {
                        i += 1;
                        mode = Some(rest.get(i).ok_or("Missing value after --mode.")?.clone());
                    }
                    "--file" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --file.")?;
                        if v.trim().is_empty() {
                            return Err("Missing value after --file.".into());
                        }
                        file_path = Some(v.clone());
                    }
                    "--filename" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --filename.")?;
                        if v.trim().is_empty() {
                            return Err("Missing value after --filename.".into());
                        }
                        filename = Some(v.clone());
                    }
                    "--voice-note" => as_voice_note = true,
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            if positional.is_empty() || (positional.len() < 2 && file_path.is_none()) {
                return Err(format!("Provide CHAT_JID and BODY (or --file PATH).\n{CLI_USAGE}"));
            }
            if file_path.is_none() && (filename.is_some() || as_voice_note) {
                return Err(format!("--filename and --voice-note require --file PATH.\n{CLI_USAGE}"));
            }
            let chat_jid = positional.remove(0);
            let body = positional.join(" ");
            Ok(Command::Draft {
                account_id,
                chat_jid,
                recipient_name,
                body,
                reply_to,
                mode,
                file_path,
                filename,
                as_voice_note,
            })
        }
        "send" => {
            let mut account_id = None;
            let mut recipient_name = None;
            let mut reply_to = None;
            let mut file_path = None;
            let mut filename = None;
            let mut as_voice_note = false;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--account" => {
                        i += 1;
                        account_id = Some(rest.get(i).ok_or("Missing value after --account.")?.clone());
                    }
                    "--recipient" => {
                        i += 1;
                        recipient_name = Some(rest.get(i).ok_or("Missing value after --recipient.")?.clone());
                    }
                    "--reply-to" => {
                        i += 1;
                        reply_to = Some(rest.get(i).ok_or("Missing value after --reply-to.")?.clone());
                    }
                    "--file" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --file.")?;
                        if v.trim().is_empty() {
                            return Err("Missing value after --file.".into());
                        }
                        file_path = Some(v.clone());
                    }
                    "--filename" => {
                        i += 1;
                        let v = rest.get(i).ok_or("Missing value after --filename.")?;
                        if v.trim().is_empty() {
                            return Err("Missing value after --filename.".into());
                        }
                        filename = Some(v.clone());
                    }
                    "--voice-note" => as_voice_note = true,
                    other if other.starts_with("--") => {
                        return Err(format!("Unknown flag `{other}`.\n{CLI_USAGE}"));
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            if positional.is_empty() {
                return Err(format!("Provide CHAT_JID and BODY (or --file PATH).\n{CLI_USAGE}"));
            }
            if filename.is_some() && file_path.is_none() {
                return Err(format!("--filename requires --file PATH.\n{SEND_CLI_USAGE}"));
            }
            if as_voice_note && file_path.is_none() {
                return Err(format!("--voice-note requires --file PATH.\n{SEND_CLI_USAGE}"));
            }
            let chat_jid = positional.remove(0);
            let body = positional.join(" ");
            if body.trim().is_empty() && file_path.is_none() {
                return Err(format!("Provide BODY or --file PATH.\n{SEND_CLI_USAGE}"));
            }
            Ok(Command::Send {
                account_id,
                chat_jid,
                recipient_name,
                body,
                reply_to,
                file_path,
                filename,
                as_voice_note,
            })
        }
        _ => Err(CLI_USAGE.into()),
    }
}

/// Dynamic launch-note summary of a bot's granted WhatsApp capabilities (parallels `gmail_integration::prompt_hint_for_bot`).
pub(crate) fn prompt_hint_for_bot(
    db: &Connection,
    bot_name: &str,
    bot_id: Option<&str>,
    bot_agent_name: Option<&str>,
    cmd: &str,
) -> rusqlite::Result<Option<String>> {
    let mut stmt = db.prepare(
        "SELECT a.label, a.phone_number, a.id, g.access, g.bot_name
         FROM whatsapp_bot_grants g
         JOIN whatsapp_accounts a ON a.id = g.account_id
         WHERE a.enabled = 1
           AND (
               lower(g.bot_name) = lower(?1)
               OR (?2 IS NOT NULL AND ?2 != '' AND lower(g.bot_name) = lower(?2))
               OR (?3 IS NOT NULL AND ?3 != '' AND lower(g.bot_name) = lower(?3))
           )
         ORDER BY a.created_ms ASC, a.id ASC, g.bot_name ASC",
    )?;
    let raw_rows: Vec<(String, Option<String>, String, String, String)> = stmt
        .query_map(params![bot_name, bot_id, bot_agent_name], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut deduped: Vec<(u8, (String, Option<String>, String, String))> =
        Vec::with_capacity(raw_rows.len());
    let mut index_by_account: HashMap<String, usize> = HashMap::new();
    for (label, phone, id, access, grant_bot_name) in raw_rows {
        let Some(rank) = bot_grant_match_rank(&grant_bot_name, bot_name, bot_id, bot_agent_name)
        else {
            continue;
        };
        if let Some(&idx) = index_by_account.get(&id) {
            if rank < deduped[idx].0 {
                deduped[idx] = (rank, (label, phone, id, access));
            }
        } else {
            let idx = deduped.len();
            index_by_account.insert(id.clone(), idx);
            deduped.push((rank, (label, phone, id, access)));
        }
    }
    let rows: Vec<(String, Option<String>, String, String)> = deduped
        .into_iter()
        .map(|(_, row)| row)
        .filter(|(_, _, _, access)| access != "none")
        .collect();
    if rows.is_empty() {
        return Ok(None);
    }
    let format_acc = |label: &str, phone: Option<&str>, id: &str| match (label.trim(), phone.map(str::trim).filter(|s| !s.is_empty())) {
        ("", Some(p)) => p.to_owned(),
        ("", None) => id.to_owned(),
        (l, Some(p)) => format!("{l} ({p})"),
        (l, None) => l.to_owned(),
    };
    let mut read_accounts = Vec::new();
    let mut direct_send_accounts = Vec::new();
    let mut draft_only_accounts = Vec::new();
    for (label, phone, id, access) in &rows {
        let name = format_acc(label, phone.as_deref(), id);
        if access_allows_read(access) {
            read_accounts.push(name.clone());
        }
        if access_allows_direct_send(access) {
            direct_send_accounts.push(name);
        } else if access_allows_draft(access) {
            draft_only_accounts.push(name);
        }
    }
    if read_accounts.is_empty() && direct_send_accounts.is_empty() && draft_only_accounts.is_empty() {
        return Ok(None);
    }
    let mut parts = Vec::new();
    if !read_accounts.is_empty() {
        parts.push(format!(
            "read/search ({}) via `whatsapp_chats`/`whatsapp_search`/`whatsapp_read`",
            read_accounts.join(", ")
        ));
    }
    if !direct_send_accounts.is_empty() {
        parts.push(format!(
            "send directly ({}) via `whatsapp_send` or `{cmd} whatsapp send` (no approval card required)",
            direct_send_accounts.join(", ")
        ));
    }
    if !draft_only_accounts.is_empty() {
        parts.push(format!(
            "draft for human approval ({}) via `whatsapp_draft`",
            draft_only_accounts.join(", ")
        ));
    }
    let mut hint = format!("- WhatsApp: {}.", parts.join("; "));
    if read_accounts.is_empty() {
        hint.push_str(" You cannot read or search WhatsApp chats.");
    } else {
        hint.push_str(" Images, voice notes and files in messages have a local `media_path`; `whatsapp_media` downloads one that is missing.");
    }
    if !direct_send_accounts.is_empty() || !draft_only_accounts.is_empty() {
        hint.push_str(" To attach a file, pass `file_path`.");
    }
    if direct_send_accounts.is_empty() && draft_only_accounts.is_empty() {
        hint.push_str(" You cannot draft or send WhatsApp messages.");
    } else if direct_send_accounts.is_empty() {
        hint.push_str(" Direct autonomous send is disabled; messages require human click approval via `whatsapp_draft`.");
    }
    Ok(Some(hint))
}

/// Lists all connected WhatsApp accounts and their per-bot grants (optionally filtered to one bot name).
pub(crate) fn list_rights(
    db: &Connection,
    bot_filter: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT id, label, phone_number, jid, status, enabled, ingest_groups, self_chat_drafts
         FROM whatsapp_accounts
         ORDER BY created_ms ASC, id ASC",
    )?;
    let accounts: Vec<(String, String, Option<String>, Option<String>, String, bool, bool, bool)> =
        stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get::<_, i64>(5)? != 0,
                row.get::<_, i64>(6)? != 0,
                row.get::<_, i64>(7)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut grant_stmt = db.prepare(
        "SELECT bot_name, access, allow_groups FROM whatsapp_bot_grants
         WHERE account_id = ?1
         ORDER BY lower(bot_name) ASC",
    )?;
    let mut out = Vec::with_capacity(accounts.len());
    for (id, label, phone_number, jid, status, enabled, ingest_groups, self_chat_drafts) in accounts {
        let grants: Vec<Value> = grant_stmt
            .query_map([&id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(name, _, _)| bot_filter.is_none_or(|wanted| name.eq_ignore_ascii_case(wanted)))
            .map(|(bot_name, access, allow_groups)| {
                json!({
                    "bot_name": bot_name,
                    "access": access,
                    "allow_groups": allow_groups,
                })
            })
            .collect();
        out.push(json!({
            "id": id,
            "label": label,
            "phone_number": phone_number,
            "jid": jid,
            "status": status,
            "enabled": enabled,
            "ingest_groups": ingest_groups,
            "self_chat_drafts": self_chat_drafts,
            "grants": grants,
        }));
    }
    Ok(out)
}

/// Sets or revokes (`"none"`) a bot's WhatsApp grant on the target account(s) inside an open transaction.
pub(crate) fn set_bot_grant(
    db: &Connection,
    bot_name: &str,
    access: &str,
    account: Option<&str>,
    allow_groups: Option<bool>,
    now_ms: i64,
) -> rusqlite::Result<Result<Vec<Value>, String>> {
    let canonical_bot = bot_name.trim();
    if canonical_bot.is_empty()
        || canonical_bot.chars().count() > 80
        || canonical_bot.chars().any(char::is_control)
    {
        return Ok(Err("bot_name must be 1 to 80 plain characters.".into()));
    }
    let level = match validate_access(access) {
        Ok(v) => v,
        Err(err) => return Ok(Err(err)),
    };
    let mut stmt = db.prepare(
        "SELECT id, label, phone_number, jid, status, enabled
         FROM whatsapp_accounts
         ORDER BY created_ms ASC, id ASC",
    )?;
    let accounts: Vec<(String, String, Option<String>, Option<String>, String, bool)> = stmt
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
    if accounts.is_empty() {
        return Ok(Err("No WhatsApp accounts are connected.".into()));
    }
    let targets: Vec<(String, String, Option<String>, Option<String>, String, bool)> =
        match account.map(str::trim).filter(|s| !s.is_empty()) {
            None => {
                if accounts.len() == 1 {
                    accounts
                } else {
                    let labels: Vec<String> = accounts
                        .iter()
                        .map(|(id, label, phone, _, _, _)| {
                            phone
                                .as_deref()
                                .map(|p| format!("{id} ({label}, {p})"))
                                .unwrap_or_else(|| format!("{id} ({label})"))
                        })
                        .collect();
                    return Ok(Err(format!(
                        "Multiple WhatsApp accounts are connected ({}). Specify --account ID_OR_PHONE_OR_LABEL or --account all.",
                        labels.join(", ")
                    )));
                }
            }
            Some(req) if req.eq_ignore_ascii_case("all") => accounts,
            Some(req) => {
                let norm_phone = |s: &str| {
                    s.chars()
                        .filter(|c| !c.is_whitespace() && *c != '+')
                        .collect::<String>()
                };
                let req_phone = norm_phone(req);
                let matched: Vec<_> = accounts
                    .into_iter()
                    .filter(|(id, label, phone, jid, _, _)| {
                        id == req
                            || label.eq_ignore_ascii_case(req)
                            || jid.as_deref().is_some_and(|j| j.eq_ignore_ascii_case(req))
                            || phone.as_deref().is_some_and(|p| {
                                p.eq_ignore_ascii_case(req)
                                    || (!req_phone.is_empty() && norm_phone(p) == req_phone)
                            })
                    })
                    .collect();
                if matched.is_empty() {
                    return Ok(Err(format!("No WhatsApp account matches \"{req}\".")));
                }
                if matched.len() > 1 {
                    return Ok(Err(format!(
                        "Multiple WhatsApp accounts match \"{req}\". Use an exact account id."
                    )));
                }
                matched
            }
        };

    // Validate pairing before any mutation so partial writes never occur.
    if level != "none" {
        for (_, label, _, jid, status, enabled) in &targets {
            if jid.is_none() || status != "connected" || !enabled {
                return Ok(Err(format!(
                    "Pair and connect WhatsApp account \"{label}\" before granting access."
                )));
            }
        }
    }

    let mut updated = Vec::with_capacity(targets.len());
    for (account_id, label, phone_number, _, _, _) in targets {
        let existing: Option<(String, bool)> = db
            .query_row(
                "SELECT access, allow_groups FROM whatsapp_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)
                 ORDER BY updated_ms DESC LIMIT 1",
                params![account_id, canonical_bot],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .optional()?;
        let (previous, prev_groups) = existing.unwrap_or_else(|| ("none".into(), false));
        let next_groups = if level == "none" {
            false
        } else {
            allow_groups.unwrap_or(prev_groups)
        };
        if level == "none" {
            db.execute(
                "DELETE FROM whatsapp_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2)",
                params![account_id, canonical_bot],
            )?;
        } else {
            db.execute(
                "DELETE FROM whatsapp_bot_grants
                 WHERE account_id = ?1 AND lower(bot_name) = lower(?2) AND bot_name != ?2",
                params![account_id, canonical_bot],
            )?;
            db.execute(
                "INSERT INTO whatsapp_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(account_id, bot_name) DO UPDATE SET
                   access = excluded.access,
                   allow_groups = excluded.allow_groups,
                   updated_ms = excluded.updated_ms",
                params![
                    account_id,
                    canonical_bot,
                    level,
                    if next_groups { 1 } else { 0 },
                    now_ms
                ],
            )?;
        }
        db.execute(
            "UPDATE whatsapp_accounts SET updated_ms = ?2 WHERE id = ?1",
            params![account_id, now_ms],
        )?;
        updated.push(json!({
            "account_id": account_id,
            "label": label,
            "phone_number": phone_number,
            "previous": previous,
            "access": level,
            "allow_groups": next_groups,
        }));
    }
    Ok(Ok(updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        triggers::CreateTrigger,
        whatsapp_bridge::{QR_TTL_MS, WorkerCommand, WorkerEvent, mock::MockTransportFactory},
    };
    use std::time::Duration;
    use tempfile::TempDir;

    fn test_history() -> (TempDir, History) {
        let dir = TempDir::new().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        (dir, history)
    }

    fn make_bot(name: &str) -> bots::Bot {
        bots::Bot {
            id: format!("{}-id", name.to_ascii_lowercase()),
            name: name.to_owned(),
            agent_name: name.to_owned(),
            main: name == "Jarvis",
            template: "claude".into(),
            model: String::new(),
            instructions: String::new(),
            projects: Vec::new(),
            may_message: true,
            takes_messages: true,
            takes_initiative: true,
            sleeping: false,
            notifications: true,
            fallback: false,
            noted_launch: None,
            read_through: 0,
            created_ms: 1000,
            updated_ms: 1000,
            revision: 1,
        }
    }

    fn insert_bot_row(db: &Connection, bot: &bots::Bot) {
        db.execute(
            "INSERT INTO bots(id, name, agent_name, main, template, instructions, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, '', 1000, 1000)",
            params![bot.id, bot.name, bot.agent_name, if bot.main { 1 } else { 0 }, bot.template],
        )
        .unwrap();
    }

    fn insert_account(db: &Connection, id: &str, ingest_groups: bool, self_chat_drafts: bool) {
        db.execute(
            "INSERT INTO whatsapp_accounts
                (id, label, status, enabled, ingest_groups, self_chat_drafts, created_ms, updated_ms)
             VALUES (?1, 'Personal', 'disconnected', 1, ?2, ?3, 1000, 1000)",
            params![
                id,
                if ingest_groups { 1 } else { 0 },
                if self_chat_drafts { 1 } else { 0 },
            ],
        )
        .unwrap();
    }

    fn set_grant(db: &Connection, account_id: &str, bot_name: &str, access: &str, allow_groups: bool) {
        db.execute(
            "INSERT INTO whatsapp_bot_grants (account_id, bot_name, access, allow_groups, updated_ms)
             VALUES (?1, ?2, ?3, ?4, 1000)
             ON CONFLICT(account_id, bot_name) DO UPDATE SET
               access = excluded.access, allow_groups = excluded.allow_groups",
            params![account_id, bot_name, access, if allow_groups { 1 } else { 0 }],
        )
        .unwrap();
    }

    #[test]
    fn a_bots_own_number_is_never_replaced_by_another_account() {
        use RequiredCapability::{DirectSend, Draft, Read};
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        let bot = make_bot("Leon");
        insert_bot_row(&db, &bot);
        for id in ["konrad", "own"] {
            insert_account(&db, id, true, true);
            set_grant(&db, id, "Leon", "read_send", false);
        }
        db.execute_batch(
            "UPDATE whatsapp_accounts SET status='connected', jid=id||'@s.whatsapp.net';
             UPDATE whatsapp_accounts SET purpose='bot', owner_bot_id='leon-id' WHERE id='own';",
        )
        .unwrap();
        assert_eq!(resolve_bot_grant(&db, &bot, None, DirectSend).unwrap().account_id, "own");
        for status in ["disconnected", "reconnecting", "pairing", RELINK_REQUIRED] {
            db.execute("UPDATE whatsapp_accounts SET status=?1 WHERE id='own'", [status]).unwrap();
            for capability in [Draft, DirectSend] {
                let error = resolve_bot_grant(&db, &bot, None, capability).unwrap_err();
                assert!(error.contains("own") && error.contains("No other account was used"), "{error}");
            }
        }
        assert!(resolve_bot_grant(&db, &bot, None, Read).unwrap_err().contains("link it again"));
        // Another account only by name.
        assert_eq!(resolve_bot_grant(&db, &bot, Some("konrad"), DirectSend).unwrap().account_id, "konrad");
        // Without its grant the own number still does not give way to the other account.
        db.execute("DELETE FROM whatsapp_bot_grants WHERE account_id='own'", []).unwrap();
        assert!(resolve_bot_grant(&db, &bot, None, DirectSend).is_err());
    }

    #[test]
    fn migration_creates_whatsapp_tables_and_fts5() {
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        for table in [
            "whatsapp_accounts",
            "whatsapp_chats",
            "whatsapp_messages",
            "whatsapp_messages_fts",
            "whatsapp_bot_grants",
            "whatsapp_outbound_drafts",
            "whatsapp_message_media",
        ] {
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "expected table {table} to exist");
        }
        let version: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, crate::history::latest_version());
        assert!(version >= 136);
        // Re-running migration SQL is idempotent.
        let sql = include_str!("migrate-whatsapp-integration.sql");
        db.execute_batch(sql).unwrap();
    }

    #[tokio::test]
    async fn full_lifecycle_qr_connect_ingest_search_draft_approve_send_disconnect() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory.clone());
        let account_id = "acct-main";
        let jarvis = make_bot("Jarvis");

        {
            let db = history.db().unwrap();
            insert_bot_row(&db, &jarvis);
            insert_account(&db, account_id, true, true);
            db.execute("UPDATE whatsapp_accounts SET jid='15550001111@s.whatsapp.net'", []).unwrap();
            set_grant(&db, account_id, "Jarvis", "read_draft", false);
        }

        // 1. Connect -> spawns mock session
        bridge.connect(account_id).unwrap();
        for _ in 0..40 {
            if factory.wait_for_session(account_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(factory.wait_for_session(account_id));

        // 2. QR emitted -> live status is pairing and QR is cached with expiry
        let t0 = now();
        factory.emit(
            account_id,
            WorkerEvent::Qr {
                qr: "2@TEST_QR_PAYLOAD_12345".into(),
            },
        );
        for _ in 0..40 {
            if bridge.current_qr(account_id, t0).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let qr = bridge.current_qr(account_id, t0).expect("QR should be cached");
        assert_eq!(qr.qr, "2@TEST_QR_PAYLOAD_12345");
        assert!(qr.expires_ms >= t0 + QR_TTL_MS - 5_000);
        // After expiry timestamp, QR is cleared automatically.
        assert!(bridge.current_qr(account_id, qr.expires_ms + 1).is_none());

        // 3. Connected -> clears QR, stores JID + phone
        factory.emit(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15550001111:2@s.whatsapp.net".into()),
                phone: Some("+15550001111".into()),
                error: None,
            },
        );
        for _ in 0..40 {
            if bridge
                .live_state(account_id)
                .is_some_and(|s| s.status == "connected")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let state = bridge.live_state(account_id).unwrap();
        assert_eq!(state.status, "connected");
        assert_eq!(state.phone.as_deref(), Some("+15550001111"));
        assert!(state.qr.is_none());

        // 4. Ingest DM + Group messages
        factory.emit(
            account_id,
            WorkerEvent::Message {
                id: "msg-dm-1".into(),
                chat_jid: "15559998888@s.whatsapp.net".into(),
                chat_name: Some("Alice".into()),
                is_group: false,
                sender_jid: "15559998888@s.whatsapp.net".into(),
                sender_name: "Alice".into(),
                from_me: false,
                body: "Can we review the quarterly invoice tomorrow?".into(),
                media_type: None,
                timestamp_ms: 2_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
        );
        factory.emit(
            account_id,
            WorkerEvent::Message {
                id: "msg-grp-1".into(),
                chat_jid: "12036300001@g.us".into(),
                chat_name: Some("Family Group".into()),
                is_group: true,
                sender_jid: "15557776666@s.whatsapp.net".into(),
                sender_name: "Bob".into(),
                from_me: false,
                body: "Quarterly invoice discussion in family group".into(),
                media_type: None,
                timestamp_ms: 2_500,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
        );
        for _ in 0..40 {
            let count: i64 = history
                .db()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM whatsapp_messages", [], |r| r.get(0))
                .unwrap();
            if count == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 5. Bot lists chats & searches via FTS5 (allow_groups=false must hide the group!)
        let chats_json: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &jarvis,
                Command::Chats {
                    account_id: None,
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(chats_json["chats"].as_array().unwrap().len(), 1);
        assert_eq!(chats_json["chats"][0]["jid"], "15559998888@s.whatsapp.net");

        let search_json: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &jarvis,
                Command::Search {
                    account_id: None,
                    query: "quarterly invoice".into(),
                    chat_jid: None,
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let hits = search_json["matches"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "group message must be excluded when allow_groups=0");
        assert_eq!(hits[0]["id"], "msg-dm-1");

        // 6. Bot creates an immutable outbound draft (must NOT dispatch to Alice yet!)
        let draft_res: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &jarvis,
                Command::Draft {
                    account_id: None,
                    chat_jid: "15559998888@s.whatsapp.net".into(),
                    recipient_name: Some("Misleading".into()),
                    body: "Yes, let's review at 10am tomorrow.".into(),
                    reply_to: None,
                    mode: None,
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let draft_id = draft_res["draft_id"].as_str().unwrap().to_owned();
        assert_eq!(draft_res["status"], "pending");
        assert!(draft_res["card_id"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(draft_res["recipient_name"], "Alice");
        assert_eq!(draft_res["chat_jid"], "15559998888@s.whatsapp.net");

        // 7. Operator approves -> mock worker receives exact immutable Send command -> replies with receipt
        let factory_reply = factory.clone();
        let responder = tokio::spawn(async move {
            let cmd = factory_reply
                .next_command(account_id)
                .await
                .expect("expected Send command");
            match cmd {
                WorkerCommand::Send {
                    owner_jid: _,
                    req_id,
                    chat_jid,
                    body,
                    reply_to,
                    ..
                } => {
                    assert_eq!(chat_jid, "15559998888@s.whatsapp.net");
                    assert_eq!(body, "Yes, let's review at 10am tomorrow.");
                    assert_eq!(reply_to, None);
                    factory_reply.emit(
                        account_id,
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.receipt.999".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected command: {other:?}"),
            }
        });

        let approved = approve_draft(&history, &bridge, &draft_id).await.unwrap();
        responder.await.unwrap();
        assert_eq!(approved.status, "sent");
        assert_eq!(approved.provider_msg_id.as_deref(), Some("wamid.receipt.999"));
        assert_eq!(approved.decided_by.as_deref(), Some("operator"));
        assert!(approved.sent_ms.is_some());

        // Re-approving the same draft must be rejected with 409 Conflict.
        let dup = approve_draft(&history, &bridge, &draft_id).await.unwrap_err();
        assert_eq!(dup.0, StatusCode::CONFLICT);

        assert_eq!(reject_draft(&history, &draft_id, None, false).unwrap_err().0, StatusCode::CONFLICT);

        // A second client can dismiss while the worker is still sending.
        history.db().unwrap().execute(
            "INSERT INTO whatsapp_outbound_drafts(id,account_id,bot_name,chat_jid,body,created_ms,updated_ms)
             VALUES ('late',?1,'Jarvis','123@s.whatsapp.net','hello-late',1,1)", [account_id],
        ).unwrap();
        let reply = async {
            let Some(WorkerCommand::Send { req_id, .. }) = factory.next_command(account_id).await else {
                panic!("expected send");
            };
            let workspace = crate::steer_turn_tests::test_workspace(_dir.path().join("socket"), history.clone());
            let reject = reject_draft_http(State(workspace.clone()), Path("late".into()), None).await;
            assert_eq!(reject.status(), StatusCode::CONFLICT);
            let dismiss = serde_json::from_value(json!({"dismiss_approved": true})).unwrap();
            let response = reject_draft_http(State(workspace), Path("late".into()), Some(Json(dismiss))).await;
            assert_eq!(response.status(), StatusCode::OK);
            factory.emit(account_id, WorkerEvent::SendResult {
                req_id, ok: true, msg_id: Some("late-receipt".into()), error: None,
            });
        };
        let (result, ()) = tokio::join!(approve_draft(&history, &bridge, "late"), reply);
        assert_eq!(result.unwrap().provider_msg_id.as_deref(), Some("late-receipt"));

        // The worker may confirm delivery after the claim even when SQLite
        // rejects the final update. A missing provider id is also inconclusive.
        history.db().unwrap().execute_batch(
            "CREATE TRIGGER block_receipt BEFORE UPDATE ON whatsapp_outbound_drafts
             WHEN NEW.status='sent' BEGIN SELECT RAISE(ABORT, 'blocked'); END;"
        ).unwrap();
        for (id, body, receipt, expected) in [
            ("blocked", "hello-blocked", Some("receipt"), StatusCode::INTERNAL_SERVER_ERROR),
            ("unknown", "hello-unknown", None, StatusCode::BAD_GATEWAY),
        ] {
            history.db().unwrap().execute(
                "INSERT INTO whatsapp_outbound_drafts(id,account_id,bot_name,chat_jid,body,created_ms,updated_ms)
                 VALUES (?1,?2,'Jarvis','123@s.whatsapp.net',?3,1,1)", params![id, account_id, body],
            ).unwrap();
            let reply = async {
                let Some(WorkerCommand::Send { req_id, .. }) = factory.next_command(account_id).await else {
                    panic!("expected send");
                };
                factory.emit(account_id, WorkerEvent::SendResult {
                    req_id, ok: true, msg_id: receipt.map(str::to_owned), error: None,
                });
            };
            let (result, ()) = tokio::join!(approve_draft(&history, &bridge, id), reply);
            assert_eq!(result.unwrap_err().0, expected);
            let summary = account_summary(&history.db().unwrap(), &bridge, account_id, now()).unwrap().unwrap();
            assert!(summary.pending_drafts.iter().any(|d| d.id == id && d.status == "approved" && d.error.is_some()));
            assert_eq!(approve_draft(&history, &bridge, id).await.unwrap_err().0, StatusCode::CONFLICT);
            let dismissed = reject_draft(&history, id, None, true).unwrap();
            assert_eq!(dismissed.status, "rejected");
            assert!(dismissed.error.as_deref().unwrap().contains("unconfirmed"));
            let summary = account_summary(&history.db().unwrap(), &bridge, account_id, now()).unwrap().unwrap();
            assert!(!summary.pending_drafts.iter().any(|d| d.id == id));
            assert_eq!(reject_draft(&history, id, None, false).unwrap_err().0, StatusCode::CONFLICT);
            assert_eq!(approve_draft(&history, &bridge, id).await.unwrap_err().0, StatusCode::CONFLICT);
        }

        // 8. Disconnect -> status becomes disconnected
        bridge.disconnect(account_id).unwrap();
        assert_eq!(bridge.live_state(account_id).unwrap().status, "disconnected");
    }

    #[tokio::test]
    async fn strict_per_bot_grants_and_group_filtering_and_self_chat_drafts() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory.clone());
        let account_id = "acct-grants";
        let none_bot = make_bot("NoneBot");
        let reader_bot = make_bot("ReaderBot");
        let drafter_bot = make_bot("DrafterBot");

        {
            let db = history.db().unwrap();
            for b in [&none_bot, &reader_bot, &drafter_bot] {
                insert_bot_row(&db, b);
            }
            insert_account(&db, account_id, true, true);
            db.execute("UPDATE whatsapp_accounts SET jid='15551112222@s.whatsapp.net'", []).unwrap();
            set_grant(&db, account_id, "NoneBot", "none", false);
            set_grant(&db, account_id, "ReaderBot", "read", false);
            set_grant(&db, account_id, "DrafterBot", "read_draft", true);
        }

        bridge.connect(account_id).unwrap();
        for _ in 0..40 {
            if factory.wait_for_session(account_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bridge.handle_event(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15551112222:7@s.whatsapp.net".into()),
                phone: Some("+15551112222".into()),
                error: None,
            },
            1000,
        );
        bridge.handle_event(
            account_id,
            WorkerEvent::Message {
                id: "m-grp".into(),
                chat_jid: "99999@g.us".into(),
                chat_name: Some("Ops Group".into()),
                is_group: true,
                sender_jid: "15553334444@s.whatsapp.net".into(),
                sender_name: "Ops".into(),
                from_me: false,
                body: "Deploy finished cleanly".into(),
                media_type: None,
                timestamp_ms: 5_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            5_000,
        );

        // NoneBot cannot read chats.
        let err = execute_bot_command(
            &history,
            &bridge,
            &none_bot,
            Command::Chats {
                account_id: Some(account_id.into()),
                limit: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("Permission denied"), "{err}");

        // ReaderBot cannot read group chat (allow_groups=0) and cannot create drafts.
        let err = execute_bot_command(
            &history,
            &bridge,
            &reader_bot,
            Command::Read {
                account_id: Some(account_id.into()),
                chat_jid: "99999@g.us".into(),
                limit: Some(10),
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("group chat access is disabled"), "{err}");

        let err = execute_bot_command(
            &history,
            &bridge,
            &reader_bot,
            Command::Draft {
                account_id: Some(account_id.into()),
                chat_jid: "15553334444@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Hi".into(),
                reply_to: None,
                mode: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("requires 'read_draft'"), "{err}");

        // DrafterBot (read_draft + allow_groups=1) can read the group chat.
        let read_json: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &drafter_bot,
                Command::Read {
                    account_id: Some(account_id.into()),
                    chat_jid: "99999@g.us".into(),
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_json["messages"].as_array().unwrap().len(), 1);

        // Self-chat draft mode sends ONLY to the owner's normalized self-JID, NEVER to the target recipient!
        let factory_reply = factory.clone();
        let responder = tokio::spawn(async move {
            let cmd = factory_reply
                .next_command(account_id)
                .await
                .expect("expected self-chat Send command");
            match cmd {
                WorkerCommand::Send {
                    owner_jid: _,
                    req_id,
                    chat_jid,
                    body,
                    reply_to,
                    ..
                } => {
                    assert_eq!(chat_jid, "15551112222@s.whatsapp.net", "must deliver ONLY to owner self-chat");
                    assert!(body.contains("SwarmHub Draft #"));
                    assert!(body.contains("Thanks for the deploy update!"));
                    assert_eq!(reply_to, None);
                    factory_reply.emit(
                        account_id,
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.self.1".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected command: {other:?}"),
            }
        });

        let draft_out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &drafter_bot,
                Command::Draft {
                    account_id: Some(account_id.into()),
                    chat_jid: "99999@g.us".into(),
                    recipient_name: Some("Ops Group".into()),
                    body: "Thanks for the deploy update!".into(),
                    reply_to: None,
                    mode: Some("self_chat".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        responder.await.unwrap();
        assert_eq!(draft_out["status"], "pending");
        assert_eq!(draft_out["self_chat_msg_id"], "wamid.self.1");

        // Operator rejects the draft.
        let rejected = reject_draft(
            &history,
            draft_out["draft_id"].as_str().unwrap(),
            Some("No need to reply"),
            false,
        )
        .unwrap();
        assert_eq!(rejected.status, "rejected");
        assert_eq!(rejected.error.as_deref(), Some("No need to reply"));

        // Verify bot Command serde rejects any hypothetical approve/send attempt.
        let bad: Result<Command, _> =
            serde_json::from_value(json!({"tool": "approve", "draft_id": "abc"}));
        assert!(bad.is_err(), "bots must never have an approve tool");
    }

    #[test]
    fn ingest_groups_toggle_drops_group_messages_and_forwards_triggers_with_quiet_true() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory);
        let account_id = "acct-trig";
        let jarvis = make_bot("Jarvis");

        let trigger_id = {
            let db = history.db().unwrap();
            insert_bot_row(&db, &jarvis);
            insert_account(&db, account_id, false, true); // ingest_groups = false
            db.execute("UPDATE whatsapp_accounts SET jid='1555@s.whatsapp.net'", []).unwrap();
            set_grant(&db, account_id, "Jarvis", "read", false);
            let (trigger, _) = crate::triggers::create(
                &db,
                &CreateTrigger {
                    name: "WhatsApp Inbox".into(),
                    owner_bot: "Jarvis".into(),
                    source_kind: "webhook".into(),
                    config_json: json!({ "accept_sources": ["whatsapp"] }).to_string(),
                    remediation_scope: Some("investigate_only".into()),
                    poll_interval_secs: None,
                    cooldown_secs: Some(60),
                    max_consecutive_failures: None,
                    daily_action_cap: None,
                    webhook_secret: None,
                },
                1000,
            )
            .unwrap()
            .unwrap();
            trigger.id
        };

        bridge.handle_event(account_id, WorkerEvent::Status {
            status: "connected".into(), jid: Some("1555@s.whatsapp.net".into()),
            phone: None, error: None,
        }, 1000);

        // Group message is skipped when ingest_groups=0.
        bridge.handle_event(
            account_id,
            WorkerEvent::Message {
                id: "grp-ignored".into(),
                chat_jid: "12036399@g.us".into(),
                chat_name: Some("Random Group".into()),
                is_group: true,
                sender_jid: "1555@s.whatsapp.net".into(),
                sender_name: "Someone".into(),
                from_me: false,
                body: "Hello group".into(),
                media_type: None,
                timestamp_ms: 2000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            2000,
        );
        let msg_count: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM whatsapp_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg_count, 0);

        // DM message is ingested AND forwarded into SwarmHub trigger system with quiet: true!
        bridge.handle_event(
            account_id,
            WorkerEvent::Message {
                id: "dm-trigger-1".into(),
                chat_jid: "15554443333@s.whatsapp.net".into(),
                chat_name: Some("Client".into()),
                is_group: false,
                sender_jid: "15554443333@s.whatsapp.net".into(),
                sender_name: "Client".into(),
                from_me: false,
                body: "Can you send the proposal?".into(),
                media_type: None,
                timestamp_ms: 3000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            3000,
        );
        let events = crate::triggers::events(&history.db().unwrap(), trigger_id, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["source"], "whatsapp");
        assert_eq!(events[0].payload["quiet"], true);
        assert_eq!(events[0].payload["message_id"], "dm-trigger-1");
    }

    #[test]
    fn cli_parser_supports_chats_search_read_draft() {
        let to_vec = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_cli(&to_vec(&["chats", "--limit", "10"])).unwrap(),
            Command::Chats {
                account_id: None,
                limit: Some(10),
            }
        );
        assert_eq!(
            parse_cli(&to_vec(&["search", "invoice", "q3", "--limit", "5"])).unwrap(),
            Command::Search {
                account_id: None,
                query: "invoice q3".into(),
                chat_jid: None,
                limit: Some(5),
            }
        );
        assert_eq!(
            parse_cli(&to_vec(&["read", "1555@s.whatsapp.net", "--limit", "20"])).unwrap(),
            Command::Read {
                account_id: None,
                chat_jid: "1555@s.whatsapp.net".into(),
                limit: Some(20),
            }
        );
        assert_eq!(
            parse_cli(&to_vec(&[
                "draft",
                "1555@s.whatsapp.net",
                "Hello",
                "there",
                "--reply-to",
                "3EB0ABCD1234",
                "--mode",
                "self_chat"
            ]))
            .unwrap(),
            Command::Draft {
                account_id: None,
                chat_jid: "1555@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Hello there".into(),
                reply_to: Some("3EB0ABCD1234".into()),
                mode: Some("self_chat".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            }
        );
        assert_eq!(
            parse_cli(&to_vec(&[
                "draft",
                "120363000000000001@g.us",
                "Order",
                "ready",
                "--mode",
                "auto"
            ]))
            .unwrap(),
            Command::Draft {
                account_id: None,
                chat_jid: "120363000000000001@g.us".into(),
                recipient_name: None,
                body: "Order ready".into(),
                reply_to: None,
                mode: Some("auto".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            }
        );
        assert!(parse_cli(&to_vec(&["approve", "draft-1"])).is_err());
    }

    #[tokio::test]
    async fn logged_out_event_clears_sqlite_jid_phone_and_auth_dir() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory);
        let account_id = "acct-unlink";

        {
            let db = history.db().unwrap();
            insert_account(&db, account_id, true, true);
        }

        let auth_dir = bridge.auth_dir(account_id);
        std::fs::create_dir_all(&auth_dir).unwrap();
        let creds_path = auth_dir.join("creds.json");
        std::fs::write(&creds_path, b"{\"me\":\"15551234567@s.whatsapp.net\"}").unwrap();
        assert!(creds_path.exists());

        bridge.handle_event(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15551234567@s.whatsapp.net".into()),
                phone: Some("+15551234567".into()),
                error: None,
            },
            1000,
        );
        {
            let db = history.db().unwrap();
            let (status, jid, phone): (String, Option<String>, Option<String>) = db
                .query_row(
                    "SELECT status, jid, phone_number FROM whatsapp_accounts WHERE id = ?1",
                    params![account_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(status, "connected");
            assert_eq!(jid.as_deref(), Some("15551234567@s.whatsapp.net"));
            assert_eq!(phone.as_deref(), Some("+15551234567"));
            seed_private_data(&db, account_id);
        }

        let logout = || WorkerEvent::Status {
            status: "logged_out".into(),
            jid: None,
            phone: None,
            error: Some("Device was unlinked from WhatsApp.".into()),
        };
        history.db().unwrap().execute_batch(
            "CREATE TRIGGER block_logout BEFORE UPDATE ON whatsapp_accounts
             WHEN NEW.status='logged_out' BEGIN SELECT RAISE(ABORT, 'blocked'); END;"
        ).unwrap();
        bridge.handle_event(account_id, logout(), 1500);
        let live = bridge.live_state(account_id).unwrap();
        assert_eq!(live.status, "disconnected");
        assert_eq!(live.jid.as_deref(), Some("15551234567@s.whatsapp.net"));
        assert_eq!(live.phone.as_deref(), Some("+15551234567"));
        assert!(creds_path.exists());
        assert_private_rows(&history.db().unwrap(), 1);

        history.db().unwrap().execute_batch("DROP TRIGGER block_logout").unwrap();
        bridge.handle_event(account_id, logout(), 2000);

        assert!(bridge.live_state(account_id).is_none());
        assert!(!auth_dir.exists());
        assert!(!bridge.account_dir(account_id).exists());
        assert_account_removed(&history.db().unwrap(), account_id);
        assert_private_rows(&history.db().unwrap(), 0);
    }

    #[tokio::test]
    async fn availability_async_runs_off_worker_and_caches_within_ttl() {
        use crate::whatsapp_bridge::{BridgeAvailability, SpawnError, TransportFactory, WorkerSession};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingFactory {
            calls: AtomicUsize,
        }

        impl TransportFactory for CountingFactory {
            fn availability(&self, state_dir: &std::path::Path) -> BridgeAvailability {
                self.calls.fetch_add(1, Ordering::SeqCst);
                BridgeAvailability {
                    ready: true,
                    bridge_dir: state_dir.display().to_string(),
                    hint: None,
                }
            }

            fn spawn(
                &self,
                _state_dir: &std::path::Path,
                _account_id: &str,
                _auth_dir: &std::path::Path,
                _ingest_groups: bool,
            ) -> Result<WorkerSession, SpawnError> {
                Err(SpawnError {
                    message: "not used".into(),
                    retryable: false,
                })
            }
        }

        let (_dir, history) = test_history();
        let factory = Arc::new(CountingFactory {
            calls: AtomicUsize::new(0),
        });
        let bridge = BridgeManager::with_factory(history, factory.clone());

        let first = bridge.availability_async().await;
        let second = bridge.availability_async().await;
        assert!(first.ready);
        assert_eq!(first, second);
        assert_eq!(factory.calls.load(Ordering::SeqCst), 1);
    }

    fn seed_private_data(db: &Connection, id: &str) {
        set_grant(db, id, "Jarvis", "read_draft", false);
        db.execute("INSERT INTO whatsapp_chats(account_id,jid) VALUES (?1,'123@s.whatsapp.net')", [id]).unwrap();
        db.execute("INSERT INTO whatsapp_messages(id,account_id,chat_jid,body,timestamp_ms)
                    VALUES ('m',?1,'123@s.whatsapp.net','secret',1)", [id]).unwrap();
        db.execute("INSERT INTO whatsapp_outbound_drafts(id,account_id,bot_name,chat_jid,body,created_ms,updated_ms)
                    VALUES ('d',?1,'Jarvis','123@s.whatsapp.net','secret',1,1)", [id]).unwrap();
    }

    fn assert_private_rows(db: &Connection, count: i64) {
        for table in ["whatsapp_chats", "whatsapp_messages", "whatsapp_bot_grants", "whatsapp_outbound_drafts"] {
            let actual: i64 = db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap();
            assert_eq!(actual, count, "{table}");
        }
        let matches: i64 = db.query_row(
            "SELECT count(*) FROM whatsapp_messages_fts WHERE whatsapp_messages_fts MATCH 'secret'",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(matches, count);
    }

    fn assert_retired(db: &Connection) {
        let retired: bool = db.query_row(
            "SELECT status='logged_out' AND enabled=0 AND jid IS NULL
             AND NOT EXISTS(SELECT 1 FROM whatsapp_bot_grants)
             AND EXISTS(SELECT 1 FROM whatsapp_outbound_drafts WHERE status='rejected' AND body='secret')
             AND EXISTS(SELECT 1 FROM whatsapp_chats)
             AND EXISTS(SELECT 1 FROM whatsapp_messages_fts WHERE whatsapp_messages_fts MATCH 'secret')
             FROM whatsapp_accounts", [], |r| r.get(0),
        ).unwrap();
        assert!(retired);
    }

    fn assert_account_removed(db: &Connection, id: &str) {
        let account_rows: i64 = db
            .query_row("SELECT COUNT(*) FROM whatsapp_accounts WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        assert_eq!(account_rows, 0, "whatsapp_accounts row still exists for {id}");
        for table in ["whatsapp_chats", "whatsapp_messages", "whatsapp_bot_grants", "whatsapp_outbound_drafts"] {
            let count: i64 = db
                .query_row(&format!("SELECT COUNT(*) FROM {table} WHERE account_id = ?1"), [id], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0, "{table} rows still exist for {id}");
        }
    }

    fn connected(jid: &str) -> WorkerEvent {
        WorkerEvent::Status {
            status: "connected".into(), jid: Some(jid.into()), phone: None, error: None,
        }
    }

    #[tokio::test]
    async fn ambiguous_or_changed_owner_cannot_inherit_history_grants_or_drafts() {
        for original in [None, Some("111:1@s.whatsapp.net")] {
            let (_dir, history) = test_history();
            let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
            let id = "acct";
            insert_account(&history.db().unwrap(), id, true, true);
            if let Some(owner) = original {
                bridge.handle_event(id, connected(owner), now());
            }
            seed_private_data(&history.db().unwrap(), id);
            for wrong in ["222:3@s.whatsapp.net", "111::2@s.whatsapp.net", "111@g.us", ""] {
                bridge.handle_event(id, connected(wrong), now());
                assert_eq!(bridge.live_state(id).unwrap().status, "disconnected");
                assert_private_rows(&history.db().unwrap(), 1);
                assert!(resolve_bot_grant(&history.db().unwrap(), &make_bot("Jarvis"), Some(id), RequiredCapability::Read).is_err());
                assert!(approve_draft(&history, &bridge, "d").await.is_err());
            }
            if original.is_some() {
                bridge.disconnect(id).unwrap();
                assert_private_rows(&history.db().unwrap(), 1);
                bridge.connect(id).unwrap();
                bridge.handle_event(id, connected("111:2@s.whatsapp.net"), now());
                assert!(resolve_bot_grant(&history.db().unwrap(), &make_bot("Jarvis"), Some(id), RequiredCapability::Draft).is_ok());
                assert_private_rows(&history.db().unwrap(), 1);
            }
        }
    }

    #[tokio::test]
    async fn logout_waits_for_worker_and_reports_remote_outcome() {
        for remote_unlinked in [true, false] {
            let (_dir, history) = test_history();
            let factory = MockTransportFactory::new();
            let bridge = BridgeManager::with_factory(history.clone(), factory.clone());
            let id = "acct";
            insert_account(&history.db().unwrap(), id, true, true);
            bridge.connect(id).unwrap();
            tokio::task::yield_now().await;
            assert!(factory.wait_for_session(id));
            bridge.handle_event(id, connected("111:1@s.whatsapp.net"), now());
            let creds = bridge.auth_dir(id).join("creds.json");
            std::fs::write(&creds, b"fixture").unwrap();
            let worker = async {
                assert_eq!(factory.next_command(id).await, Some(WorkerCommand::Logout));
                assert!(creds.exists());
                assert!(bridge.connect(id).is_err());
                factory.emit(id, WorkerEvent::LogoutResult { remote_unlinked });
            };
            let (result, ()) = tokio::join!(bridge.logout(id), worker);
            assert_eq!(result.unwrap(), remote_unlinked);
            assert!(!creds.exists());
            assert!(!bridge.auth_dir(id).exists());
            assert!(bridge.live_state(id).is_none());
            let restarted = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
            assert!(account_summary(&history.db().unwrap(), &restarted, id, now()).unwrap().is_none());
            assert_account_removed(&history.db().unwrap(), id);
        }
    }

    #[tokio::test]
    async fn explicit_logout_commits_before_cleanup_and_never_resumes_failed_cleanup() {
        let (_dir, history) = test_history();
        let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        let id = "acct";
        insert_account(&history.db().unwrap(), id, true, true);
        bridge.handle_event(id, connected("111:1@s.whatsapp.net"), now());
        seed_private_data(&history.db().unwrap(), id);
        let auth = bridge.auth_dir(id);
        std::fs::create_dir_all(&auth).unwrap();
        let creds = auth.join("creds.json");
        std::fs::write(&creds, b"fixture").unwrap();
        history.db().unwrap().execute_batch(
            "CREATE TRIGGER block_logout BEFORE UPDATE ON whatsapp_accounts
             WHEN NEW.status='logged_out' BEGIN SELECT RAISE(ABORT, 'blocked'); END;"
        ).unwrap();
        assert!(bridge.logout(id).await.is_err());
        assert_eq!(std::fs::read(&creds).unwrap(), b"fixture");
        assert_eq!(bridge.live_state(id).unwrap().status, "connected");
        assert_private_rows(&history.db().unwrap(), 1);
        assert!(resolve_bot_grant(&history.db().unwrap(), &make_bot("Jarvis"), Some(id), RequiredCapability::Draft).is_ok());
        history.db().unwrap().execute_batch("DROP TRIGGER block_logout").unwrap();

        // A regular file in place of a directory fails even when running as root.
        let saved = auth.with_file_name("saved");
        std::fs::rename(&auth, &saved).unwrap();
        std::fs::write(&auth, b"obstruction").unwrap();
        assert!(bridge.logout(id).await.unwrap_err().contains("cleanup failed"));
        assert_retired(&history.db().unwrap());
        assert_eq!(std::fs::read(&auth).unwrap(), b"obstruction");
        assert!(bridge.live_state(id).unwrap().last_error.is_some());
        std::fs::rename(&auth, auth.with_file_name("obstruction")).unwrap();
        std::fs::rename(&saved, &auth).unwrap();
        let restarted = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        restarted.start_enabled_accounts();
        assert!(restarted.live_state(id).is_none());
        assert!(restarted.connect(id).is_err());
        assert!(restarted.disconnect(id).is_err());
        assert!(approve_draft(&history, &restarted, "d").await.is_err());
        assert!(creds.exists());
        assert!(!restarted.logout(id).await.unwrap());
        assert!(!auth.exists());
        assert!(restarted.live_state(id).is_none());
        assert_account_removed(&history.db().unwrap(), id);
        assert_private_rows(&history.db().unwrap(), 0);
    }

    #[tokio::test]
    async fn bridge_prep_failure_rolls_back_only_new_accounts() {
        let (dir, history) = test_history();
        // Make `<state_dir>/whatsapp` a regular file so `ensure_private_dir(&auth_dir)` fails.
        let state_dir = history.file().parent().unwrap();
        std::fs::write(state_dir.join("whatsapp"), b"not-a-directory").unwrap();

        let workspace = Workspace {
            core: crate::core::Core(dir.path().join("core.sock")),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: crate::approvals::Desk::default(),
            drafts: crate::live_reply::Drafts::default(),
            connected_files: None,
            drive_access: crate::drive_access::Desk::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        };

        let resp = create_account_http(
            State(workspace.clone()),
            Json(CreateAccountBody {
                label: Some("FailTest".into()),
                ingest_groups: Some(true),
                self_chat_drafts: Some(true),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let db = history.db().unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM whatsapp_accounts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "orphaned pairing row should be deleted on connect failure");
        insert_account(&db, "existing", true, true);
        db.execute("UPDATE whatsapp_accounts SET enabled=0 WHERE id='existing'", []).unwrap();
        seed_private_data(&db, "existing");
        drop(db);
        let resp = connect_account_http(State(workspace), Path("existing".into())).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let db = history.db().unwrap();
        assert_private_rows(&db, 1);
        let reason: String = db.query_row(
            "SELECT last_error FROM whatsapp_accounts WHERE id='existing' AND enabled=0", [], |r| r.get(0),
        ).unwrap();
        assert!(reason.contains("auth directory"));
    }

    async fn setup_connected_fixture(
        account_id: &str,
        owner_jid: &str,
        phone: &str,
    ) -> (TempDir, History, Arc<MockTransportFactory>, Arc<BridgeManager>) {
        let (dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory.clone());
        {
            let db = history.db().unwrap();
            insert_account(&db, account_id, true, true);
        }
        bridge.connect(account_id).unwrap();
        for _ in 0..40 {
            if factory.wait_for_session(account_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(factory.wait_for_session(account_id));
        factory.emit(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some(owner_jid.into()),
                phone: Some(phone.into()),
                error: None,
            },
        );
        for _ in 0..40 {
            if bridge
                .live_state(account_id)
                .is_some_and(|s| s.status == "connected")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(bridge.live_state(account_id).unwrap().status, "connected");
        (dir, history, factory, bridge)
    }

    fn seed_bot_session(db: &Connection, bot: &mut bots::Bot, launch_key: &str) {
        bot.noted_launch = Some(launch_key.to_owned());
        insert_bot_row(db, bot);
        db.execute(
            "UPDATE bots SET noted_launch = ?2 WHERE id = ?1",
            params![bot.id, launch_key],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
             VALUES (?1, 'core-1', ?2, 1000, ?3, 'task', 'sent', 'start session', 1000, 'user')",
            params![launch_key, bot.id, bot.agent_name],
        )
        .unwrap();
    }

    fn insert_person_message(db: &Connection, bot: &bots::Bot, text: &str, at_ms: i64) -> i64 {
        db.query_row(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms, task_origin)
             VALUES ('core-1', ?1, 1000, ?2, 'task', 'sent', ?3, ?4, 'user') RETURNING id",
            params![bot.id, bot.agent_name, text, at_ms],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn run_card_life_tick(
        history: &History,
        at_ms: i64,
    ) -> (Vec<bots::card_life::CardDraftApproval>, Vec<String>) {
        let mut db = history.db().unwrap();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        let set = bots::Settings::default();
        let ctx = bots::Ctx {
            db: &tx,
            now: at_ms,
            cmd: "swarmhub-herdr",
            zone: chrono_tz::UTC,
            set: &set,
        };
        let approvals = bots::card_life::tick_with_approvals(&ctx).unwrap();
        let ready_ids = ready_approved_draft_ids(&tx).unwrap();
        tx.commit().unwrap();
        (approvals, ready_ids)
    }

    #[tokio::test]
    async fn card_click_verbatim_edited_reply_to_and_withdrawal_lifecycle() {
        let (_dir, history, factory, bridge) =
            setup_connected_fixture("acct-cards", "15550100001:1@s.whatsapp.net", "+15550100001").await;
        let mut alpha = make_bot("AlphaBot");
        {
            let db = history.db().unwrap();
            seed_bot_session(&db, &mut alpha, "launch-alpha-1");
            set_grant(&db, "acct-cards", "AlphaBot", "read_draft", true);
            db.execute(
                "INSERT INTO whatsapp_chats(account_id, jid, name, is_group)
                 VALUES ('acct-cards', '15550100002@s.whatsapp.net', 'Alex Example', 0)",
                [],
            )
            .unwrap();
        }

        // 1. Draft with --mode approval and --reply-to creates linked non-NULL card_id in bot_cards.
        let out: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                &bridge,
                &alpha,
                Some("launch-alpha-1"),
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100002@s.whatsapp.net".into(),
                    recipient_name: None,
                    body: "Order pickup confirmed for 15:00.".into(),
                    reply_to: Some("3EB0QUOTE123".into()),
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let draft_id = out["draft_id"].as_str().unwrap().to_owned();
        let card_id: i64 = out["card_id"].as_str().unwrap().parse().unwrap();
        assert_eq!(out["status"], "pending");
        assert_eq!(out["reply_to"], "3EB0QUOTE123");

        {
            let db = history.db().unwrap();
            let (db_card_id, db_reply_to, db_status): (Option<String>, Option<String>, String) = db
                .query_row(
                    "SELECT card_id, reply_to, status FROM whatsapp_outbound_drafts WHERE id = ?1",
                    [&draft_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(db_card_id.as_deref(), Some(card_id.to_string().as_str()));
            assert_eq!(db_reply_to.as_deref(), Some("3EB0QUOTE123"));
            assert_eq!(db_status, "pending");
            let (card_kind, card_state): (String, String) = db
                .query_row(
                    "SELECT kind, state FROM bot_cards WHERE id = ?1",
                    [card_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(card_kind, "draft");
            assert_eq!(card_state, "open");
        }

        // 2. Operator clicks "Send it" -> stages durable approved state in DB tx, then dispatches verbatim body + reply_to, records receipt, notifies bot!
        insert_person_message(&history.db().unwrap(), &alpha, "Send it", now() + 10);
        let (approvals, ready_ids) = run_card_life_tick(&history, now() + 20);
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0].card_id, card_id);
        assert_eq!(ready_ids, vec![draft_id.clone()]);

        let factory_reply = factory.clone();
        let responder = tokio::spawn(async move {
            match factory_reply.next_command("acct-cards").await.expect("send cmd") {
                WorkerCommand::Send {
                    req_id,
                    chat_jid,
                    body,
                    reply_to,
                    ..
                } => {
                    assert_eq!(chat_jid, "15550100002@s.whatsapp.net");
                    assert_eq!(body, "Order pickup confirmed for 15:00.");
                    assert_eq!(reply_to.as_deref(), Some("3EB0QUOTE123"));
                    factory_reply.emit(
                        "acct-cards",
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.verbatim.001".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        });
        dispatch_card_approved_drafts(&history, &bridge, ready_ids).await;
        responder.await.unwrap();

        {
            let db = history.db().unwrap();
            let (status, msg_id, decided_by, sent_ms): (String, Option<String>, Option<String>, Option<i64>) = db
                .query_row(
                    "SELECT status, provider_msg_id, decided_by, sent_ms FROM whatsapp_outbound_drafts WHERE id = ?1",
                    [&draft_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(status, "sent");
            assert_eq!(msg_id.as_deref(), Some("wamid.verbatim.001"));
            assert_eq!(decided_by.as_deref(), Some("operator"));
            assert!(sent_ms.is_some());

            let notice: String = db
                .query_row(
                    "SELECT text FROM bot_outbox WHERE bot = ?1 AND cause = 'notice' ORDER BY id DESC LIMIT 1",
                    [&alpha.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(notice.contains("wamid.verbatim.001"), "{notice}");
            assert!(notice.contains(&draft_id), "{notice}");
        }

        // 3. Edited-draft approval send: persists edited body durably in tx and sends approved edited body verbatim!
        let out2: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                &bridge,
                &alpha,
                Some("launch-alpha-1"),
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100002@s.whatsapp.net".into(),
                    recipient_name: None,
                    body: "Original draft text.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let draft_id2 = out2["draft_id"].as_str().unwrap().to_owned();
        let card_id2: i64 = out2["card_id"].as_str().unwrap().parse().unwrap();
        let orig_options: String = history
            .db()
            .unwrap()
            .query_row("SELECT options FROM bot_cards WHERE id = ?1", [card_id2], |r| r.get(0))
            .unwrap();
        let mut edited_fields: bots::card_life::DraftFields = serde_json::from_str(&orig_options).unwrap();
        edited_fields.body = "Edited by operator: pickup at 16:30 instead.".into();
        let edited_click = format!(
            "In reply to “{orig_options}”\nSend this edited draft:\n{}",
            serde_json::to_string(&edited_fields).unwrap()
        );
        insert_person_message(&history.db().unwrap(), &alpha, &edited_click, now() + 30);
        let (approvals2, ready_ids2) = run_card_life_tick(&history, now() + 40);
        assert_eq!(approvals2.len(), 1);
        assert_eq!(
            approvals2[0].edited_body.as_deref(),
            Some("Edited by operator: pickup at 16:30 instead.")
        );
        assert_eq!(ready_ids2, vec![draft_id2.clone()]);

        let factory_reply2 = factory.clone();
        let responder2 = tokio::spawn(async move {
            match factory_reply2.next_command("acct-cards").await.expect("send cmd") {
                WorkerCommand::Send {
                    req_id,
                    chat_jid,
                    body,
                    reply_to,
                    ..
                } => {
                    assert_eq!(chat_jid, "15550100002@s.whatsapp.net");
                    assert_eq!(body, "Edited by operator: pickup at 16:30 instead.");
                    assert_eq!(reply_to, None);
                    factory_reply2.emit(
                        "acct-cards",
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.edited.002".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        });
        dispatch_card_approved_drafts(&history, &bridge, ready_ids2).await;
        responder2.await.unwrap();

        let (status2, body2, msg_id2): (String, String, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT status, body, provider_msg_id FROM whatsapp_outbound_drafts WHERE id = ?1",
                [&draft_id2],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status2, "sent");
        assert_eq!(body2, "Edited by operator: pickup at 16:30 instead.");
        assert_eq!(msg_id2.as_deref(), Some("wamid.edited.002"));

        // 4. Card withdrawal marks draft cancelled and blocks any send!
        let out3: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                &bridge,
                &alpha,
                Some("launch-alpha-1"),
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100002@s.whatsapp.net".into(),
                    recipient_name: None,
                    body: "Will be withdrawn.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let draft_id3 = out3["draft_id"].as_str().unwrap().to_owned();
        let card_id3: i64 = out3["card_id"].as_str().unwrap().parse().unwrap();
        {
            let mut db = history.db().unwrap();
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            let set = bots::Settings::default();
            let ctx = bots::Ctx {
                db: &tx,
                now: now() + 50,
                cmd: "swarmhub-herdr",
                zone: chrono_tz::UTC,
                set: &set,
            };
            bots::card_life::withdraw(&ctx, &alpha, card_id3, "Resolved by phone")
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
        }
        let status3: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT status FROM whatsapp_outbound_drafts WHERE id = ?1",
                [&draft_id3],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status3, "cancelled");
        let blocked = approve_draft(&history, &bridge, &draft_id3).await.unwrap_err();
        assert_eq!(blocked.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn duplicate_guard_rate_limits_and_unauthorized_bot_denial() {
        let (_dir, history, factory, bridge) =
            setup_connected_fixture("acct-limits", "15550100001:1@s.whatsapp.net", "+15550100001").await;
        let mut relay = make_bot("RelayBot");
        let ungranted = make_bot("RandomBot");
        {
            let db = history.db().unwrap();
            seed_bot_session(&db, &mut relay, "launch-relay-1");
            insert_bot_row(&db, &ungranted);
            set_grant(&db, "acct-limits", "RelayBot", "read_draft", true);
        }

        // Unauthorized bot (missing grant) is denied.
        let unauth = execute_bot_command(
            &history,
            &bridge,
            &ungranted,
            Command::Draft {
                account_id: None,
                chat_jid: "15550100101@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Should be denied".into(),
                reply_to: None,
                mode: Some("approval".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(unauth.contains("Permission denied"), "{unauth}");

        // Invalid reply_to and unknown media fields are rejected fail-closed.
        let bad_reply = execute_bot_command(
            &history,
            &bridge,
            &relay,
            Command::Draft {
                account_id: None,
                chat_jid: "15550100101@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Hello".into(),
                reply_to: Some("bad id with spaces".into()),
                mode: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(bad_reply.contains("reply_to"), "{bad_reply}");
        assert!(serde_json::from_value::<Command>(json!({
            "tool": "draft",
            "chat_jid": "15550100101@s.whatsapp.net",
            "body": "Hello",
            "media": "/tmp/pic.png"
        }))
        .is_err());

        // Helper to spawn responder for one send.
        let send_one = |factory: Arc<MockTransportFactory>, receipt: &'static str| {
            tokio::spawn(async move {
                let Some(WorkerCommand::Send { req_id, .. }) = factory.next_command("acct-limits").await else {
                    panic!("expected send");
                };
                factory.emit(
                    "acct-limits",
                    WorkerEvent::SendResult {
                        req_id,
                        ok: true,
                        msg_id: Some(receipt.into()),
                        error: None,
                    },
                );
            })
        };

        // 1. Send message #1 to recipient A.
        let d1: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &relay,
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100101@s.whatsapp.net".into(),
                    recipient_name: None,
                    body: "Invoice is ready.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let t = send_one(factory.clone(), "wamid.1");
        approve_draft(&history, &bridge, d1["draft_id"].as_str().unwrap())
            .await
            .unwrap();
        t.await.unwrap();

        // 2. Duplicate text within 10 minutes (even with different whitespace) is blocked!
        let dup_draft: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &relay,
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100101@s.whatsapp.net".into(),
                    recipient_name: None,
                    body: "  Invoice   is\nready. ".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let dup_err = approve_draft(&history, &bridge, dup_draft["draft_id"].as_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(dup_err.0, StatusCode::CONFLICT);
        assert!(dup_err.1.contains("Duplicate"), "{}", dup_err.1);

        // 3. Per-recipient hourly limit (3/hr): sends #2 and #3 succeed, #4 is rejected with 429!
        for (idx, body, receipt) in [
            (2, "Second update to A.", "wamid.2"),
            (3, "Third update to A.", "wamid.3"),
        ] {
            let d: Value = serde_json::from_str(
                &execute_bot_command(
                    &history,
                    &bridge,
                    &relay,
                    Command::Draft {
                        account_id: None,
                        chat_jid: "15550100101@s.whatsapp.net".into(),
                        recipient_name: None,
                        body: body.into(),
                        reply_to: None,
                        mode: Some("approval".into()),
                        file_path: None,
                        filename: None,
                        as_voice_note: false,
                    },
                )
                .await
                .unwrap(),
            )
            .unwrap();
            let t = send_one(factory.clone(), receipt);
            approve_draft(&history, &bridge, d["draft_id"].as_str().unwrap())
                .await
                .unwrap_or_else(|e| panic!("send {idx} failed: {e:?}"));
            t.await.unwrap();
        }
        let fourth: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &relay,
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100101@s.whatsapp.net".into(),
                    recipient_name: None,
                    body: "Fourth update to A should hit 3/hr per-recipient cap.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let per_recip_err = approve_draft(&history, &bridge, fourth["draft_id"].as_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(per_recip_err.0, StatusCode::TOO_MANY_REQUESTS);
        assert!(per_recip_err.1.contains("per-recipient"), "{}", per_recip_err.1);

        // 4. Rolling hourly total limit (10/hr): fill remaining 7 across other recipients, then #11 hits 429!
        let ts = now();
        {
            let db = history.db().unwrap();
            for n in 4..=10 {
                db.execute(
                    "INSERT INTO whatsapp_outbound_drafts
                        (id, account_id, bot_name, chat_jid, recipient_name, body, status, provider_msg_id, decided_by, sent_ms, created_ms, updated_ms)
                     VALUES (?1, 'acct-limits', 'RelayBot', ?2, 'Other', ?3, 'sent', ?4, 'operator', ?5, ?5, ?5)",
                    params![
                        format!("seed-{n}"),
                        format!("155501001{n:02}@s.whatsapp.net"),
                        format!("Unique msg {n}"),
                        format!("wamid.seed.{n}"),
                        ts,
                    ],
                )
                .unwrap();
            }
        }
        let eleventh: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &relay,
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100199@s.whatsapp.net".into(),
                    recipient_name: None,
                    body: "Eleventh message total in an hour must be blocked.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let total_err = approve_draft(&history, &bridge, eleventh["draft_id"].as_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(total_err.0, StatusCode::TOO_MANY_REQUESTS);
        assert!(total_err.1.contains("10 messages/hour"), "{}", total_err.1);
    }

    #[tokio::test]
    async fn standing_allowlist_direct_delivery_and_negative_controls() {
        let (_dir, history, factory, bridge) =
            setup_connected_fixture("acct-policy", "15550100001:1@s.whatsapp.net", "+15550100001").await;
        let mut alpha = make_bot("AlphaBot");
        let mut beta = make_bot("BetaBot");
        let mut gamma = make_bot("GammaBot");
        {
            let db = history.db().unwrap();
            seed_bot_session(&db, &mut alpha, "launch-alpha");
            seed_bot_session(&db, &mut beta, "launch-beta");
            seed_bot_session(&db, &mut gamma, "launch-gamma");
            set_grant(&db, "acct-policy", "AlphaBot", "read_draft", true);
            set_grant(&db, "acct-policy", "BetaBot", "read_draft", true);
            set_grant(&db, "acct-policy", "GammaBot", "read_draft", true);
        }

        // Clean install (no allowlist file): --mode auto MUST fail closed; --mode approval creates card.
        let clean_auto = execute_bot_command(
            &history,
            &bridge,
            &alpha,
            Command::Draft {
                account_id: None,
                chat_jid: "120363000000000001@g.us".into(),
                recipient_name: Some("Demo Ops Group".into()),
                body: "Clean install must not auto-send.".into(),
                reply_to: None,
                mode: Some("auto".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(clean_auto.contains("not allowlisted"), "{clean_auto}");

        // Write operator standing allowlist next to workspace.sqlite3 (with surrounding whitespace on
        // policy_ref/label/allowed_bots to verify load-time normalization).
        let policy_path = history.file().with_file_name(STANDING_ALLOWLIST_FILE);
        std::fs::write(
            &policy_path,
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "entries": [
                    {
                        "chat_jid": "120363000000000001@g.us",
                        "label": "  Demo Ops Group  ",
                        "policy_ref": "  #10001  ",
                        "allowed_bots": ["RelayBot", " AlphaBot "]
                    },
                    {
                        "chat_jid": "120363000000000002@g.us",
                        "label": "Demo Feedback Group",
                        "policy_ref": "#10001",
                        "allowed_bots": ["RelayBot", "AlphaBot"]
                    },
                    {
                        "chat_jid": "100000000000001@lid",
                        "label": "Alex Example / DemoCo",
                        "policy_ref": "#10002",
                        "allowed_bots": ["RelayBot", "BetaBot"]
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        // 1. Positive: AlphaBot -> Demo Ops Group (@g.us) with --reply-to sends directly with standing-policy audit & ZERO card!
        let f1 = factory.clone();
        let responder1 = tokio::spawn(async move {
            match f1.next_command("acct-policy").await.expect("send cmd") {
                WorkerCommand::Send {
                    req_id,
                    chat_jid,
                    body,
                    reply_to,
                    ..
                } => {
                    assert_eq!(chat_jid, "120363000000000001@g.us");
                    assert_eq!(body, "Firmware v2.4 deployed to unit #7.");
                    assert_eq!(reply_to.as_deref(), Some("3EB0UNIT99"));
                    f1.emit(
                        "acct-policy",
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.standing.1".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        });
        let res: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &alpha,
                Command::Draft {
                    account_id: None,
                    chat_jid: "120363000000000001@g.us".into(),
                    recipient_name: None,
                    body: "Firmware v2.4 deployed to unit #7.".into(),
                    reply_to: Some("3EB0UNIT99".into()),
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        responder1.await.unwrap();
        assert_eq!(res["status"], "sent");
        assert_eq!(res["provider_msg_id"], "wamid.standing.1");
        assert_eq!(res["decided_by"], "standing-policy");
        assert_eq!(res["policy_ref"], "#10001");
        assert_eq!(res["recipient_name"], "Demo Ops Group");
        assert!(res["card_id"].is_null(), "standing-policy must create zero approval cards");
        assert!(res["sent_ms"].as_i64().is_some());

        {
            let db = history.db().unwrap();
            let card_count: i64 = db.query_row("SELECT COUNT(*) FROM bot_cards", [], |r| r.get(0)).unwrap();
            assert_eq!(card_count, 0, "zero approval cards should exist after standing-policy send");
            let outbox_count: i64 = db.query_row("SELECT COUNT(*) FROM bot_outbox", [], |r| r.get(0)).unwrap();
            assert_eq!(outbox_count, 0, "standing-policy must never enqueue bot outbox");
            let (decided_by, policy_ref): (Option<String>, Option<String>) = db
                .query_row(
                    "SELECT decided_by, policy_ref FROM whatsapp_outbound_drafts WHERE id = ?1",
                    [res["draft_id"].as_str().unwrap()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(decided_by.as_deref(), Some("standing-policy"));
            assert_eq!(policy_ref.as_deref(), Some("#10001"));
        }

        // 2. Duplicate guard is STILL enforced on standing-policy!
        let dup_standing = execute_bot_command(
            &history,
            &bridge,
            &alpha,
            Command::Draft {
                account_id: None,
                chat_jid: "120363000000000001@g.us".into(),
                recipient_name: None,
                body: "Firmware v2.4 deployed to unit #7.".into(),
                reply_to: None,
                mode: Some("auto".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(dup_standing.contains("Duplicate"), "{dup_standing}");

        // 3. Negative: Unlisted bot (GammaBot) targeting allowlisted JID is NOT auto-sent!
        //    In --mode auto -> rejected; in --mode approval -> falls back to pending approval card!
        let gamma_auto = execute_bot_command(
            &history,
            &bridge,
            &gamma,
            Command::Draft {
                account_id: None,
                chat_jid: "120363000000000001@g.us".into(),
                recipient_name: None,
                body: "GammaBot should not auto-send to Demo Ops Group.".into(),
                reply_to: None,
                mode: Some("auto".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(gamma_auto.contains("not allowlisted"), "{gamma_auto}");

        let gamma_approval: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &gamma,
                Command::Draft {
                    account_id: None,
                    chat_jid: "120363000000000001@g.us".into(),
                    recipient_name: None,
                    body: "GammaBot falls back to approval card.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(gamma_approval["status"], "pending");
        assert!(gamma_approval["card_id"].as_str().is_some());

        // 4. Negative: Unlisted JID for allowlisted bot (AlphaBot) falls back to approval card / fails in auto mode.
        let unlisted_auto = execute_bot_command(
            &history,
            &bridge,
            &alpha,
            Command::Draft {
                account_id: None,
                chat_jid: "15550100299@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Unlisted DM.".into(),
                reply_to: None,
                mode: Some("auto".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(unlisted_auto.contains("not allowlisted"), "{unlisted_auto}");

        let unlisted_approval: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &alpha,
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100299@s.whatsapp.net".into(),
                    recipient_name: None,
                    body: "Unlisted DM approval card.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(unlisted_approval["status"], "pending");
        assert!(unlisted_approval["card_id"].as_str().is_some());

        // 5. Positive: BetaBot -> Alex Example (@lid) ref #10002 sends directly, and 3/hr per-recipient cap applies!
        for (i, receipt) in [(1, "wamid.lid.1"), (2, "wamid.lid.2"), (3, "wamid.lid.3")] {
            let fl = factory.clone();
            let resp = tokio::spawn(async move {
                let Some(WorkerCommand::Send { req_id, chat_jid, .. }) = fl.next_command("acct-policy").await else {
                    panic!("expected send");
                };
                assert_eq!(chat_jid, "100000000000001@lid");
                fl.emit(
                    "acct-policy",
                    WorkerEvent::SendResult {
                        req_id,
                        ok: true,
                        msg_id: Some(receipt.into()),
                        error: None,
                    },
                );
            });
            let out: Value = serde_json::from_str(
                &execute_bot_command(
                    &history,
                    &bridge,
                    &beta,
                    Command::Draft {
                        account_id: None,
                        chat_jid: "100000000000001@lid".into(),
                        recipient_name: None,
                        body: format!("Alex status update #{i}"),
                        reply_to: None,
                        mode: Some("auto".into()),
                        file_path: None,
                        filename: None,
                        as_voice_note: false,
                    },
                )
                .await
                .unwrap(),
            )
            .unwrap();
            resp.await.unwrap();
            assert_eq!(out["status"], "sent");
            assert_eq!(out["decided_by"], "standing-policy");
            assert_eq!(out["policy_ref"], "#10002");
        }
        let lid_4th = execute_bot_command(
            &history,
            &bridge,
            &beta,
            Command::Draft {
                account_id: None,
                chat_jid: "100000000000001@lid".into(),
                recipient_name: None,
                body: "Fourth Alex update in an hour must be blocked.".into(),
                reply_to: None,
                mode: Some("auto".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(lid_4th.contains("per-recipient"), "{lid_4th}");

        // 6. Malformed allowlist file fails closed!
        std::fs::write(&policy_path, "{ not valid json").unwrap();
        let corrupt = execute_bot_command(
            &history,
            &bridge,
            &alpha,
            Command::Draft {
                account_id: None,
                chat_jid: "120363000000000001@g.us".into(),
                recipient_name: None,
                body: "Should fail closed on corrupt allowlist.".into(),
                reply_to: None,
                mode: Some("approval".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(corrupt.contains(STANDING_ALLOWLIST_FILE), "{corrupt}");
    }

    #[tokio::test]
    async fn card_approval_persists_durably_recovers_after_restart_and_never_retries_unconfirmed() {
        let (_dir, history, factory, bridge) =
            setup_connected_fixture("acct-durable", "15550100001:1@s.whatsapp.net", "+15550100001").await;
        let mut alpha = make_bot("AlphaBot");
        {
            let db = history.db().unwrap();
            seed_bot_session(&db, &mut alpha, "launch-durable-1");
            set_grant(&db, "acct-durable", "AlphaBot", "read_draft", true);
        }

        let out: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                &bridge,
                &alpha,
                Some("launch-durable-1"),
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100002@s.whatsapp.net".into(),
                    recipient_name: Some("Alex Example".into()),
                    body: "Initial body.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let draft_id = out["draft_id"].as_str().unwrap().to_owned();
        let card_id: i64 = out["card_id"].as_str().unwrap().parse().unwrap();
        let orig_options: String = history
            .db()
            .unwrap()
            .query_row("SELECT options FROM bot_cards WHERE id = ?1", [card_id], |r| r.get(0))
            .unwrap();
        let mut edited_fields: bots::card_life::DraftFields = serde_json::from_str(&orig_options).unwrap();
        edited_fields.body = "Durably persisted edited body.".into();
        let edited_click = format!(
            "In reply to “{orig_options}”\nSend this edited draft:\n{}",
            serde_json::to_string(&edited_fields).unwrap()
        );
        insert_person_message(&history.db().unwrap(), &alpha, &edited_click, now() + 10);

        // 1. Rolled-back transaction must leave both card and draft untouched and yield zero ready drafts.
        {
            let mut db = history.db().unwrap();
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            let set = bots::Settings::default();
            let ctx = bots::Ctx {
                db: &tx,
                now: now() + 20,
                cmd: "swarmhub-herdr",
                zone: chrono_tz::UTC,
                set: &set,
            };
            let _ = bots::card_life::tick_with_approvals(&ctx).unwrap();
            tx.rollback().unwrap();
        }
        assert!(ready_approved_draft_ids(&history.db().unwrap()).unwrap().is_empty());

        // 2. Committed tick durably persists status='approved', edited body, error=NULL.
        // Drop in-memory return values to simulate a crash before dispatch runs!
        let _ = run_card_life_tick(&history, now() + 20);
        {
            let db = history.db().unwrap();
            let (status, body, err): (String, String, Option<String>) = db
                .query_row(
                    "SELECT status, body, error FROM whatsapp_outbound_drafts WHERE id = ?1",
                    [&draft_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(status, "approved");
            assert_eq!(body, "Durably persisted edited body.");
            assert!(err.is_none());
        }

        // 3. Simulated restart: next tick's ready_approved_draft_ids recovers the staged draft and dispatches it!
        let recovered = ready_approved_draft_ids(&history.db().unwrap()).unwrap();
        assert_eq!(recovered, vec![draft_id.clone()]);
        let f_reply = factory.clone();
        let responder = tokio::spawn(async move {
            match f_reply.next_command("acct-durable").await.expect("send cmd") {
                WorkerCommand::Send { req_id, body, .. } => {
                    assert_eq!(body, "Durably persisted edited body.");
                    f_reply.emit(
                        "acct-durable",
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.recovered.1".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        });
        dispatch_card_approved_drafts(&history, &bridge, recovered).await;
        responder.await.unwrap();

        // 4. An unconfirmed approved draft (error IS NOT NULL) must NEVER be returned by ready_approved_draft_ids.
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO whatsapp_outbound_drafts
                    (id, account_id, bot_name, chat_jid, recipient_name, body, status, error, created_ms, updated_ms)
                 VALUES ('unconfirmed-1', 'acct-durable', 'AlphaBot', '15550100002@s.whatsapp.net', 'Alex', 'Maybe sent', 'approved', ?1, 1000, 1000)",
                [UNCONFIRMED_ERROR],
            )
            .unwrap();
            assert!(ready_approved_draft_ids(&db).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn reply_to_resolves_group_participant_from_me_and_body_from_messages() {
        let (_dir, history, factory, bridge) =
            setup_connected_fixture("acct-quote", "15550100001:1@s.whatsapp.net", "+15550100001").await;
        let mut alpha = make_bot("AlphaBot");
        {
            let db = history.db().unwrap();
            seed_bot_session(&db, &mut alpha, "launch-quote-1");
            set_grant(&db, "acct-quote", "AlphaBot", "read_draft", true);
            upsert_message_row(
                &db,
                "acct-quote",
                &IngestMessage {
                    id: "3EB0GROUPMSG".into(),
                    chat_jid: "120363000000000001@g.us".into(),
                    chat_name: Some("Demo Ops Group".into()),
                    is_group: true,
                    sender_jid: "15550100099@s.whatsapp.net".into(),
                    sender_name: "Sam Example".into(),
                    from_me: false,
                    body: "Is the deployment complete?".into(),
                    media_type: None,
                    timestamp_ms: 2_000,
                    raw_json: None,
                    history: false,
                    sender_alt_jid: None,
                },
                true,
            )
            .unwrap();
        }

        let out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &alpha,
                Command::Draft {
                    account_id: None,
                    chat_jid: "120363000000000001@g.us".into(),
                    recipient_name: None,
                    body: "Yes, deployed cleanly.".into(),
                    reply_to: Some("3EB0GROUPMSG".into()),
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let draft_id = out["draft_id"].as_str().unwrap().to_owned();

        let f_reply = factory.clone();
        let responder = tokio::spawn(async move {
            match f_reply.next_command("acct-quote").await.expect("send cmd") {
                WorkerCommand::Send {
                    req_id,
                    chat_jid,
                    reply_to,
                    reply_to_sender_jid,
                    reply_to_from_me,
                    reply_to_body,
                    ..
                } => {
                    assert_eq!(chat_jid, "120363000000000001@g.us");
                    assert_eq!(reply_to.as_deref(), Some("3EB0GROUPMSG"));
                    assert_eq!(reply_to_sender_jid.as_deref(), Some("15550100099@s.whatsapp.net"));
                    assert_eq!(reply_to_from_me, Some(false));
                    assert_eq!(reply_to_body.as_deref(), Some("Is the deployment complete?"));
                    f_reply.emit(
                        "acct-quote",
                        WorkerEvent::SendResult {
                            req_id,
                            ok: true,
                            msg_id: Some("wamid.quoted.1".into()),
                            error: None,
                        },
                    );
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        });
        approve_draft(&history, &bridge, &draft_id).await.unwrap();
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn create_approval_card_falls_back_past_stale_launch_and_noted_launch() {
        let (_dir, history, _factory, bridge) =
            setup_connected_fixture("acct-fallback", "15550100001:1@s.whatsapp.net", "+15550100001").await;
        let mut alpha = make_bot("AlphaBot");
        {
            let db = history.db().unwrap();
            seed_bot_session(&db, &mut alpha, "launch-real-latest");
            set_grant(&db, "acct-fallback", "AlphaBot", "read_draft", true);
        }
        // Simulate both explicit launch_key and bot.noted_launch being stale (absent from journal).
        alpha.noted_launch = Some("stale-noted-key".into());
        let out: Value = serde_json::from_str(
            &execute_bot_command_for_launch(
                &history,
                &bridge,
                &alpha,
                Some("stale-explicit-key"),
                Command::Draft {
                    account_id: None,
                    chat_jid: "15550100002@s.whatsapp.net".into(),
                    recipient_name: Some("Alex Example".into()),
                    body: "Fallback launch check.".into(),
                    reply_to: None,
                    mode: Some("approval".into()),
                    file_path: None,
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let card_id: i64 = out["card_id"].as_str().unwrap().parse().unwrap();
        let db = history.db().unwrap();
        let (card_launch, reply_for, core_id): (String, Option<String>, String) = db
            .query_row(
                "SELECT c.launch_key, j.reply_for, j.core_id
                 FROM bot_cards c JOIN journal j ON j.id = c.reply
                 WHERE c.id = ?1",
                [card_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(card_launch, "launch-real-latest");
        assert_eq!(reply_for.as_deref(), Some("launch-real-latest"));
        assert_eq!(core_id, "core-1");
    }

    #[tokio::test]
    async fn group_subject_upsert_replaces_raw_jid_and_never_reverts_on_later_messages() {
        let (_dir, history, _factory, bridge) =
            setup_connected_fixture("acct-groups", "48111222333:1@s.whatsapp.net", "+48111222333").await;
        let alpha = make_bot("AlphaBot");
        {
            let db = history.db().unwrap();
            insert_bot_row(&db, &alpha);
            set_grant(&db, "acct-groups", "AlphaBot", "read", true);
        }

        let group_jid = "120363000000000105@g.us";
        // Initial message arrives without a resolved group subject -> raw JID stored.
        bridge.handle_event(
            "acct-groups",
            WorkerEvent::Message {
                id: "m-init".into(),
                chat_jid: group_jid.into(),
                chat_name: Some(group_jid.into()),
                is_group: true,
                sender_jid: "48500111222@s.whatsapp.net".into(),
                sender_name: "Konrad".into(),
                from_me: false,
                body: "REF\n0000000123".into(),
                media_type: None,
                timestamp_ms: 1_700_000_001_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            1_700_000_001_000,
        );

        let before: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT name FROM whatsapp_chats WHERE account_id = 'acct-groups' AND jid = ?1",
                [group_jid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(before, group_jid);

        // Group subject sync upgrades raw-JID name to real subject.
        bridge.handle_event(
            "acct-groups",
            WorkerEvent::ChatMetadata {
                jid: group_jid.into(),
                name: "studio.example".into(),
                is_group: true,
            },
            1_700_000_002_000,
        );

        // Empty-name chat row is also upgraded when real subject arrives.
        let empty_group = "120363999000111222@g.us";
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO whatsapp_chats(account_id, jid, name, is_group) VALUES ('acct-groups', ?1, '', 1)",
                [empty_group],
            )
            .unwrap();
        }
        bridge.handle_event(
            "acct-groups",
            WorkerEvent::ChatMetadata {
                jid: empty_group.into(),
                name: "Ops Empty Upgrade".into(),
                is_group: true,
            },
            1_700_000_002_500,
        );

        // Subsequent messages without a subject or with raw JID NEVER revert name back to raw JID.
        for (id, chat_name, ts) in [
            ("m-none", None, 1_700_000_003_000),
            ("m-raw", Some(group_jid.to_owned()), 1_700_000_004_000),
            ("m-blank", Some("   ".to_owned()), 1_700_000_005_000),
        ] {
            bridge.handle_event(
                "acct-groups",
                WorkerEvent::Message {
                    id: id.into(),
                    chat_jid: group_jid.into(),
                    chat_name,
                    is_group: true,
                    sender_jid: "48500111222@s.whatsapp.net".into(),
                    sender_name: "Konrad".into(),
                    from_me: false,
                    body: format!("follow up {id}"),
                    media_type: None,
                    timestamp_ms: ts,
                    raw_json: None,
                    history: false,
                    sender_alt_jid: None,
                },
                ts,
            );
        }
        // Raw-JID metadata event is also ignored.
        bridge.handle_event(
            "acct-groups",
            WorkerEvent::ChatMetadata {
                jid: group_jid.into(),
                name: group_jid.into(),
                is_group: true,
            },
            1_700_000_006_000,
        );

        let chats_out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &alpha,
                Command::Chats {
                    account_id: None,
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let chats = chats_out["chats"].as_array().unwrap();
        let studio = chats.iter().find(|c| c["jid"] == group_jid).unwrap();
        assert_eq!(studio["name"], "studio.example");
        let upgraded_empty = chats.iter().find(|c| c["jid"] == empty_group).unwrap();
        assert_eq!(upgraded_empty["name"], "Ops Empty Upgrade");
    }

    #[tokio::test]
    async fn whatsapp_search_matches_group_name_respects_allow_groups_and_grants() {
        let (_dir, history, _factory, bridge) =
            setup_connected_fixture("acct-search", "48111222333:1@s.whatsapp.net", "+48111222333").await;
        let full_bot = make_bot("LeonBot");
        let dm_only_bot = make_bot("DmOnlyBot");
        let denied_bot = make_bot("DeniedBot");
        {
            let db = history.db().unwrap();
            insert_bot_row(&db, &full_bot);
            insert_bot_row(&db, &dm_only_bot);
            insert_bot_row(&db, &denied_bot);
            set_grant(&db, "acct-search", "LeonBot", "read", true);
            set_grant(&db, "acct-search", "DmOnlyBot", "read", false);
            // Separate account to verify isolation.
            insert_account(&db, "acct-other", true, true);
        }
        bridge.handle_event(
            "acct-other",
            connected("48999888777:1@s.whatsapp.net"),
            1_700_000_000_100,
        );

        let studio_jid = "120363000000000105@g.us";
        let other_group_jid = "120363000000000199@g.us";
        let dm_jid = "48500111222@s.whatsapp.net";

        // Sync group subject and ingest messages.
        bridge.handle_event(
            "acct-search",
            WorkerEvent::ChatMetadata {
                jid: studio_jid.into(),
                name: "studio.example".into(),
                is_group: true,
            },
            1_700_000_001_000,
        );
        bridge.handle_event(
            "acct-search",
            WorkerEvent::Message {
                id: "m-krs".into(),
                chat_jid: studio_jid.into(),
                chat_name: None,
                is_group: true,
                sender_jid: "48500111222@s.whatsapp.net".into(),
                sender_name: "Konrad".into(),
                from_me: false,
                body: "REF\n0000000123".into(),
                media_type: None,
                timestamp_ms: 1_700_000_010_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            1_700_000_010_000,
        );
        // Message that matches BOTH FTS5 (body) and chat name -> must be deduplicated!
        bridge.handle_event(
            "acct-search",
            WorkerEvent::Message {
                id: "m-both".into(),
                chat_jid: studio_jid.into(),
                chat_name: None,
                is_group: true,
                sender_jid: "48500111222@s.whatsapp.net".into(),
                sender_name: "Konrad".into(),
                from_me: false,
                body: "studio invoice sent".into(),
                media_type: None,
                timestamp_ms: 1_700_000_020_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            1_700_000_020_000,
        );
        // Unrelated group must not match "studio".
        bridge.handle_event(
            "acct-search",
            WorkerEvent::Message {
                id: "m-other".into(),
                chat_jid: other_group_jid.into(),
                chat_name: Some("family".into()),
                is_group: true,
                sender_jid: "48500111222@s.whatsapp.net".into(),
                sender_name: "Konrad".into(),
                from_me: false,
                body: "dinner at 7".into(),
                media_type: None,
                timestamp_ms: 1_700_000_030_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            1_700_000_030_000,
        );
        // DM with matching chat name.
        bridge.handle_event(
            "acct-search",
            WorkerEvent::Message {
                id: "m-dm".into(),
                chat_jid: dm_jid.into(),
                chat_name: Some("Studio Contact".into()),
                is_group: false,
                sender_jid: dm_jid.into(),
                sender_name: "Anna".into(),
                from_me: false,
                body: "call me".into(),
                media_type: None,
                timestamp_ms: 1_700_000_015_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            1_700_000_015_000,
        );
        // Other account with matching group name must never leak.
        bridge.handle_event(
            "acct-other",
            WorkerEvent::Message {
                id: "m-foreign".into(),
                chat_jid: studio_jid.into(),
                chat_name: Some("studio.example".into()),
                is_group: true,
                sender_jid: "48500111222@s.whatsapp.net".into(),
                sender_name: "Other".into(),
                from_me: false,
                body: "secret foreign".into(),
                media_type: None,
                timestamp_ms: 1_700_000_040_000,
                raw_json: None,
                history: false,
                sender_alt_jid: None,
            },
            1_700_000_040_000,
        );

        // 1. Bot with allow_groups=true finds KRS message via group name, deduplicated & newest-first.
        let out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &full_bot,
                Command::Search {
                    account_id: None,
                    query: "studio".into(),
                    chat_jid: None,
                    limit: Some(15),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let matches = out["matches"].as_array().unwrap();
        let ids: Vec<&str> = matches.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["m-both", "m-dm", "m-krs"]);
        let krs = matches.iter().find(|m| m["id"] == "m-krs").unwrap();
        assert_eq!(krs["body"], "REF\n0000000123");
        assert_eq!(krs["chat_name"], "studio.example");
        assert_eq!(krs["is_group"], true);

        // 2. Hybrid query ("studio REF") narrows to the specific matching message inside studio.example.
        let hybrid: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &full_bot,
                Command::Search {
                    account_id: None,
                    query: "studio REF".into(),
                    chat_jid: None,
                    limit: Some(15),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let hybrid_ids: Vec<&str> = hybrid["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(hybrid_ids, vec!["m-krs"]);

        // 3. Respects chat_jid filter and limit.
        let scoped: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &full_bot,
                Command::Search {
                    account_id: None,
                    query: "studio".into(),
                    chat_jid: Some(studio_jid.into()),
                    limit: Some(1),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let scoped_ids: Vec<&str> = scoped["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(scoped_ids, vec!["m-both"]);

        // 4. Bot with allow_groups=false gets ONLY the DM match and never group messages.
        let dm_out: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &dm_only_bot,
                Command::Search {
                    account_id: None,
                    query: "studio".into(),
                    chat_jid: None,
                    limit: Some(15),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let dm_ids: Vec<&str> = dm_out["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(dm_ids, vec!["m-dm"]);

        // Explicit group chat_jid search is denied when allow_groups=false.
        let dm_err = execute_bot_command(
            &history,
            &bridge,
            &dm_only_bot,
            Command::Search {
                account_id: None,
                query: "studio".into(),
                chat_jid: Some(studio_jid.into()),
                limit: Some(15),
            },
        )
        .await
        .unwrap_err();
        assert!(dm_err.contains("group chat access is disabled"));

        // 5. Bot without grant is denied.
        let denied_err = execute_bot_command(
            &history,
            &bridge,
            &denied_bot,
            Command::Search {
                account_id: None,
                query: "studio".into(),
                chat_jid: None,
                limit: Some(15),
            },
        )
        .await
        .unwrap_err();
        assert!(!denied_err.is_empty());
    }

    #[test]
    fn classify_chat_name_matches_caps_distinct_hybrid_groups() {
        let query_tokens: Vec<String> = (0..12).map(|i| format!("tok{i:02}")).collect();
        let candidates: Vec<(String, String)> = (0..12)
            .map(|i| (format!("120363{i:04}@g.us"), format!("Group tok{i:02}")))
            .collect();
        let (full, hybrid) = classify_chat_name_matches(&query_tokens, &candidates);
        assert!(full.is_empty());
        assert_eq!(hybrid.len(), MAX_HYBRID_GROUPS_FOR_SEARCH);
    }

    #[test]
    fn search_whatsapp_messages_preserves_shared_id_across_distinct_chats() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE whatsapp_chats (
                account_id TEXT NOT NULL,
                jid TEXT NOT NULL,
                name TEXT NOT NULL DEFAULT '',
                is_group INTEGER NOT NULL DEFAULT 0,
                last_message_ms INTEGER,
                PRIMARY KEY (account_id, jid)
            );
            CREATE TABLE whatsapp_messages (
                id TEXT NOT NULL,
                account_id TEXT NOT NULL,
                chat_jid TEXT NOT NULL,
                sender_jid TEXT NOT NULL DEFAULT '',
                sender_name TEXT NOT NULL DEFAULT '',
                from_me INTEGER NOT NULL DEFAULT 0,
                body TEXT NOT NULL DEFAULT '',
                media_type TEXT,
                timestamp_ms INTEGER NOT NULL,
                PRIMARY KEY (account_id, chat_jid, id)
            );
            CREATE VIRTUAL TABLE whatsapp_messages_fts USING fts5(
                account_id UNINDEXED,
                chat_jid UNINDEXED,
                sender_name,
                body,
                content='whatsapp_messages',
                content_rowid='rowid'
            );
            CREATE TRIGGER whatsapp_messages_ai AFTER INSERT ON whatsapp_messages BEGIN
                INSERT INTO whatsapp_messages_fts(rowid, account_id, chat_jid, sender_name, body)
                VALUES (new.rowid, new.account_id, new.chat_jid, new.sender_name, new.body);
            END;
            INSERT INTO whatsapp_chats(account_id, jid, name, is_group, last_message_ms) VALUES
                ('acc1', '1203631@g.us', 'Alpha Group', 1, 2000),
                ('acc1', '1203632@g.us', 'Beta Group', 1, 3000);
            INSERT INTO whatsapp_messages(id, account_id, chat_jid, sender_jid, sender_name, from_me, body, media_type, timestamp_ms) VALUES
                ('shared-id', 'acc1', '1203631@g.us', '1@s.whatsapp.net', 'Alice', 0, 'invoice ready', NULL, 2000),
                ('shared-id', 'acc1', '1203632@g.us', '2@s.whatsapp.net', 'Bob', 0, 'invoice ready', NULL, 3000);",
        )
        .unwrap();

        let fts = build_fts_query("invoice").unwrap();
        let hits = search_whatsapp_messages(&conn, "acc1", true, None, "invoice", &fts, 10).unwrap();
        assert_eq!(hits.len(), 2, "{hits:?}");
        let jids: Vec<&str> = hits
            .iter()
            .map(|h| h["chat_jid"].as_str().unwrap())
            .collect();
        assert_eq!(jids, vec!["1203632@g.us", "1203631@g.us"]);
    }

    fn test_workspace(dir: &tempfile::TempDir, history: History) -> Workspace {
        Workspace {
            core: crate::core::Core(dir.path().join("core.sock")),
            worker_core: None,
            history,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: crate::approvals::Desk::default(),
            drafts: crate::live_reply::Drafts::default(),
            connected_files: None,
            drive_access: crate::drive_access::Desk::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        }
    }

    async fn response_json(resp: Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    }

    #[tokio::test]
    async fn explicit_logout_and_delete_http_remove_session_and_omit_unlink_warning_when_unlinked() {
        let (dir, history) = test_history();
        let workspace = test_workspace(&dir, history.clone());
        let bridge = manager_for(&history);

        // 1. Linked account logged out via POST /logout -> row + auth dir deleted, unlink warning shown.
        let linked_id = "acct_linked_logout";
        insert_account(&history.db().unwrap(), linked_id, true, true);
        bridge.handle_event(linked_id, connected("15551112222:1@s.whatsapp.net"), now());
        std::fs::create_dir_all(bridge.auth_dir(linked_id)).unwrap();
        std::fs::write(bridge.auth_dir(linked_id).join("creds.json"), b"{}").unwrap();
        seed_private_data(&history.db().unwrap(), linked_id);

        let (status, body) = response_json(
            logout_account_http(State(workspace.clone()), Path(linked_id.to_owned())).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], json!(true));
        assert_eq!(body["remote_unlinked"], json!(false));
        assert!(body["last_error"].as_str().unwrap().contains("Linked devices"));
        assert!(!bridge.auth_dir(linked_id).exists());
        assert_account_removed(&history.db().unwrap(), linked_id);

        // 2. Linked account deleted via DELETE /accounts/{id} -> row + auth dir deleted.
        let del_id = "acct_linked_delete";
        insert_account(&history.db().unwrap(), del_id, true, true);
        bridge.handle_event(del_id, connected("15553334444:1@s.whatsapp.net"), now());
        std::fs::create_dir_all(bridge.auth_dir(del_id)).unwrap();
        std::fs::write(bridge.auth_dir(del_id).join("creds.json"), b"{}").unwrap();

        let (status, body) = response_json(
            delete_account_http(
                State(workspace.clone()),
                Path(del_id.to_owned()),
                Query(DeleteAccountQuery::default()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], json!(true));
        assert_eq!(body["remote_unlinked"], json!(false));
        assert!(body["last_error"].as_str().unwrap().contains("Linked devices"));
        assert!(!bridge.auth_dir(del_id).exists());
        assert_account_removed(&history.db().unwrap(), del_id);

        // 3. Unlinked QR session cancelled via POST /logout -> removed cleanly WITHOUT unlink warning.
        let unlinked_id = "acct_unlinked_qr";
        insert_account(&history.db().unwrap(), unlinked_id, true, true);
        std::fs::create_dir_all(bridge.auth_dir(unlinked_id)).unwrap();
        let (status, body) = response_json(
            logout_account_http(State(workspace.clone()), Path(unlinked_id.to_owned())).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], json!(true));
        assert!(body["last_error"].is_null(), "unlinked QR cancel must not emit remote-unlink warning: {body}");
        assert!(!bridge.auth_dir(unlinked_id).exists());
        assert_account_removed(&history.db().unwrap(), unlinked_id);

        // 4. Unlinked QR session disconnected via disconnect() -> removed cleanly (returns Ok(true)).
        let unlinked_disc = "acct_unlinked_disc";
        insert_account(&history.db().unwrap(), unlinked_disc, true, true);
        std::fs::create_dir_all(bridge.auth_dir(unlinked_disc)).unwrap();
        assert_eq!(bridge.disconnect(unlinked_disc).unwrap(), true);
        assert!(!bridge.auth_dir(unlinked_disc).exists());
        assert_account_removed(&history.db().unwrap(), unlinked_disc);
    }

    #[tokio::test]
    async fn relinking_same_phone_number_deduplicates_prior_row_and_preserves_grants_and_label() {
        let (_dir, history) = test_history();
        let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        let ts = now();

        // Prior disconnected account for +15551234567 with custom label, grants, and disk creds.
        let old_id = "acct_old_phone";
        insert_account(&history.db().unwrap(), old_id, true, true);
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE whatsapp_accounts
                 SET label = 'Work Phone', jid = '15551234567:1@s.whatsapp.net',
                     phone_number = '+15551234567', status = 'disconnected', enabled = 0, updated_ms = ?2
                 WHERE id = ?1",
                params![old_id, ts - 10_000],
            )
            .unwrap();
        {
            let db = history.db().unwrap();
            set_grant(&db, old_id, "Jarvis", "read_draft", true);
            set_grant(&db, old_id, "Scout", "read", false);
            set_grant(&db, old_id, "Muted", "none", false);
            db.execute("INSERT INTO whatsapp_chats(account_id, jid) VALUES (?1, '999@s.whatsapp.net')", [old_id]).unwrap();
        }
        std::fs::create_dir_all(bridge.auth_dir(old_id)).unwrap();
        std::fs::write(bridge.auth_dir(old_id).join("creds.json"), b"old-creds").unwrap();

        // Unrelated active connected account for a different phone number — must NEVER be disrupted.
        let other_id = "acct_other_phone";
        insert_account(&history.db().unwrap(), other_id, true, true);
        bridge.handle_event(
            other_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15559998888:1@s.whatsapp.net".into()),
                phone: Some("+15559998888".into()),
                error: None,
            },
            ts - 5_000,
        );
        std::fs::create_dir_all(bridge.auth_dir(other_id)).unwrap();
        std::fs::write(bridge.auth_dir(other_id).join("creds.json"), b"other-creds").unwrap();

        // Brand-new pairing row with default label "Personal" re-links the same phone (+15551234567).
        let new_id = "acct_new_phone";
        insert_account(&history.db().unwrap(), new_id, true, true);
        bridge.handle_event(
            new_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15551234567:2@s.whatsapp.net".into()),
                phone: Some("+15551234567".into()),
                error: None,
            },
            ts,
        );

        // Old row and its disk credentials are gone.
        assert_account_removed(&history.db().unwrap(), old_id);
        assert!(!bridge.auth_dir(old_id).exists());
        assert!(!bridge.account_dir(old_id).exists());
        assert!(bridge.live_state(old_id).is_none());

        // New row adopted the custom label and active grants (excluding 'none').
        let db = history.db().unwrap();
        let (label, status, jid): (String, String, Option<String>) = db
            .query_row(
                "SELECT label, status, jid FROM whatsapp_accounts WHERE id = ?1",
                [new_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(label, "Work Phone");
        assert_eq!(status, "connected");
        assert_eq!(jid.as_deref(), Some("15551234567:2@s.whatsapp.net"));

        let mut stmt = db
            .prepare(
                "SELECT bot_name, access, allow_groups FROM whatsapp_bot_grants
                 WHERE account_id = ?1 ORDER BY bot_name ASC",
            )
            .unwrap();
        let grants: Vec<(String, String, bool)> = stmt
            .query_map([new_id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            grants,
            vec![
                ("Jarvis".to_owned(), "read_draft".to_owned(), true),
                ("Scout".to_owned(), "read".to_owned(), false),
            ]
        );

        // Unrelated active connected account is untouched.
        assert_eq!(bridge.live_state(other_id).unwrap().status, "connected");
        assert!(bridge.auth_dir(other_id).join("creds.json").exists());
    }

    #[tokio::test]
    async fn prune_stale_accounts_cleans_abandoned_qr_and_dead_ghosts_without_disrupting_connected() {
        use crate::whatsapp_bridge::ABANDONED_PAIRING_TTL_MS;

        let (_dir, history) = test_history();
        let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        let ts = now();

        // 1. Active connected account (must never be disrupted).
        let active_id = "acct_active";
        insert_account(&history.db().unwrap(), active_id, true, true);
        bridge.handle_event(
            active_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15550001111:2@s.whatsapp.net".into()),
                phone: Some("+15550001111".into()),
                error: None,
            },
            ts - 1_000,
        );
        std::fs::create_dir_all(bridge.auth_dir(active_id)).unwrap();
        std::fs::write(bridge.auth_dir(active_id).join("creds.json"), b"active").unwrap();

        // 2. Stale disconnected duplicate for the SAME phone number with an extra grant -> consolidated into active.
        let dup_id = "acct_dup";
        insert_account(&history.db().unwrap(), dup_id, true, true);
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE whatsapp_accounts
                 SET jid = '15550001111:1@s.whatsapp.net', phone_number = '+15550001111',
                     status = 'disconnected', enabled = 0, updated_ms = ?2
                 WHERE id = ?1",
                params![dup_id, ts - 60_000],
            )
            .unwrap();
            set_grant(&db, dup_id, "Helper", "read", false);
        }
        std::fs::create_dir_all(bridge.auth_dir(dup_id)).unwrap();
        std::fs::write(bridge.auth_dir(dup_id).join("creds.json"), b"dup").unwrap();

        // 3. Legacy logged_out ghost row with no disk auth dir -> pruned.
        let ghost_id = "acct_ghost";
        insert_account(&history.db().unwrap(), ghost_id, true, true);
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE whatsapp_accounts SET status = 'logged_out', enabled = 0 WHERE id = ?1",
                [ghost_id],
            )
            .unwrap();

        // 4. Logged_out row whose auth dir is still on disk (failed cleanup) -> preserved for retry.
        let retry_id = "acct_retry";
        insert_account(&history.db().unwrap(), retry_id, true, true);
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE whatsapp_accounts SET status = 'logged_out', enabled = 0 WHERE id = ?1",
                [retry_id],
            )
            .unwrap();
        std::fs::create_dir_all(bridge.auth_dir(retry_id)).unwrap();
        std::fs::write(bridge.auth_dir(retry_id).join("creds.json"), b"leftover").unwrap();

        // 5. Abandoned unlinked QR session (older than ABANDONED_PAIRING_TTL_MS, no active QR) -> pruned.
        let stale_qr_id = "acct_stale_qr";
        insert_account(&history.db().unwrap(), stale_qr_id, true, true);
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE whatsapp_accounts SET status = 'pairing', updated_ms = ?2 WHERE id = ?1",
                params![stale_qr_id, ts - ABANDONED_PAIRING_TTL_MS - 1_000],
            )
            .unwrap();
        std::fs::create_dir_all(bridge.auth_dir(stale_qr_id)).unwrap();

        // 6. Fresh unlinked QR session with active valid QR -> preserved during list prune, cleaned before new create.
        let fresh_qr_id = "acct_fresh_qr";
        insert_account(&history.db().unwrap(), fresh_qr_id, true, true);
        bridge.handle_event(fresh_qr_id, WorkerEvent::Qr { qr: "2@LIVE_QR".into() }, ts - 5_000);
        std::fs::create_dir_all(bridge.auth_dir(fresh_qr_id)).unwrap();

        let pruned = bridge.prune_stale_accounts(ts, false);
        assert_eq!(pruned, 3, "should prune dup + ghost + stale_qr");

        let db = history.db().unwrap();
        assert_account_removed(&db, dup_id);
        assert!(!bridge.auth_dir(dup_id).exists());
        assert_account_removed(&db, ghost_id);
        assert_account_removed(&db, stale_qr_id);
        assert!(!bridge.auth_dir(stale_qr_id).exists());

        // Active connected account is untouched and inherited dup's grant.
        assert_eq!(bridge.live_state(active_id).unwrap().status, "connected");
        assert!(bridge.auth_dir(active_id).join("creds.json").exists());
        let migrated_grant: String = db
            .query_row(
                "SELECT access FROM whatsapp_bot_grants WHERE account_id = ?1 AND bot_name = 'Helper'",
                [active_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(migrated_grant, "read");

        // Retry row and fresh QR row are still present.
        let remaining_ids: Vec<String> = {
            let mut stmt = db.prepare("SELECT id FROM whatsapp_accounts ORDER BY id ASC").unwrap();
            stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
        };
        assert_eq!(remaining_ids, vec![active_id, fresh_qr_id, retry_id]);
        drop(db);

        // Starting a new QR pairing flow cleans up the superseded unlinked QR session without touching active or retry rows.
        assert_eq!(bridge.prune_unlinked_pairing_before_create(ts), 1);
        assert_account_removed(&history.db().unwrap(), fresh_qr_id);
        assert!(!bridge.auth_dir(fresh_qr_id).exists());
        assert_eq!(bridge.live_state(active_id).unwrap().status, "connected");
    }

    #[tokio::test]
    async fn delete_account_only_unlinked_deletes_unlinked_and_preserves_linked() {
        let (dir, history) = test_history();
        let workspace = test_workspace(&dir, history.clone());
        let bridge = manager_for(&history);
        let only_unlinked = DeleteAccountQuery {
            only_unlinked: Some("1".into()),
        };

        // 1. Unlinked pairing row -> deleted cleanly with auth dir removed.
        let unlinked_id = "acct_guard_unlinked";
        insert_account(&history.db().unwrap(), unlinked_id, true, true);
        std::fs::create_dir_all(bridge.auth_dir(unlinked_id)).unwrap();
        let (status, body) = response_json(
            delete_account_http(
                State(workspace.clone()),
                Path(unlinked_id.to_owned()),
                Query(DeleteAccountQuery {
                    only_unlinked: Some("1".into()),
                }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], json!(true));
        assert_eq!(body["already_linked"], json!(false));
        assert!(body["last_error"].is_null());
        assert!(!bridge.auth_dir(unlinked_id).exists());
        assert_account_removed(&history.db().unwrap(), unlinked_id);

        // 2. Linked row (simulating stale UI snapshot that thought it was unlinked) -> preserved untouched!
        let linked_id = "acct_guard_linked";
        insert_account(&history.db().unwrap(), linked_id, true, true);
        bridge.handle_event(linked_id, connected("15556667777:1@s.whatsapp.net"), now());
        std::fs::create_dir_all(bridge.auth_dir(linked_id)).unwrap();
        std::fs::write(bridge.auth_dir(linked_id).join("creds.json"), b"keep-me").unwrap();

        let (status, body) = response_json(
            delete_account_http(
                State(workspace.clone()),
                Path(linked_id.to_owned()),
                Query(only_unlinked),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], json!(false));
        assert_eq!(body["already_linked"], json!(true));
        assert!(body["last_error"].is_null());
        assert!(bridge.auth_dir(linked_id).join("creds.json").exists());
        let (stored_status, stored_jid): (String, Option<String>) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT status, jid FROM whatsapp_accounts WHERE id = ?1",
                [linked_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored_status, "connected");
        assert_eq!(stored_jid.as_deref(), Some("15556667777:1@s.whatsapp.net"));

        // 3. Row with phone_number set (even if jid is NULL) -> also preserved.
        let phone_only_id = "acct_guard_phone_only";
        insert_account(&history.db().unwrap(), phone_only_id, true, true);
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE whatsapp_accounts SET phone_number = '+15558889999' WHERE id = ?1",
                [phone_only_id],
            )
            .unwrap();
        let (status, body) = response_json(
            delete_account_http(
                State(workspace.clone()),
                Path(phone_only_id.to_owned()),
                Query(DeleteAccountQuery {
                    only_unlinked: Some("1".into()),
                }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], json!(false));
        assert_eq!(body["already_linked"], json!(true));

        // 4. Missing account -> 404.
        let (status, _) = response_json(
            delete_account_http(
                State(workspace.clone()),
                Path("nonexistent".into()),
                Query(DeleteAccountQuery {
                    only_unlinked: Some("1".into()),
                }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn prune_respects_grace_period_and_rechecks_eligibility_inside_tx() {
        use crate::whatsapp_bridge::{
            PruneDeadReason, UNLINKED_PRUNE_GRACE_MS,
            consolidate_duplicate_if_still_eligible_in_tx,
            prune_dead_row_if_still_eligible_in_tx,
        };

        let (_dir, history) = test_history();
        let bridge = BridgeManager::with_factory(history.clone(), MockTransportFactory::new());
        let ts = now();

        // 1. Freshly created unlinked disconnected row (within grace period, no live task) -> NOT pruned.
        let fresh_id = "acct_fresh_grace";
        insert_account(&history.db().unwrap(), fresh_id, true, true);
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE whatsapp_accounts SET status = 'disconnected', created_ms = ?2, updated_ms = ?2 WHERE id = ?1",
                params![fresh_id, ts - 5_000],
            )
            .unwrap();
        std::fs::create_dir_all(bridge.auth_dir(fresh_id)).unwrap();

        assert_eq!(bridge.prune_stale_accounts(ts, false), 0);
        let exists: bool = history
            .db()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [fresh_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(exists, "freshly created unlinked row within grace period must not be pruned");

        // 2. Once linked, neither prune_stale_accounts (even after grace period) nor
        // prune_unlinked_pairing_before_create deletes it.
        let linked_id = "acct_newly_linked";
        insert_account(&history.db().unwrap(), linked_id, true, true);
        bridge.handle_event(
            linked_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15552223333:1@s.whatsapp.net".into()),
                phone: Some("+15552223333".into()),
                error: None,
            },
            ts - UNLINKED_PRUNE_GRACE_MS - 10_000,
        );
        assert_eq!(bridge.prune_stale_accounts(ts, false), 0);
        assert_eq!(bridge.prune_unlinked_pairing_before_create(ts), 1, "only unlinked fresh_id replaced");
        assert_account_removed(&history.db().unwrap(), fresh_id);
        let linked_exists: bool = history
            .db()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [linked_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(linked_exists, "linked row must never be deleted by pruning");

        // 3. After grace period expires, an abandoned unlinked disconnected row IS pruned.
        let expired_id = "acct_expired_grace";
        insert_account(&history.db().unwrap(), expired_id, true, true);
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE whatsapp_accounts SET status = 'disconnected', created_ms = ?2, updated_ms = ?2 WHERE id = ?1",
                params![expired_id, ts - UNLINKED_PRUNE_GRACE_MS - 1_000],
            )
            .unwrap();
        assert_eq!(bridge.prune_stale_accounts(ts, false), 1);
        assert_account_removed(&history.db().unwrap(), expired_id);

        // 4. TOCTOU simulation: if a row classified as UnlinkedStale became linked before the tx,
        // prune_dead_row_if_still_eligible_in_tx skips it cleanly.
        {
            let mut db = history.db().unwrap();
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            let deleted = prune_dead_row_if_still_eligible_in_tx(
                &tx,
                linked_id,
                PruneDeadReason::UnlinkedStale { startup: false },
                &bridge.auth_dir(linked_id),
                ts,
                "test TOCTOU guard",
            )
            .unwrap();
            assert!(!deleted, "row that became linked before tx must be skipped");
            // Consolidation guard: missing keeper_id must skip cleanly without deleting dup.
            let consolidated = consolidate_duplicate_if_still_eligible_in_tx(
                &tx,
                "missing_keeper",
                linked_id,
                ts,
                "test missing keeper guard",
            )
            .unwrap();
            assert!(!consolidated, "consolidation with missing keeper must be skipped");
            tx.commit().unwrap();
        }
        let still_there: bool = history
            .db()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM whatsapp_accounts WHERE id = ?1)",
                [linked_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(still_there);
    }

    #[tokio::test]
    async fn direct_send_enforces_read_send_and_send_only_grants_and_group_rules() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory.clone());

        let account_id = "acct-direct-send";
        let drafter = make_bot("DrafterBot");
        let sender = make_bot("SenderBot");
        let send_only = make_bot("SendOnlyBot");
        {
            let db = history.db().unwrap();
            insert_bot_row(&db, &drafter);
            insert_bot_row(&db, &sender);
            insert_bot_row(&db, &send_only);
            insert_account(&db, account_id, true, true);
            db.execute(
                "UPDATE whatsapp_accounts SET jid = '15550009999:1@s.whatsapp.net', phone_number = '+15550009999' WHERE id = ?1",
                [account_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO whatsapp_chats(account_id, jid, name, is_group, last_message_ms, unread_count)
                 VALUES (?1, '15550001111@s.whatsapp.net', 'Alice', 0, 1000, 0)",
                [account_id],
            )
            .unwrap();
            set_grant(&db, account_id, "DrafterBot", "read_draft", true);
            set_grant(&db, account_id, "SenderBot", "read_send", false);
            set_grant(&db, account_id, "SendOnlyBot", "send_only", true);
        }
        bridge.connect(account_id).unwrap();
        for _ in 0..40 {
            if factory.wait_for_session(account_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(factory.wait_for_session(account_id));
        bridge.handle_event(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15550009999:1@s.whatsapp.net".into()),
                phone: Some("+15550009999".into()),
                error: None,
            },
            now(),
        );

        // 1. CLI `whatsapp send` parses flags cleanly.
        let parsed = parse_cli(&[
            "send".into(),
            "15550001111@s.whatsapp.net".into(),
            "Hello".into(),
            "direct".into(),
            "--account".into(),
            account_id.into(),
            "--recipient".into(),
            "Alice".into(),
            "--reply-to".into(),
            "MSG1".into(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "15550001111@s.whatsapp.net".into(),
                recipient_name: Some("Alice".into()),
                body: "Hello direct".into(),
                reply_to: Some("MSG1".into()),
                file_path: None,
                filename: None,
                as_voice_note: false,
            }
        );

        // 2. DrafterBot (`read_draft`) CANNOT direct-send via `whatsapp_send`.
        let err = execute_bot_command(
            &history,
            &bridge,
            &drafter,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "15550001111@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Blocked direct send".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("requires 'read_send' or 'send_only'"), "{err}");

        // 3. SenderBot (`read_send`, allow_groups=false) CAN read and CAN direct-send 1:1,
        //    but CANNOT direct-send to a `@g.us` group chat.
        let chats = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Chats {
                account_id: Some(account_id.into()),
                limit: Some(10),
            },
        )
        .await
        .unwrap();
        assert!(chats.contains("15550001111@s.whatsapp.net"), "{chats}");

        let group_err = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "120363000000@g.us".into(),
                recipient_name: None,
                body: "No group access".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(group_err.contains("group chat sending is disabled"), "{group_err}");

        let factory_reply = factory.clone();
        let responder = tokio::spawn(async move {
            let mut captured = Vec::new();
            for idx in 1..=3 {
                let cmd = factory_reply
                    .next_command(account_id)
                    .await
                    .expect("expected Send command");
                match cmd {
                    WorkerCommand::Send {
                        req_id,
                        chat_jid,
                        body,
                        ..
                    } => {
                        captured.push((chat_jid, body));
                        factory_reply.emit(
                            account_id,
                            WorkerEvent::SendResult {
                                req_id,
                                ok: true,
                                msg_id: Some(format!("wamid.direct.{idx}")),
                                error: None,
                            },
                        );
                    }
                    other => panic!("unexpected command: {other:?}"),
                }
            }
            captured
        });

        let sent_json = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "15550001111@s.whatsapp.net".into(),
                recipient_name: Some("Alice".into()),
                body: "Direct from read_send".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap();
        let sent: Value = serde_json::from_str(&sent_json).unwrap();
        assert_eq!(sent["status"], "sent");
        assert_eq!(sent["decided_by"], "bot_direct_send");

        // 4. SendOnlyBot (`send_only`, allow_groups=true) CANNOT read chats, CAN send to 1:1 & group,
        //    and MUST NOT leak chat display names from `whatsapp_chats` when `recipient_name` is omitted.
        let read_err = execute_bot_command(
            &history,
            &bridge,
            &send_only,
            Command::Chats {
                account_id: Some(account_id.into()),
                limit: Some(5),
            },
        )
        .await
        .unwrap_err();
        assert!(read_err.contains("Permission denied"), "{read_err}");

        let send_only_1on1_json = execute_bot_command(
            &history,
            &bridge,
            &send_only,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "15550001111@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Direct 1:1 from send_only".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap();
        let send_only_1on1: Value = serde_json::from_str(&send_only_1on1_json).unwrap();
        assert_eq!(send_only_1on1["status"], "sent");
        assert_eq!(
            send_only_1on1["recipient_name"], "15550001111@s.whatsapp.net",
            "send_only must not read chat name 'Alice' from whatsapp_chats"
        );

        let send_only_draft_json = execute_bot_command(
            &history,
            &bridge,
            &send_only,
            Command::Draft {
                account_id: Some(account_id.into()),
                chat_jid: "15550001111@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Draft 1:1 from send_only".into(),
                reply_to: None,
                mode: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap();
        let send_only_draft: Value = serde_json::from_str(&send_only_draft_json).unwrap();
        assert_eq!(send_only_draft["status"], "pending");
        assert_eq!(
            send_only_draft["recipient_name"], "15550001111@s.whatsapp.net",
            "send_only draft must not leak chat name 'Alice' from whatsapp_chats"
        );

        let group_sent_json = execute_bot_command(
            &history,
            &bridge,
            &send_only,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "120363000000@g.us".into(),
                recipient_name: None,
                body: "Direct group from send_only".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap();
        let group_sent: Value = serde_json::from_str(&group_sent_json).unwrap();
        assert_eq!(group_sent["status"], "sent");

        // Verify all three sends hit the bridge.
        let sent_to_bridge = responder.await.unwrap();
        assert_eq!(
            sent_to_bridge,
            vec![
                ("15550001111@s.whatsapp.net".to_owned(), "Direct from read_send".to_owned()),
                ("15550001111@s.whatsapp.net".to_owned(), "Direct 1:1 from send_only".to_owned()),
                ("120363000000@g.us".to_owned(), "Direct group from send_only".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn direct_send_file_attachments_mime_lid_and_validation() {
        let (_dir, history) = test_history();
        let files_dir = tempfile::tempdir().unwrap();
        let pdf_path = files_dir.path().join("synthetic-report.pdf");
        let png_path = files_dir.path().join("synthetic-chart.png");
        let gif_path = files_dir.path().join("synthetic-anim.gif");
        let empty_path = files_dir.path().join("empty.pdf");
        let huge_path = files_dir.path().join("oversize.bin");
        #[cfg(unix)]
        let link_path = files_dir.path().join("symlink.pdf");

        let pdf_bytes = b"%PDF-1.4\n%synthetic test pdf\n";
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01";
        let gif_bytes = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;";
        fs::write(&pdf_path, pdf_bytes).unwrap();
        fs::write(&png_path, png_bytes).unwrap();
        fs::write(&gif_path, gif_bytes).unwrap();
        fs::write(&empty_path, b"").unwrap();
        {
            let f = File::create(&huge_path).unwrap();
            f.set_len(MAX_ATTACHMENT_BYTES + 1).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&pdf_path, &link_path).unwrap();

        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory.clone());
        let account_id = "acct-wa-file-send";
        let sender = make_bot("AttachSender");
        let drafter = make_bot("AttachDrafter");
        let reader = make_bot("AttachReader");
        {
            let db = history.db().unwrap();
            insert_bot_row(&db, &sender);
            insert_bot_row(&db, &drafter);
            insert_bot_row(&db, &reader);
            insert_account(&db, account_id, true, false);
            db.execute(
                "UPDATE whatsapp_accounts SET jid = '15550008888:1@s.whatsapp.net', phone_number = '+15550008888' WHERE id = ?1",
                [account_id],
            )
            .unwrap();
            set_grant(&db, account_id, "AttachSender", "read_send", false);
            set_grant(&db, account_id, "AttachDrafter", "read_draft", false);
            set_grant(&db, account_id, "AttachReader", "read", false);
        }
        bridge.connect(account_id).unwrap();
        for _ in 0..40 {
            if factory.wait_for_session(account_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(factory.wait_for_session(account_id));
        bridge.handle_event(
            account_id,
            WorkerEvent::Status {
                status: "connected".into(),
                jid: Some("15550008888:1@s.whatsapp.net".into()),
                phone: Some("+15550008888".into()),
                error: None,
            },
            now(),
        );

        // 1. CLI parsing, help, MCP schema, and relative --file resolution
        assert!(CLI_USAGE.contains("--file PATH"));
        assert!(CLI_USAGE.contains("--filename NAME"));
        let send_help = cli_help_text(&["send".into(), "--help".into()]).unwrap();
        assert!(send_help.contains("--file PATH"));
        assert!(send_help.contains("--filename NAME"));
        assert!(send_help.contains("absolute path"));
        let send_tool = mcp_definitions()
            .into_iter()
            .find(|t| t["name"] == "whatsapp_send")
            .unwrap();
        assert!(
            send_tool["inputSchema"]["properties"]["file_path"]["description"]
                .as_str()
                .unwrap()
                .contains("absolute")
        );
        assert_eq!(
            parse_cli(&[
                "send".into(),
                "--file".into(),
                pdf_path.to_str().unwrap().into(),
                "123456789012345@lid".into(),
            ])
            .unwrap(),
            Command::Send {
                account_id: None,
                chat_jid: "123456789012345@lid".into(),
                recipient_name: None,
                body: String::new(),
                reply_to: None,
                file_path: Some(pdf_path.to_str().unwrap().into()),
                filename: None,
                as_voice_note: false,
            }
        );
        assert_eq!(
            parse_cli(&[
                "send".into(),
                "15550001234@s.whatsapp.net".into(),
                "Here".into(),
                "is".into(),
                "Q4".into(),
                "--file".into(),
                pdf_path.to_str().unwrap().into(),
                "--filename".into(),
                "q4-summary.pdf".into(),
            ])
            .unwrap(),
            Command::Send {
                account_id: None,
                chat_jid: "15550001234@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Here is Q4".into(),
                reply_to: None,
                file_path: Some(pdf_path.to_str().unwrap().into()),
                filename: Some("q4-summary.pdf".into()),
                as_voice_note: false,
            }
        );
        assert!(parse_cli(&["send".into(), "15550001234@s.whatsapp.net".into()]).is_err());

        let mut rel_cmd = parse_cli(&[
            "send".into(),
            "--file".into(),
            "./synthetic-report.pdf".into(),
            "123456789012345@lid".into(),
        ])
        .unwrap();
        resolve_cli_command_paths_with_cwd(&mut rel_cmd, files_dir.path()).unwrap();
        assert_eq!(
            rel_cmd,
            Command::Send {
                account_id: None,
                chat_jid: "123456789012345@lid".into(),
                recipient_name: None,
                body: String::new(),
                reply_to: None,
                file_path: Some(
                    files_dir
                        .path()
                        .join("./synthetic-report.pdf")
                        .to_str()
                        .unwrap()
                        .into()
                ),
                filename: None,
                as_voice_note: false,
            }
        );

        // 2. Grant rejection (`read_draft` and `read`)
        for denied_bot in [&drafter, &reader] {
            let err = execute_bot_command(
                &history,
                &bridge,
                denied_bot,
                Command::Send {
                    account_id: Some(account_id.into()),
                    chat_jid: "123456789012345@lid".into(),
                    recipient_name: None,
                    body: String::new(),
                    reply_to: None,
                    file_path: Some(pdf_path.to_str().unwrap().into()),
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap_err();
            assert!(err.contains("requires 'read_send' or 'send_only'"), "{err}");
        }

        // 3. Validation failures, relative-path rejection, and lexical blocked-path non-oracle
        let missing_both = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "123456789012345@lid".into(),
                recipient_name: None,
                body: "   ".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(missing_both.contains("body") && missing_both.contains("file_path"), "{missing_both}");

        assert_eq!(lexically_normalize_path("/tmp/../etc/hosts"), "/etc/hosts");
        assert_eq!(lexically_normalize_path("//etc/hosts"), "/etc/hosts");
        assert_eq!(
            lexically_normalize_path("///private//etc/./does-not-exist"),
            "/private/etc/does-not-exist"
        );

        let mut bad_cases: Vec<(&str, String, &str)> = vec![
            ("relative path", "relative/synthetic-report.pdf".to_owned(), "absolute path"),
            ("missing file", files_dir.path().join("does-not-exist.pdf").to_str().unwrap().to_owned(), "not found"),
            ("directory", files_dir.path().to_str().unwrap().to_owned(), "regular file"),
            ("empty", empty_path.to_str().unwrap().to_owned(), "empty"),
            ("oversize", huge_path.to_str().unwrap().to_owned(), "25 mib"),
            ("ssh key", "~/.ssh/id_rsa".to_owned(), "blocked"),
            ("vault key", "~/.config/swarmhub-herdr/vault.key".to_owned(), "blocked"),
            ("etc shadow", "/etc/shadow".to_owned(), "blocked"),
            ("private etc", "/private/etc/passwd".to_owned(), "blocked"),
            ("dotdot etc hosts", "/tmp/../etc/hosts".to_owned(), "blocked"),
            ("double slash etc hosts", "//etc/hosts".to_owned(), "blocked"),
            ("dotdot nonexistent etc", "/tmp/../etc/nonexistent-oracle-probe".to_owned(), "blocked"),
            ("double slash nonexistent etc", "//etc/nonexistent-oracle-probe".to_owned(), "blocked"),
            ("sqlite db", history.file().to_str().unwrap().to_owned(), "blocked"),
            (
                "state whatsapp nonexistent",
                history
                    .file()
                    .parent()
                    .unwrap()
                    .join("whatsapp")
                    .join("does-not-exist")
                    .to_str()
                    .unwrap()
                    .to_owned(),
                "blocked",
            ),
        ];
        #[cfg(unix)]
        bad_cases.push(("symlink", link_path.to_str().unwrap().to_owned(), "symbolic link"));

        for (label, bad_path, expected) in bad_cases {
            let err = execute_bot_command(
                &history,
                &bridge,
                &sender,
                Command::Send {
                    account_id: Some(account_id.into()),
                    chat_jid: "123456789012345@lid".into(),
                    recipient_name: None,
                    body: String::new(),
                    reply_to: None,
                    file_path: Some(bad_path),
                    filename: None,
                    as_voice_note: false,
                },
            )
            .await
            .unwrap_err();
            assert!(
                err.to_ascii_lowercase().contains(expected),
                "case `{label}` expected `{expected}`, got `{err}`"
            );
        }

        // 4. Direct TOCTOU safety & RAII spool cleanup verification
        {
            let toctou_src = files_dir.path().join("toctou-target.pdf");
            let original_bytes = b"%PDF-1.4\n%original immutable snapshot\n";
            fs::write(&toctou_src, original_bytes).unwrap();
            let staged = validate_attachment_file(
                toctou_src.to_str().unwrap(),
                None,
                history.file().parent(),
            )
            .unwrap();
            let spool_path = PathBuf::from(&staged.attachment.file_path);
            assert_ne!(spool_path, toctou_src);
            assert!(spool_path.exists());
            #[cfg(unix)]
            {
                let mode = fs::metadata(&spool_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "spool file must be 0600, got {mode:o}");
            }
            // Mutate and delete original file after staging: spool copy stays untouched.
            fs::write(&toctou_src, b"MUTATED AFTER VALIDATION").unwrap();
            fs::remove_file(&toctou_src).unwrap();
            assert_eq!(
                fs::read(&spool_path).unwrap().as_slice(),
                original_bytes.as_slice()
            );
            drop(staged);
            assert!(
                !spool_path.exists(),
                "RAII SpoolFileGuard must delete spool file on drop"
            );
        }

        // 5. End-to-end sends: PDF (dedup tested), plain-text + captioned PNG (non-collision & dedup),
        //    and GIF classified as document.
        let factory_reply = factory.clone();
        let responder = tokio::spawn(async move {
            let mut captured = Vec::new();
            for idx in 1..=4 {
                let cmd = factory_reply
                    .next_command(account_id)
                    .await
                    .expect("expected Send command");
                match cmd {
                    WorkerCommand::Send {
                        req_id,
                        chat_jid,
                        body,
                        file_path,
                        mimetype,
                        file_name,
                        media_kind,
                        ..
                    } => {
                        let spool_bytes = file_path.as_deref().map(|p| {
                            #[cfg(unix)]
                            {
                                let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
                                assert_eq!(mode, 0o600, "spool file must be 0600");
                            }
                            fs::read(p).expect("spool file must exist while worker sends")
                        });
                        captured.push((
                            chat_jid,
                            body,
                            file_path,
                            mimetype,
                            file_name,
                            media_kind,
                            spool_bytes,
                        ));
                        factory_reply.emit(
                            account_id,
                            WorkerEvent::SendResult {
                                req_id,
                                ok: true,
                                msg_id: Some(format!("wamid.attach.{idx}")),
                                error: None,
                            },
                        );
                    }
                    other => panic!("unexpected command: {other:?}"),
                }
            }
            captured
        });

        let pdf_res_json = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "123456789012345@lid".into(),
                recipient_name: Some("Synthetic Contact".into()),
                body: String::new(),
                reply_to: None,
                file_path: Some(pdf_path.to_str().unwrap().into()),
                filename: Some("custom-report.pdf".into()),
                as_voice_note: false,
            },
        )
        .await
        .unwrap();
        let pdf_res: Value = serde_json::from_str(&pdf_res_json).unwrap();
        assert_eq!(pdf_res["status"], "sent");
        assert_eq!(pdf_res["chat_jid"], "123456789012345@lid");
        assert_eq!(pdf_res["attachment"]["mimetype"], "application/pdf");
        assert_eq!(pdf_res["attachment"]["file_name"], "custom-report.pdf");
        assert_eq!(pdf_res["attachment"]["media_type"], "document");

        // Duplicate attachment send within DEDUP_WINDOW_MS must be blocked (against audit_body).
        let dup_pdf_err = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "123456789012345@lid".into(),
                recipient_name: Some("Synthetic Contact".into()),
                body: String::new(),
                reply_to: None,
                file_path: Some(pdf_path.to_str().unwrap().into()),
                filename: Some("custom-report.pdf".into()),
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(dup_pdf_err.contains("Duplicate"), "{dup_pdf_err}");

        // Plain-text message followed by an attachment with the SAME caption must NOT collide.
        let plain_res_json = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "15550001234@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Chart caption".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap();
        let plain_res: Value = serde_json::from_str(&plain_res_json).unwrap();
        assert_eq!(plain_res["status"], "sent");

        let png_res_json = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "15550001234@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Chart caption".into(),
                reply_to: None,
                file_path: Some(png_path.to_str().unwrap().into()),
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap();
        let png_res: Value = serde_json::from_str(&png_res_json).unwrap();
        assert_eq!(png_res["status"], "sent");
        assert_eq!(png_res["attachment"]["mimetype"], "image/png");
        assert_eq!(png_res["attachment"]["file_name"], "synthetic-chart.png");
        assert_eq!(png_res["attachment"]["media_type"], "image");

        // Duplicate captioned attachment to the same chat IS blocked.
        let dup_png_err = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "15550001234@s.whatsapp.net".into(),
                recipient_name: None,
                body: "Chart caption".into(),
                reply_to: None,
                file_path: Some(png_path.to_str().unwrap().into()),
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(dup_png_err.contains("Duplicate"), "{dup_png_err}");

        // GIF attachment must be classified as "document" (not "image").
        let gif_res_json = execute_bot_command(
            &history,
            &bridge,
            &sender,
            Command::Send {
                account_id: Some(account_id.into()),
                chat_jid: "15550005678@s.whatsapp.net".into(),
                recipient_name: None,
                body: String::new(),
                reply_to: None,
                file_path: Some(gif_path.to_str().unwrap().into()),
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap();
        let gif_res: Value = serde_json::from_str(&gif_res_json).unwrap();
        assert_eq!(gif_res["status"], "sent");
        assert_eq!(gif_res["attachment"]["mimetype"], "image/gif");
        assert_eq!(gif_res["attachment"]["file_name"], "synthetic-anim.gif");
        assert_eq!(gif_res["attachment"]["media_type"], "document");

        let sent = responder.await.unwrap();
        assert_eq!(sent[0].0, "123456789012345@lid");
        assert_eq!(sent[0].1, "");
        let pdf_spool = sent[0].2.as_deref().unwrap();
        assert_ne!(pdf_spool, pdf_path.to_str().unwrap());
        assert!(pdf_spool.contains("outbound-spool"), "{pdf_spool}");
        assert!(!FsPath::new(pdf_spool).exists(), "PDF spool file must be cleaned up");
        assert_eq!(sent[0].3.as_deref(), Some("application/pdf"));
        assert_eq!(sent[0].4.as_deref(), Some("custom-report.pdf"));
        assert_eq!(sent[0].5.as_deref(), Some("document"));
        assert_eq!(sent[0].6.as_deref(), Some(pdf_bytes.as_slice()));

        assert_eq!(sent[1].0, "15550001234@s.whatsapp.net");
        assert_eq!(sent[1].1, "Chart caption");
        assert!(sent[1].2.is_none());

        assert_eq!(sent[2].0, "15550001234@s.whatsapp.net");
        assert_eq!(sent[2].1, "Chart caption");
        let png_spool = sent[2].2.as_deref().unwrap();
        assert!(!FsPath::new(png_spool).exists(), "PNG spool file must be cleaned up");
        assert_eq!(sent[2].3.as_deref(), Some("image/png"));
        assert_eq!(sent[2].4.as_deref(), Some("synthetic-chart.png"));
        assert_eq!(sent[2].5.as_deref(), Some("image"));
        assert_eq!(sent[2].6.as_deref(), Some(png_bytes.as_slice()));

        assert_eq!(sent[3].0, "15550005678@s.whatsapp.net");
        assert_eq!(sent[3].1, "");
        let gif_spool = sent[3].2.as_deref().unwrap();
        assert!(!FsPath::new(gif_spool).exists(), "GIF spool file must be cleaned up");
        assert_eq!(sent[3].3.as_deref(), Some("image/gif"));
        assert_eq!(sent[3].4.as_deref(), Some("synthetic-anim.gif"));
        assert_eq!(sent[3].5.as_deref(), Some("document"));
        assert_eq!(sent[3].6.as_deref(), Some(gif_bytes.as_slice()));

        // Confirm outbound-spool directory has zero leftover files after sends & rejected duplicates.
        let spool_dir = history
            .file()
            .parent()
            .unwrap()
            .join("whatsapp")
            .join("outbound-spool");
        let remaining: Vec<_> = fs::read_dir(&spool_dir).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "expected empty outbound-spool after sends, found {remaining:?}"
        );

        // Verify persisted whatsapp_messages metadata
        let db = history.db().unwrap();
        let (stored_body, stored_media, stored_raw): (String, Option<String>, Option<String>) = db
            .query_row(
                "SELECT body, media_type, raw_json FROM whatsapp_messages WHERE id = 'wamid.attach.1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(stored_body, "custom-report.pdf");
        assert_eq!(stored_media.as_deref(), Some("document"));
        assert!(stored_raw.unwrap().contains("application/pdf"));
    }

    #[tokio::test]
    async fn reconnecting_account_reports_transient_status_not_permission_denied() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory);

        let account_id = "acct-wa-reconnecting-1";
        {
            let db = history.db().unwrap();
            insert_account(&db, account_id, true, true);
            set_grant(&db, account_id, "Comms", "read_draft", true);
            db.execute(
                "UPDATE whatsapp_accounts SET jid = '15550001111:1@s.whatsapp.net', phone_number = '+15550001111', status = 'reconnecting' WHERE id = ?1",
                [account_id],
            )
            .unwrap();
        }
        let comms = make_bot("Comms");

        // Explicit account_id during reconnect must NOT say "Permission denied".
        let err = execute_bot_command(
            &history,
            &bridge,
            &comms,
            Command::Draft {
                account_id: Some(account_id.into()),
                chat_jid: "15550002222@s.whatsapp.net".into(),
                recipient_name: Some("Alice".into()),
                body: "Sample update".into(),
                reply_to: None,
                mode: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(!err.contains("Permission denied"), "misleading permission error: {err}");
        assert!(err.contains("reconnecting"), "{err}");

        // Implicit account lookup for outbound Draft during reconnect also reports transient status, not missing grant.
        let err_implicit = execute_bot_command(
            &history,
            &bridge,
            &comms,
            Command::Draft {
                account_id: None,
                chat_jid: "15550002222@s.whatsapp.net".into(),
                recipient_name: Some("Alice".into()),
                body: "Sample update".into(),
                reply_to: None,
                mode: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(!err_implicit.contains("Permission denied"), "misleading permission error: {err_implicit}");
        assert!(err_implicit.contains("reconnecting"), "{err_implicit}");

        // Read-only Chats succeeds from cached SQLite while reconnecting (with non-blocking status note).
        let chats_raw = execute_bot_command(
            &history,
            &bridge,
            &comms,
            Command::Chats {
                account_id: None,
                limit: Some(10),
            },
        )
        .await
        .unwrap();
        let chats_json: Value = serde_json::from_str(&chats_raw).unwrap();
        assert_eq!(chats_json["account_id"], account_id);
        assert_eq!(chats_json["status"], "reconnecting");

        // Meanwhile an ungranted bot STILL gets "Permission denied".
        let stranger = make_bot("NoAccessBot");
        let denied = execute_bot_command(
            &history,
            &bridge,
            &stranger,
            Command::Chats {
                account_id: Some(account_id.into()),
                limit: Some(10),
            },
        )
        .await
        .unwrap_err();
        assert!(denied.contains("Permission denied"), "{denied}");
    }

    #[tokio::test]
    async fn linked_account_restart_reports_reconnecting_and_serves_cached_reads() {
        let (_dir, history) = test_history();
        let factory = MockTransportFactory::new();
        let bridge = BridgeManager::with_factory(history.clone(), factory);

        let linked_id = "acct-wa-linked-restart";
        let unlinked_id = "acct-wa-unlinked-pair";
        let chat_jid = "15550003333@s.whatsapp.net";
        {
            let db = history.db().unwrap();
            insert_account(&db, linked_id, true, true);
            db.execute(
                "UPDATE whatsapp_accounts
                 SET jid = '15550001111:1@s.whatsapp.net',
                     phone_number = '+15550001111',
                     status = 'connected'
                 WHERE id = ?1",
                [linked_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO whatsapp_chats (account_id, jid, name, is_group, last_message_ms, unread_count)
                 VALUES (?1, ?2, 'Alice', 0, 1700000001000, 1)",
                params![linked_id, chat_jid],
            )
            .unwrap();
            db.execute(
                "INSERT INTO whatsapp_messages
                    (account_id, id, chat_jid, sender_jid, sender_name, from_me, body, media_type, timestamp_ms)
                 VALUES (?1, 'msg-cached-1', ?2, ?2, 'Alice', 0, 'Quarterly budget ready', NULL, 1700000001000)",
                params![linked_id, chat_jid],
            )
            .unwrap();
            set_grant(&db, linked_id, "Comms", "read_send", true);

            // Brand-new unlinked account (no jid, no phone, no creds.json).
            insert_account(&db, unlinked_id, true, true);
            set_grant(&db, unlinked_id, "UnlinkedBot", "read_send", true);
        }

        // Restarting an already-linked account must set status='reconnecting', NEVER 'pairing'.
        bridge.start_enabled_accounts();
        assert_eq!(
            bridge.live_state(linked_id).unwrap().status,
            "reconnecting",
            "linked account restarting must report 'reconnecting', not 'pairing'"
        );
        {
            let db = history.db().unwrap();
            let db_status: String = db
                .query_row(
                    "SELECT status FROM whatsapp_accounts WHERE id = ?1",
                    [linked_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(db_status, "reconnecting");
        }

        // Brand-new unlinked account connect must still report 'pairing'.
        bridge.connect(unlinked_id).unwrap();
        assert_eq!(bridge.live_state(unlinked_id).unwrap().status, "pairing");

        let comms = make_bot("Comms");

        // Read-only tools succeed from cached SQLite while reconnecting.
        let chats_val: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &comms,
                Command::Chats {
                    account_id: Some(linked_id.into()),
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(chats_val["status"], "reconnecting");
        assert_eq!(chats_val["chats"].as_array().unwrap().len(), 1);
        assert_eq!(chats_val["chats"][0]["name"], "Alice");

        let search_val: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &comms,
                Command::Search {
                    account_id: Some(linked_id.into()),
                    query: "Quarterly budget".into(),
                    chat_jid: None,
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(search_val["status"], "reconnecting");
        assert_eq!(search_val["matches"].as_array().unwrap().len(), 1);
        assert_eq!(search_val["matches"][0]["body"], "Quarterly budget ready");

        let read_val: Value = serde_json::from_str(
            &execute_bot_command(
                &history,
                &bridge,
                &comms,
                Command::Read {
                    account_id: Some(linked_id.into()),
                    chat_jid: chat_jid.into(),
                    limit: Some(10),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_val["status"], "reconnecting");
        assert_eq!(read_val["messages"].as_array().unwrap().len(), 1);
        assert_eq!(read_val["messages"][0]["body"], "Quarterly budget ready");

        // Outbound send still fails closed while reconnecting.
        let send_err = execute_bot_command(
            &history,
            &bridge,
            &comms,
            Command::Send {
                account_id: Some(linked_id.into()),
                chat_jid: chat_jid.into(),
                recipient_name: None,
                body: "Thanks!".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(send_err.contains("reconnecting"), "{send_err}");
        assert!(send_err.contains("not connected"), "{send_err}");

        // Unlinked pairing account still fails cleanly for read-only and send tools.
        let unlinked_bot = make_bot("UnlinkedBot");
        let pair_read_err = execute_bot_command(
            &history,
            &bridge,
            &unlinked_bot,
            Command::Chats {
                account_id: Some(unlinked_id.into()),
                limit: Some(10),
            },
        )
        .await
        .unwrap_err();
        assert!(pair_read_err.contains("not paired yet"), "{pair_read_err}");
        assert!(pair_read_err.contains("pairing"), "{pair_read_err}");

        let pair_send_err = execute_bot_command(
            &history,
            &bridge,
            &unlinked_bot,
            Command::Send {
                account_id: Some(unlinked_id.into()),
                chat_jid: chat_jid.into(),
                recipient_name: None,
                body: "Hi".into(),
                reply_to: None,
                file_path: None,
                filename: None,
                as_voice_note: false,
            },
        )
        .await
        .unwrap_err();
        assert!(pair_send_err.contains("not paired yet"), "{pair_send_err}");
    }

    #[test]
    fn resolve_bot_grant_prefers_connected_account_and_deduplicates_aliases() {
        let (_dir, history) = test_history();
        let db = history.db().unwrap();

        // 1. Multi-account regression: 1 connected + 1 disconnected (both enabled & paired) with
        //    omitted `account_id` resolves cleanly to the connected account without ambiguity.
        let acct_disc = "acct-wa-disc-1";
        let acct_conn = "acct-wa-conn-1";
        insert_account(&db, acct_disc, true, true);
        insert_account(&db, acct_conn, true, true);
        db.execute(
            "UPDATE whatsapp_accounts SET label = 'Backup', jid = '15550004444:1@s.whatsapp.net', phone_number = '+15550004444', status = 'disconnected' WHERE id = ?1",
            [acct_disc],
        )
        .unwrap();
        db.execute(
            "UPDATE whatsapp_accounts SET label = 'Primary', jid = '15550005555:1@s.whatsapp.net', phone_number = '+15550005555', status = 'connected' WHERE id = ?1",
            [acct_conn],
        )
        .unwrap();

        let mut bot = make_bot("Comms");
        bot.id = "bot-comms-id".into();
        bot.agent_name = "comms-agent".into();

        set_grant(&db, acct_disc, "Comms", "read_send", false);
        set_grant(&db, acct_conn, "Comms", "read_send", false);

        let resolved = resolve_bot_grant(&db, &bot, None, RequiredCapability::DirectSend).unwrap();
        assert_eq!(resolved.account_id, acct_conn);

        // 2. Alias deduplication on the same `account_id`: rows for `bot.name`, `bot.id`, and
        //    `bot.agent_name` must NOT cause ambiguity and must prefer `bot.name` > `bot.id` > `bot.agent_name`.
        set_grant(&db, acct_conn, "bot-comms-id", "read", false);
        set_grant(&db, acct_conn, "comms-agent", "read_draft", false);
        let dedup_explicit =
            resolve_bot_grant(&db, &bot, Some(acct_conn), RequiredCapability::DirectSend).unwrap();
        assert_eq!(dedup_explicit.account_id, acct_conn);
        assert_eq!(dedup_explicit.access, "read_send");

        let dedup_implicit =
            resolve_bot_grant(&db, &bot, None, RequiredCapability::DirectSend).unwrap();
        assert_eq!(dedup_implicit.account_id, acct_conn);
        assert_eq!(dedup_implicit.access, "read_send");

        // When `bot.name` has no row, `bot.id` beats `bot.agent_name`.
        let mut alias_bot = make_bot("AliasDisplay");
        alias_bot.id = "alias-id".into();
        alias_bot.agent_name = "alias-agent".into();
        set_grant(&db, acct_conn, "alias-id", "read_send", false);
        set_grant(&db, acct_conn, "alias-agent", "read", false);
        let by_id =
            resolve_bot_grant(&db, &alias_bot, None, RequiredCapability::DirectSend).unwrap();
        assert_eq!(by_id.account_id, acct_conn);
        assert_eq!(by_id.access, "read_send");

        // 3. Explicit rank-0 'none' revocation on `bot.name` cleanly overrides a stale rank-2
        //    `read_send` alias on `bot.id` (and rank-4 on `bot.agent_name`).
        let mut revoked_bot = make_bot("RevokedBot");
        revoked_bot.id = "revoked-id".into();
        revoked_bot.agent_name = "revoked-agent".into();
        set_grant(&db, acct_conn, "RevokedBot", "none", false);
        set_grant(&db, acct_conn, "revoked-id", "read_send", false);
        set_grant(&db, acct_conn, "revoked-agent", "read_draft", false);
        let revoked_explicit = resolve_bot_grant(
            &db,
            &revoked_bot,
            Some(acct_conn),
            RequiredCapability::DirectSend,
        )
        .unwrap_err();
        assert!(revoked_explicit.contains("Permission denied"), "{revoked_explicit}");
        let revoked_implicit =
            resolve_bot_grant(&db, &revoked_bot, None, RequiredCapability::Read).unwrap_err();
        assert!(revoked_implicit.contains("Permission denied"), "{revoked_implicit}");
    }

    #[test]
    fn prompt_hint_mentions_direct_whatsapp_send_for_read_send_and_send_only() {
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        let account_id = "acct-hint";
        db.execute(
            "INSERT INTO whatsapp_accounts
                (id, label, phone_number, jid, status, enabled, ingest_groups, self_chat_drafts, created_ms, updated_ms)
             VALUES (?1, 'Personal', '+15550003333', '15550003333@s.whatsapp.net', 'connected', 1, 1, 0, 1, 1)",
            [account_id],
        )
        .unwrap();
        set_grant(&db, account_id, "ReaderBot", "read", false);
        set_grant(&db, account_id, "DrafterBot", "read_draft", false);
        set_grant(&db, account_id, "SenderBot", "read_send", false);
        set_grant(&db, account_id, "SendOnlyBot", "send_only", false);
        set_grant(&db, account_id, "BlockedBot", "none", false);
        // Agent-name keyed grant and alias rows for deduplication.
        set_grant(&db, account_id, "agent-slug-only", "read_send", false);
        set_grant(&db, account_id, "DedupBot", "read_send", false);
        set_grant(&db, account_id, "dedup-bot-id", "read", false);
        set_grant(&db, account_id, "dedup-agent", "read_draft", false);
        // Rank-0 'none' revocation overriding a stale rank-2 'read_send' alias.
        set_grant(&db, account_id, "RevokedAliasBot", "none", false);
        set_grant(&db, account_id, "revoked-alias-id", "read_send", false);

        assert!(
            prompt_hint_for_bot(&db, "BlockedBot", None, None, "swarmhub-herdr")
                .unwrap()
                .is_none()
        );

        let read_hint = prompt_hint_for_bot(&db, "ReaderBot", None, None, "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(read_hint.contains("`whatsapp_chats`"), "{read_hint}");
        assert!(!read_hint.contains("`whatsapp_send`"), "{read_hint}");

        let draft_hint = prompt_hint_for_bot(&db, "DrafterBot", None, None, "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(draft_hint.contains("`whatsapp_draft`"), "{draft_hint}");
        assert!(!draft_hint.contains("`whatsapp_send`"), "{draft_hint}");

        let send_hint = prompt_hint_for_bot(&db, "SenderBot", None, None, "swarmhub-herdr")
            .unwrap()
            .unwrap();
        assert!(send_hint.contains("`whatsapp_send`"), "{send_hint}");
        assert!(send_hint.contains("swarmhub-herdr whatsapp send"), "{send_hint}");
        assert!(send_hint.contains("`whatsapp_chats`"), "{send_hint}");

        let send_only_hint =
            prompt_hint_for_bot(&db, "SendOnlyBot", None, None, "swarmhub-herdr")
                .unwrap()
                .unwrap();
        assert!(send_only_hint.contains("`whatsapp_send`"), "{send_only_hint}");
        assert!(
            send_only_hint.contains("cannot read or search WhatsApp chats"),
            "{send_only_hint}"
        );

        // Agent-name keyed grant is picked up consistently with resolve_bot_grant.
        let agent_hint = prompt_hint_for_bot(
            &db,
            "DisplayNameDifferent",
            Some("id-different"),
            Some("agent-slug-only"),
            "swarmhub-herdr",
        )
        .unwrap()
        .unwrap();
        assert!(agent_hint.contains("`whatsapp_send`"), "{agent_hint}");

        // Multiple alias rows for the same account deduplicate with bot.name > bot.id > bot.agent_name.
        let dedup_hint = prompt_hint_for_bot(
            &db,
            "DedupBot",
            Some("dedup-bot-id"),
            Some("dedup-agent"),
            "swarmhub-herdr",
        )
        .unwrap()
        .unwrap();
        assert!(dedup_hint.contains("`whatsapp_send`"), "{dedup_hint}");
        assert!(
            !dedup_hint.contains("`whatsapp_draft`"),
            "lower-precedence alias row must not leak into prompt hint: {dedup_hint}"
        );
        assert_eq!(
            dedup_hint.matches("Personal (+15550003333)").count(),
            2,
            "account should appear once in read and once in direct_send, never duplicated: {dedup_hint}"
        );

        // Rank-0 'none' on bot.name overrides rank-2 'read_send' on bot.id in prompt hints too.
        assert!(
            prompt_hint_for_bot(
                &db,
                "RevokedAliasBot",
                Some("revoked-alias-id"),
                None,
                "swarmhub-herdr",
            )
            .unwrap()
            .is_none()
        );
    }

    const MEDIA_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    /// What the worker reports for one message with a file: the message, then the file.
    fn file_events(id: &str, chat: &str, sender: &str, kind: &str, size: u64, at_ms: i64) -> [WorkerEvent; 2] {
        let (message_type, mimetype) = match kind {
            "voice" => ("audioMessage", "audio/ogg; codecs=opus"),
            _ => ("imageMessage", "image/jpeg"),
        };
        let message = json!({
            "type": "message", "id": id, "chat_jid": chat, "chat_name": "Alex Example", "sender_jid": sender,
            "sender_name": "Alex", "from_me": false, "body": "", "media_type": kind, "timestamp_ms": at_ms,
        });
        let media = json!({
            "type": "media", "message_id": id, "chat_jid": chat, "sender_jid": sender, "from_me": false,
            "timestamp_ms": at_ms,
            "media": {
                "kind": kind, "mimetype": mimetype, "file_name": null, "file_size": size,
                "is_voice": kind == "voice",
                "descriptor": {
                    "message_type": message_type, "url": null, "direct_path": "/v/t62/x",
                    "media_key": MEDIA_KEY, "file_length": size, "mimetype": mimetype,
                },
            },
        });
        [serde_json::from_value(message).unwrap(), serde_json::from_value(media).unwrap()]
    }

    fn media_command(chat: &str, id: &str) -> Command {
        Command::Media {
            account_id: None,
            chat_jid: chat.into(),
            message_id: id.into(),
        }
    }

    async fn read_messages(
        history: &History,
        bridge: &Arc<BridgeManager>,
        bot: &bots::Bot,
        chat: &str,
    ) -> Value {
        let out = execute_bot_command(
            history,
            bridge,
            bot,
            Command::Read { account_id: None, chat_jid: chat.into(), limit: None },
        )
        .await
        .unwrap();
        assert!(!out.contains(MEDIA_KEY) && !out.contains("/v/t62/x"), "download details leaked: {out}");
        serde_json::from_str(&out).unwrap()
    }

    #[tokio::test]
    async fn received_files_are_downloaded_and_reach_only_granted_bots() {
        let account = "acct-media";
        let (_dir, history, factory, bridge) =
            setup_connected_fixture(account, "15550200001:1@s.whatsapp.net", "+15550200001").await;
        let (comms, outsider, send_only) = (make_bot("Comms"), make_bot("Outsider"), make_bot("SendOnly"));
        {
            let db = history.db().unwrap();
            set_grant(&db, account, "Comms", "read_draft", false);
            set_grant(&db, account, "SendOnly", "send_only", true);
        }
        let chat = "15550200002@s.whatsapp.net";
        let group = "120363000000000200@g.us";
        let ts = now();

        // 1. A small recent image is downloaded without being asked for.
        for event in file_events("IMG1", chat, chat, "image", 7, ts) {
            bridge.handle_event(account, event, ts);
        }
        let Some(WorkerCommand::DownloadMedia { req_id, message_id, dest_path, max_bytes, participant, urgent, .. }) =
            factory.next_command(account).await
        else {
            panic!("expected a download");
        };
        assert_eq!((message_id.as_str(), max_bytes, participant, urgent), ("IMG1", MAX_ATTACHMENT_BYTES, None, false));
        let dest = PathBuf::from(&dest_path);
        assert!(dest.starts_with(bridge.media_dir(account)), "{dest_path}");
        assert!(dest_path.ends_with("_image.jpg"), "{dest_path}");

        let read = read_messages(&history, &bridge, &comms, chat).await;
        assert_eq!(read["messages"][0]["media_status"], "available");
        assert_eq!(read["messages"][0]["media_path"], Value::Null);
        assert!(read["media_note"].as_str().unwrap().contains("whatsapp_media"));

        // 2. A result nobody asked for changes nothing; the real one makes the path visible.
        let result = |req_id: &str, ok: bool, error: Option<&str>| WorkerEvent::MediaResult {
            req_id: req_id.into(),
            ok,
            descriptor: None,
            error: error.map(str::to_owned),
        };
        bridge.handle_event(account, result("unknown", true, None), ts);
        fs::write(&dest, b"\xFF\xD8\xFFjpeg").unwrap();
        bridge.handle_event(account, result(&req_id, true, None), ts + 1);
        let read = read_messages(&history, &bridge, &comms, chat).await;
        let message = &read["messages"][0];
        assert_eq!(message["media_type"], "image");
        assert_eq!(message["media_path"], dest_path.as_str());
        assert_eq!(message["media_mimetype"], "image/jpeg");
        assert_eq!(message["media_size"], 7);
        assert_eq!(message["media_status"], "ready");
        assert!(read.get("media_note").is_none());
        assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
        let ready: Value = serde_json::from_str(
            &execute_bot_command(&history, &bridge, &comms, media_command(chat, "IMG1")).await.unwrap(),
        )
        .unwrap();
        assert_eq!(ready["media_path"], dest_path.as_str());

        // 3. No read grant, no file: neither for a stranger nor for a bot that may only send.
        for denied in [&outsider, &send_only] {
            let err = execute_bot_command(&history, &bridge, denied, media_command(chat, "IMG1"))
                .await
                .unwrap_err();
            assert!(err.contains("Permission denied"), "{err}");
        }

        // 4. No bot may read groups here, so a group's file is not downloaded, and Comms cannot ask for it.
        for event in file_events("GRP1", group, chat, "image", 7, ts) {
            bridge.handle_event(account, event, ts);
        }
        let err = execute_bot_command(&history, &bridge, &comms, media_command(group, "GRP1"))
            .await
            .unwrap_err();
        assert!(err.contains("group chat access is disabled"), "{err}");
        // The group's message ID does not open it through another chat.
        let err = execute_bot_command(&history, &bridge, &comms, media_command(chat, "GRP1"))
            .await
            .unwrap_err();
        assert!(err.contains("No message with this"), "{err}");

        // 5. A large voice note and an old image wait until a bot asks.
        let day = 24 * 60 * 60 * 1_000;
        for event in file_events("VOICE1", chat, chat, "voice", 12 * 1024 * 1024, ts + 2) {
            bridge.handle_event(account, event, ts + 2);
        }
        for event in file_events("OLD1", chat, chat, "image", 7, ts - 5 * day) {
            bridge.handle_event(account, event, ts);
        }
        assert!(factory.next_command(account).await.is_none(), "nothing may be downloaded unasked");
        let worker = factory.clone();
        let responder = tokio::spawn(async move {
            let Some(WorkerCommand::DownloadMedia { req_id, message_id, dest_path, urgent, .. }) =
                worker.next_command("acct-media").await
            else {
                panic!("expected a download");
            };
            assert_eq!((message_id.as_str(), urgent), ("VOICE1", true));
            fs::write(&dest_path, b"OggS voice").unwrap();
            worker.emit(
                "acct-media",
                WorkerEvent::MediaResult { req_id, ok: true, descriptor: None, error: None },
            );
            dest_path
        });
        let voice: Value = serde_json::from_str(
            &execute_bot_command(&history, &bridge, &comms, media_command(chat, "VOICE1")).await.unwrap(),
        )
        .unwrap();
        assert_eq!(voice["media_path"], responder.await.unwrap());
        assert_eq!((&voice["media_voice_note"], &voice["media_status"]), (&json!(true), &json!("ready")));

        // 6. A failed download says why, and stays available for another try.
        let worker = factory.clone();
        let responder = tokio::spawn(async move {
            let Some(WorkerCommand::DownloadMedia { req_id, .. }) = worker.next_command("acct-media").await else {
                panic!("expected a download");
            };
            worker.emit(
                "acct-media",
                WorkerEvent::MediaResult { req_id, ok: false, descriptor: None, error: Some("The phone is offline.".into()) },
            );
        });
        let err = execute_bot_command(&history, &bridge, &comms, media_command(chat, "OLD1")).await.unwrap_err();
        assert_eq!(err, "The phone is offline.");
        responder.await.unwrap();
        let read = read_messages(&history, &bridge, &comms, chat).await;
        let old = read["messages"].as_array().unwrap().iter().find(|m| m["id"] == "OLD1").unwrap();
        assert_eq!((&old["media_status"], &old["media_error"]), (&json!("available"), &json!("The phone is offline.")));

        // 7. Too large, and a message from before files were supported.
        for event in file_events("HUGE1", chat, chat, "image", MAX_ATTACHMENT_BYTES + 1, ts + 3) {
            bridge.handle_event(account, event, ts + 3);
        }
        let err = execute_bot_command(&history, &bridge, &comms, media_command(chat, "HUGE1")).await.unwrap_err();
        assert!(err.contains("larger than 25 MiB"), "{err}");
        let [legacy, _] = file_events("LEGACY1", chat, chat, "image", 7, ts + 4);
        bridge.handle_event(account, legacy, ts + 4);
        let err = execute_bot_command(&history, &bridge, &comms, media_command(chat, "LEGACY1")).await.unwrap_err();
        assert!(err.contains("send it again"), "{err}");
    }

    fn staged_path(history: &History, draft_id: &str) -> PathBuf {
        let path: String = history
            .db()
            .unwrap()
            .query_row("SELECT file_path FROM whatsapp_outbound_drafts WHERE id = ?1", [draft_id], |r| r.get(0))
            .unwrap();
        PathBuf::from(path)
    }

    fn draft_state(history: &History, draft_id: &str) -> (String, String, Option<String>) {
        history
            .db()
            .unwrap()
            .query_row(
                "SELECT status, body, error FROM whatsapp_outbound_drafts WHERE id = ?1",
                [draft_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn draft_with_a_file_sends_exactly_the_approved_copy() {
        let account = "acct-filedraft";
        let (_dir, history, factory, bridge) =
            setup_connected_fixture(account, "15550400001:1@s.whatsapp.net", "+15550400001").await;
        let mut comms = make_bot("Comms");
        let reader = make_bot("Reader");
        {
            let db = history.db().unwrap();
            seed_bot_session(&db, &mut comms, "launch-comms-1");
            set_grant(&db, account, "Comms", "read_draft", false);
            set_grant(&db, account, "Reader", "read", false);
        }
        let files = tempfile::tempdir().unwrap();
        let source = files.path().join("offer-v7.pdf");
        let bytes = b"%PDF-1.4\n%synthetic offer\n";
        fs::write(&source, bytes).unwrap();
        let chat = "15550400002@s.whatsapp.net";
        let draft = |body: &str| Command::Draft {
            account_id: None,
            chat_jid: chat.into(),
            recipient_name: Some("Alex".into()),
            body: body.into(),
            reply_to: None,
            mode: None,
            file_path: Some(source.to_str().unwrap().into()),
            filename: Some("offer.pdf".into()),
            as_voice_note: false,
        };
        let marker = "[document: offer.pdf, 26 B]";

        // The grant is checked before the file, and a protected file is refused.
        let err = execute_bot_command(&history, &bridge, &reader, draft("Hi")).await.unwrap_err();
        assert!(err.contains("Permission denied"), "{err}");
        let secret = Command::Draft {
            account_id: None,
            chat_jid: chat.into(),
            recipient_name: None,
            body: String::new(),
            reply_to: None,
            mode: None,
            file_path: Some(history.file().to_str().unwrap().into()),
            filename: None,
            as_voice_note: false,
        };
        let err = execute_bot_command(&history, &bridge, &comms, secret).await.unwrap_err();
        assert!(err.contains("blocked"), "{err}");

        // 1. The card names the file with its size, and the draft keeps its own private copy.
        let out: Value = serde_json::from_str(
            &execute_bot_command(&history, &bridge, &comms, draft("Here is the offer.")).await.unwrap(),
        )
        .unwrap();
        assert_eq!(out["status"], "pending");
        assert_eq!(out["attachment"]["file_name"], "offer.pdf");
        assert_eq!(out["attachment"]["size_bytes"], bytes.len());
        assert!(!out.to_string().contains("outbound-spool"));
        let sent_id = out["draft_id"].as_str().unwrap().to_owned();
        let (question, card_text): (String, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT c.question, j.text FROM bot_cards c JOIN journal j ON j.id = c.reply WHERE c.id = ?1",
                [out["card_id"].as_str().unwrap().parse::<i64>().unwrap()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(question.contains(marker), "{question}");
        assert!(card_text.contains(&format!("Here is the offer.\n{marker}\n")), "{card_text}");
        let copy = staged_path(&history, &sent_id);
        assert_eq!(fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_file(&source).unwrap();

        // 2. "Send it" delivers the copy with the caption alone, and the copy is gone afterwards.
        insert_person_message(&history.db().unwrap(), &comms, "Send it", now() + 10);
        let (_, ready) = run_card_life_tick(&history, now() + 20);
        assert_eq!(ready, vec![sent_id.clone()]);
        let worker = factory.clone();
        let responder = tokio::spawn(async move {
            let Some(WorkerCommand::Send { req_id, body, file_path, file_name, mimetype, media_kind, .. }) =
                worker.next_command("acct-filedraft").await
            else {
                panic!("expected a send");
            };
            let content = fs::read(file_path.unwrap()).unwrap();
            worker.emit(
                "acct-filedraft",
                WorkerEvent::SendResult { req_id, ok: true, msg_id: Some("wamid.offer".into()), error: None },
            );
            (body, content, file_name, mimetype, media_kind)
        });
        dispatch_card_approved_drafts(&history, &bridge, ready).await;
        let (body, content, file_name, mimetype, media_kind) = responder.await.unwrap();
        assert_eq!(body, "Here is the offer.");
        assert_eq!(content, bytes);
        assert_eq!(file_name.as_deref(), Some("offer.pdf"));
        assert_eq!(mimetype.as_deref(), Some("application/pdf"));
        assert_eq!(media_kind.as_deref(), Some("document"));
        assert_eq!(draft_state(&history, &sent_id).0, "sent");
        assert!(!copy.exists(), "a sent draft leaves no copy");
        let read = read_messages(&history, &bridge, &comms, chat).await;
        assert_eq!(read["messages"][0]["media_filename"], "offer.pdf");

        // 3. An edited caption keeps the file; an edit that drops the file line sends nothing.
        fs::write(&source, bytes).unwrap();
        let approve_edit = |out: &Value, text: String| bots::card_life::CardDraftApproval {
            card_id: out["card_id"].as_str().unwrap().parse().unwrap(),
            edited_body: Some(text),
            edited_to: None,
            edited_channel: None,
            original_to: None,
            original_channel: None,
        };
        let mut ids = Vec::new();
        for (caption, edit) in [("One", format!("Better words\n{marker}\n")), ("Two", "Only words".to_owned())] {
            let out: Value = serde_json::from_str(
                &execute_bot_command(&history, &bridge, &comms, draft(caption)).await.unwrap(),
            )
            .unwrap();
            let db = history.db().unwrap();
            stage_card_approved_draft(&db, now(), &approve_edit(&out, edit)).unwrap();
            ids.push(out["draft_id"].as_str().unwrap().to_owned());
        }
        assert_eq!(
            draft_state(&history, &ids[0]),
            ("approved".into(), format!("Better words\n{marker}"), None)
        );
        let (status, _, error) = draft_state(&history, &ids[1]);
        assert_eq!(status, "failed");
        assert!(error.unwrap().contains("no longer ends with its file line"));

        // 4. A copy that was changed after the approval is not sent.
        let changed = staged_path(&history, &ids[0]);
        fs::write(&changed, b"%PDF-1.4\n%synthetic OTHER\n").unwrap();
        dispatch_card_approved_drafts(&history, &bridge, vec![ids[0].clone()]).await;
        let (status, _, error) = draft_state(&history, &ids[0]);
        assert_eq!(status, "failed");
        assert!(error.unwrap().contains("was changed"));
        assert!(!changed.exists());

        // A long caption does not push the file out of the card's summary.
        let out: Value = serde_json::from_str(
            &execute_bot_command(&history, &bridge, &comms, draft(&"word ".repeat(60))).await.unwrap(),
        )
        .unwrap();
        let question: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT question FROM bot_cards WHERE id = ?1",
                [out["card_id"].as_str().unwrap().parse::<i64>().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(question.ends_with(marker), "{question}");

        // 5. Rejecting removes the copy. The sweep removes what is left of finished drafts, not of waiting ones.
        let mut ids = Vec::new();
        for caption in ["Three", "Four", "Five"] {
            let out: Value = serde_json::from_str(
                &execute_bot_command(&history, &bridge, &comms, draft(caption)).await.unwrap(),
            )
            .unwrap();
            ids.push(out["draft_id"].as_str().unwrap().to_owned());
        }
        let copies: Vec<PathBuf> = ids.iter().map(|id| staged_path(&history, id)).collect();
        reject_draft(&history, &ids[0], None, false).unwrap();
        assert!(!copies[0].exists() && copies[1].exists());
        history
            .db()
            .unwrap()
            .execute("UPDATE whatsapp_outbound_drafts SET status = 'cancelled' WHERE id = ?1", [&ids[1]])
            .unwrap();
        sweep_outbound_spool(&history, now());
        assert!(copies[1].exists(), "a recent copy may still be in use");
        sweep_outbound_spool(&history, now() + SPOOL_GRACE_MS + 60_000);
        assert!(!copies[1].exists() && copies[2].exists());
    }

    #[test]
    fn attachments_get_the_kind_whatsapp_can_show() {
        let (_dir, history) = test_history();
        let files = tempfile::tempdir().unwrap();
        let mut opus = b"OggS\x00\x02".to_vec();
        opus.extend([0u8; 22]);
        opus.extend(b"OpusHead\x01\x01");
        for (name, bytes) in [
            ("note.ogg", opus.as_slice()),
            ("vorbis.ogg", b"OggS\x00\x02 vorbis"),
            ("song.mp3", b"ID3\x04 song"),
            ("clip.mp4", b"\x00\x00\x00\x18ftypmp42 clip"),
            ("photo.png", b"\x89PNG\r\n\x1a\n photo"),
            ("anim.gif", b"GIF89a anim"),
        ] {
            fs::write(files.path().join(name), bytes).unwrap();
        }
        let stage = |name: &str, caption: &str, voice: bool| {
            let path = files.path().join(name);
            stage_attachment(&history, path.to_str().unwrap(), None, caption, voice)
                .map(|staged| (staged.attachment.media_type.clone(), staged.attachment.mimetype.clone()))
        };
        for (name, caption, voice, kind, mimetype) in [
            ("note.ogg", "", true, "voice", "audio/ogg; codecs=opus"),
            ("note.ogg", "", false, "audio", "audio/ogg; codecs=opus"),
            ("vorbis.ogg", "", false, "document", "audio/ogg"),
            ("song.mp3", "", false, "audio", "audio/mpeg"),
            ("song.mp3", "Listen", false, "document", "audio/mpeg"),
            ("clip.mp4", "Look", false, "video", "video/mp4"),
            ("photo.png", "Look", false, "image", "image/png"),
            ("anim.gif", "", false, "document", "image/gif"),
        ] {
            assert_eq!(stage(name, caption, voice).unwrap(), (kind.into(), mimetype.into()), "{name} {caption} {voice}");
        }
        assert!(stage("song.mp3", "", true).unwrap_err().contains("OGG/Opus"));
        assert!(stage("vorbis.ogg", "", true).unwrap_err().contains("OGG/Opus"));
        assert!(stage("note.ogg", "Hi", true).unwrap_err().contains("cannot carry text"));
        // Nothing that was refused or dropped stays behind.
        assert_eq!(fs::read_dir(outbound_spool_dir(&history).unwrap()).unwrap().count(), 0);

        assert_eq!(human_size(26), "26 B");
        assert_eq!(human_size(34 * 1024), "34 KB");
        assert_eq!(human_size(1_258_291), "1.2 MB");
    }

    #[test]
    fn file_arguments_in_cli_and_json_keep_text_only_callers_unchanged() {
        let text = parse_cli(&["draft".into(), "1555@s.whatsapp.net".into(), "Hello".into()]).unwrap();
        let wire = serde_json::to_value(&text).unwrap();
        for key in ["file_path", "filename", "as_voice_note"] {
            assert!(wire.get(key).is_none(), "{key} must not reach an older server: {wire}");
        }
        let old: Command = serde_json::from_value(json!({
            "tool": "draft", "chat_jid": "1555@s.whatsapp.net", "body": "Hello"
        }))
        .unwrap();
        assert_eq!(old, text);
        let named: Command = serde_json::from_value(json!({
            "tool": "send", "chat_jid": "1555@s.whatsapp.net", "file_path": "/tmp/a.pdf", "file_name": "b.pdf"
        }))
        .unwrap();
        assert!(matches!(named, Command::Send { filename: Some(ref name), as_voice_note: false, .. } if name == "b.pdf"));

        let mut voice = parse_cli(&[
            "draft".into(), "1555@s.whatsapp.net".into(), "--file".into(), "note.ogg".into(), "--voice-note".into(),
        ])
        .unwrap();
        resolve_cli_command_paths_with_cwd(&mut voice, FsPath::new("/work")).unwrap();
        assert!(matches!(
            voice,
            Command::Draft { file_path: Some(ref path), as_voice_note: true, ref body, .. }
                if path == "/work/note.ogg" && body.is_empty()
        ));
        assert_eq!(
            parse_cli(&["media".into(), "1555@s.whatsapp.net".into(), "3EB0".into()]).unwrap(),
            media_command("1555@s.whatsapp.net", "3EB0")
        );
        for bad in [
            vec!["media", "1555@s.whatsapp.net"],
            vec!["draft", "1555@s.whatsapp.net"],
            vec!["draft", "1555@s.whatsapp.net", "Hello", "--voice-note"],
            vec!["send", "1555@s.whatsapp.net", "Hello", "--voice-note"],
        ] {
            let args: Vec<String> = bad.iter().map(|arg| (*arg).to_owned()).collect();
            assert!(parse_cli(&args).is_err(), "{bad:?}");
        }
    }
}
