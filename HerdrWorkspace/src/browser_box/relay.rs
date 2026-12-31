//! The agent's browser tool: `swarmhub-herdr mcp-browser` pipes the agent's MCP stdio to the
//! bridge's `browser.sock`, and the bridge relays it to the bot's box (Playwright MCP).

use super::{
    Boxes, ChromeTool, Service,
    chrome::{self, Mode},
};
use crate::Workspace;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    fs,
    future::Future,
    io::{self, Read as _},
    os::fd::{AsRawFd, RawFd},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::SocketAddr,
    },
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, Interest, ReadBuf, unix::AsyncFd},
    net::{UnixListener, UnixStream, unix},
    sync::{Semaphore, mpsc},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout, timeout_at},
};

/// The longest JSON-RPC line either way (screenshots travel inline).
const LINE_LIMIT: usize = 4 * 1024 * 1024;
/// The first line, `{"launch":"<key>"}`, is short and comes at once.
const HELLO_LIMIT: usize = 256;
const HELLO_WAIT: Duration = Duration::from_secs(3);
/// Browser sessions live as long as their agent, so this is far above the helpers' 8.
const SESSIONS: usize = 32;
/// How long a restarted box may take to answer the replayed `initialize`.
const REPLAY_WAIT: Duration = Duration::from_secs(30);

/// How much of a too-long line is kept to find the id of the request it answers.
const TOO_LONG_HEAD: usize = 1024;
/// How much more of a too-long line is read to find its end.
const TOO_LONG_SCAN: usize = 64 * 1024 * 1024;
/// Protocol versions answered locally; the second is used when the client asks for another.
const PROTOCOLS: [&str; 4] = ["2025-06-18", "2025-03-26", "2024-11-05", "2025-11-25"];

const STOPPED: &str = "The browser box stopped during this call; try again.";
const TOO_LARGE: &str = "The browser's answer was too large (over 4 MiB); ask for a smaller screenshot or a snapshot instead.";
pub(super) const HELPERS: &str = "Helpers have no browser yet.";
pub(super) const REVIEW_HELPER: &str = "Review helpers do not have browser access.";
pub(super) const NOT_A_BOT: &str = "This session does not belong to a SwarmHub bot.";
const PAUSED: &str = "The person has taken over the browser. Wait, or ask them to hand it back.";
/// The tool a bot ends the person's take-over with, added to the box's own tools.
const TAKE_BACK: &str = "browser_take_back";
/// The tool a bot holds the Browser Box with while waiting for the person to act (before Take Control).
const HAND_TO_PERSON: &str = "browser_hand_to_person";
/// Safe MCP tool returning a current RFC 6238 TOTP code without exposing the underlying seed secret.
const TOTP_CODE: &str = "browser_totp_code";
/// Read-only MCP tool listing stored virtual WebAuthn passkeys (non-secret metadata only).
const PASSKEYS_LIST: &str = "browser_passkeys_list";
/// Non-blocking MCP tool arming a one-shot 2FA / page-change watcher on the Browser Box.
const WATCH_PAGE: &str = "browser_watch_page";
/// MCP tool cancelling an active Browser Box page-change watcher.
const WATCH_CANCEL: &str = "browser_watch_cancel";
/// Blind password generator: generates CSPRNG password, saves into Vault, fills visible password inputs.
const GENERATE_PASSWORD: &str = "browser_generate_password";
/// Blind Vault secret filler: fills an authorized Vault secret into visible password inputs.
const FILL_VAULT_SECRET: &str = "browser_fill_vault_secret";
/// Tool: make a key at a site and put it into Vault unseen.
const VAULT_CAPTURE: &str = "browser_vault_capture";
/// Card fill for one approved purchase (`card_fill`).
const FILL_VAULT_CARD: &str = "browser_fill_vault_card";
const NO_VAULT_CAPTURE_CHROME: &str =
    "browser_vault_capture is only available in Browser Box. In the person's own Chrome the key would be shown to you.";
const TOOK_BACK: &str = "You have the browser again; the person's take-over ended and they were told.";
const WAITING_CLEARED: &str = "You have the browser again; the waiting-for-person hold ended.";
const NOT_TAKEN: &str = "Nobody has taken over the browser; it is yours.";
const NO_HAND_TO_PERSON_CHROME: &str =
    "browser_hand_to_person is only available in Browser Box (in Chrome mode, the person uses Chrome directly and can toggle Pause).";
const NO_WATCH_CHROME: &str =
    "browser_watch_page and browser_watch_cancel are only available in Browser Box (in Chrome mode, Chrome extension handles Pause/Resume directly).";
const NO_VAULT_FILL_CHROME: &str =
    "browser_generate_password and browser_fill_vault_secret are only available in Browser Box.";
/// An answer that could not be checked for imported passwords (`secrets::Redacted::Unreadable`).
const HIDDEN: &str = "[answer hidden: could not check it for passwords]";
/// Tools the box has but the agent is not offered: raw Playwright code could read and pass on anything.
const NOT_OFFERED: [&str; 1] = ["browser_run_code_unsafe"];
const REFUSED_TOOL: &str = "This browser tool is not offered here.";
const FILE_UPLOAD: &str = "browser_file_upload";
const STAGE_FILE: &str = "browser_stage_file";
const NO_STAGE_CHROME: &str =
    "browser_stage_file is only available in Browser Box (staging into /files does not apply to the person's Chrome).";

/// The extra tool every tool list carries: ending the person's take-over when they ask the bot to go on,
/// or releasing an unowned waiting-for-person soft hold when the person never clicked Take Control.
fn take_back_tool() -> Value {
    json!({"name": TAKE_BACK,
        "description": "End the person's take-over of your browser (Desktop tab) when they asked you to carry on, or release an unowned waiting-for-person hold when the person never clicked Take Control. A browser action after the person wrote to you does this by itself.",
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        "annotations": {"title": "Take the browser back", "readOnlyHint": false}})
}

/// Soft waiting-for-person lock so inter-bot tasks cannot yank tabs away before the person clicks Take Control.
fn hand_to_person_tool() -> Value {
    json!({
        "name": HAND_TO_PERSON,
        "description": "Hold the Browser Box for the person while waiting for them to act (for example phone 2FA, push approval, 3DS, CAPTCHA, or login), preventing other tasks from switching tabs or mutating the browser before they click Take Control (read-only browser_snapshot, browser_take_screenshot, browser_find, and browser_tabs list remain allowed while Take Control is not active). By default (watch_for_change: true), also arms an automatic page-change watcher so if the person approves on their phone without clicking Take Control, Browser Box automatically releases this waiting hold on a positive settled page transition (URL, title, reload, SPA content, or iframe change) and wakes you to continue immediately. The hold auto-expires after 15 minutes if the person has not clicked Take Control, or clears earlier when they reply or hand back. If they click Take Control, auto-wake pauses and all browser tools are blocked until they hand back.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "reason": {
                    "type": "string",
                    "description": "Optional short description of what the person needs to do and what to resume afterward (e.g. '2FA verification on phone — continue checkout')."
                },
                "tab_index": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional 0-based index of the tab prepared for the person."
                },
                "watch_for_change": {
                    "type": "boolean",
                    "default": true,
                    "description": "Optional boolean (default true): automatically watch the tab for a URL/page/SPA/iframe transition (such as phone 2FA/push approval) and release the hold + wake you if the person does not click Take Control. Set false to disable auto-watching."
                }
            },
            "additionalProperties": false
        },
        "annotations": {
            "title": "Hand browser to person",
            "readOnlyHint": false,
            "destructiveHint": false,
            "openWorldHint": false
        }
    })
}

/// The extra relay-local tool for copying a file from the bot's workspace into persistent Browser Box `/files`.
fn stage_file_tool() -> Value {
    json!({
        "name": STAGE_FILE,
        "description": "Copy a regular file from your own workspace folder into persistent Browser Box storage (/files/<name>) with proper ownership and quota enforcement (overwrites any existing /files/<name>). Returns JSON with name, /files/<name> path, size in bytes, and modified_ms so the file can be reused by browser_file_upload, browser_drop, or across multiple forms without raw docker cp.",
        "inputSchema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to a regular file inside your own workspace folder (absolute or relative to your workspace root)."
                },
                "name": {
                    "type": "string",
                    "description": "Optional destination filename inside /files (defaults to the source file's basename; must be a plain filename with no path separators)."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        },
        "annotations": {
            "title": "Stage file into Browser Box",
            "readOnlyHint": false,
            "destructiveHint": false,
            "openWorldHint": false
        }
    })
}

fn totp_code_tool() -> Value {
    json!({"name": TOTP_CODE,
        "description": "Get the current time-based 2FA (TOTP) verification code for a configured site/account in this Browser Box without revealing the secret seed.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "issuer_or_id": {
                    "type": "string",
                    "description": "Issuer, account, or TOTP entry id to match (optional if only one 2FA key is configured, or omit to list available labels)."
                }
            },
            "additionalProperties": false
        },
        "annotations": {"title": "Get 2FA (TOTP) code", "readOnlyHint": true}})
}

fn passkeys_list_tool() -> Value {
    json!({
        "name": PASSKEYS_LIST,
        "description": "List stored WebAuthn passkeys for this Browser Box (non-secret metadata only: rpId, userName, signCount, createdAtMs, lastUsedAtMs; never privateKey). Browser Box AUTOMATICALLY attaches a persistent CTAP2 virtual WebAuthn authenticator to every tab: passkeys registered on Google, GitHub, Stripe, and other sites are persisted encrypted and automatically replayed on future sign-ins without touching a phone or hardware key.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "rp_id": {
                    "type": "string",
                    "description": "Optional relying party domain filter (e.g. 'github.com', 'google.com', or 'stripe.com'; case-insensitive match)."
                }
            },
            "additionalProperties": false
        },
        "annotations": {
            "title": "List WebAuthn passkeys",
            "readOnlyHint": true,
            "destructiveHint": false,
            "openWorldHint": false
        }
    })
}

fn watch_page_tool() -> Value {
    json!({
        "name": WATCH_PAGE,
        "description": "Non-blocking: arm a one-shot page-change watcher on the active Browser Box tab (e.g. while waiting for the person to approve 2FA, push notification, passkey, or 3DS on their phone) and return immediately so you can end your turn. Browser Box will automatically wake you once the condition triggers and settles. With no explicit URL/text conditions, wakes on URL change, settled title change, full-page reload (on_reload defaults to true), settled SPA content/iframe change (on_dom_change defaults to true), or watched popup close. Pauses automatically if the person clicks Take Control, and cancels automatically on manual Hand Back, human reply, box stop, or any mutating browser action.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "reason": {
                    "type": "string",
                    "description": "Recommended short note of what you are waiting for and what to do when woken (e.g. 'Waiting for phone 2FA approval — continue Stripe checkout')."
                },
                "url_contains": {
                    "type": "string",
                    "description": "Optional case-insensitive substring that the watched tab URL must contain to trigger."
                },
                "url_not_contains": {
                    "type": "string",
                    "description": "Optional case-insensitive substring that must no longer appear in the watched tab URL (e.g. '/challenge' or 'two-factor')."
                },
                "text_appears": {
                    "type": "string",
                    "description": "Optional case-insensitive substring that must appear in visible page text to trigger."
                },
                "text_gone": {
                    "type": "string",
                    "description": "Optional case-insensitive substring that must disappear from visible page text (e.g. 'Check your phone' or 'Approve')."
                },
                "on_reload": {
                    "type": "boolean",
                    "description": "Optional boolean: wake on same-URL full-page reload / document navigation. Defaults to true when no narrower explicit filter (url_contains, url_not_contains, text_appears, text_gone) is set, and false when an explicit filter is set unless explicitly overridden."
                },
                "on_dom_change": {
                    "type": "boolean",
                    "description": "Optional boolean: wake on same-URL settled SPA content-hash or visible iframe changes (countdown timers and form input values are ignored). Defaults to true when no narrower explicit filter (url_contains, url_not_contains, text_appears, text_gone) is set, and false when an explicit filter is set unless explicitly overridden."
                },
                "timeout_seconds": {
                    "type": "integer",
                    "minimum": 15,
                    "maximum": 1800,
                    "default": 600,
                    "description": "Optional auto-expiry timeout in seconds (default 600, clamped to 15..=1800)."
                },
                "notify_on_timeout": {
                    "type": "boolean",
                    "default": false,
                    "description": "Optional boolean (default false): if true, wake you when the watch times out without triggering."
                },
                "tab_index": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional 0-based index of the tab to watch (defaults to the active tab)."
                }
            },
            "additionalProperties": false
        },
        "annotations": {
            "title": "Watch browser page for change",
            "readOnlyHint": true,
            "destructiveHint": false,
            "openWorldHint": false
        }
    })
}

fn watch_cancel_tool() -> Value {
    json!({
        "name": WATCH_CANCEL,
        "description": "Cancel any active Browser Box page-change watcher armed by browser_watch_page or browser_hand_to_person.",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": false
        },
        "annotations": {
            "title": "Cancel browser page watcher",
            "readOnlyHint": true,
            "destructiveHint": false,
            "openWorldHint": false
        }
    })
}

fn generate_password_tool() -> Value {
    json!({
        "name": GENERATE_PASSWORD,
        "description": "Generate a cryptographically strong password server-side, save it directly into SwarmHub Vault under vault_name without granting bot plaintext read access, and blindly fill verified visible <input type=\"password\"> field(s) on the current page (by default all visible empty password fields such as Password and Confirm Password). Never reveals or logs the password. Fails closed if Vault is locked/unavailable or if vault_name already exists.",
        "inputSchema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "vault_name": {
                    "type": "string",
                    "description": "Required unique Vault secret name (1–80 ASCII letters, numbers, spaces, dots, dashes, or underscores, e.g. 'MINTEGRAL_DEV_PASSWORD'). Fails closed if an entry with this name already exists."
                },
                "length": {
                    "type": "integer",
                    "minimum": 12,
                    "maximum": 64,
                    "default": 20,
                    "description": "Optional password length (default 20, clamped to 12..64)."
                },
                "require_upper": {
                    "type": "boolean",
                    "default": true,
                    "description": "Optional boolean (default true): require at least one uppercase ASCII letter (A–Z)."
                },
                "require_lower": {
                    "type": "boolean",
                    "default": true,
                    "description": "Optional boolean (default true): require at least one lowercase ASCII letter (a–z)."
                },
                "require_digit": {
                    "type": "boolean",
                    "default": true,
                    "description": "Optional boolean (default true): require at least one ASCII digit (0–9)."
                },
                "require_symbol": {
                    "type": "boolean",
                    "default": true,
                    "description": "Optional boolean (default true): require at least one symbol character."
                },
                "symbols": {
                    "type": "string",
                    "description": "Optional custom allowed symbol alphabet (printable non-whitespace ASCII, e.g. '!@#$%^&*')."
                },
                "refs": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional element targets (CSS selector, id, name, aria-ref, or 0-based index) restricted strictly to visible <input type=\"password\"> fields. Omit to fill all visible empty password inputs on the current page."
                },
                "tab_index": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional 0-based tab index to target (defaults to the active tab)."
                }
            },
            "required": ["vault_name"],
            "additionalProperties": false
        },
        "annotations": {
            "title": "Generate and blindly fill Vault password",
            "readOnlyHint": false,
            "destructiveHint": false,
            "openWorldHint": false
        }
    })
}

fn fill_vault_secret_tool() -> Value {
    json!({
        "name": FILL_VAULT_SECRET,
        "description": "Blindly fill an authorized SwarmHub Vault secret into verified visible <input type=\"password\"> field(s) on the current page without ever revealing or logging the secret. Requires an active Vault grant or approved request for this bot and vault_name.",
        "inputSchema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "vault_name": {
                    "type": "string",
                    "description": "Required Vault secret name that this bot is authorized to use."
                },
                "ref": {
                    "type": "string",
                    "description": "Optional single target (CSS selector, id, name, aria-ref, or 0-based index) of a visible <input type=\"password\"> field."
                },
                "refs": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of targets (CSS selectors, ids, names, aria-refs, or 0-based indices) restricted strictly to visible <input type=\"password\"> fields. Omit ref/refs to fill visible password field(s) on the current page."
                },
                "tab_index": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional 0-based tab index to target (defaults to the active tab)."
                }
            },
            "required": ["vault_name"],
            "additionalProperties": false
        },
        "annotations": {
            "title": "Blindly fill authorized Vault secret",
            "readOnlyHint": false,
            "destructiveHint": false,
            "openWorldHint": false
        }
    })
}

fn fill_vault_card_tool() -> Value {
    let tools: Value = serde_json::from_str(include_str!("tools.json")).unwrap_or_default();
    let list = tools.get("tools").unwrap_or(&tools);
    list.as_array().into_iter().flatten().find(|tool| tool["name"] == FILL_VAULT_CARD).cloned().unwrap_or_default()
}

fn vault_capture_tool() -> Value {
    json!({
        "name": VAULT_CAPTURE,
        "description": "Make an API key or token at a website and put it into SwarmHub Vault without anyone seeing it. Use this when the person asks for a key that a site shows once, instead of giving them steps. First fill in the form (key name, scopes) with the ordinary tools, but do NOT press the button that creates or reveals the key: give that button as 'press'. The server presses it, reads the new key itself and answers only with its length. The person then gets one card that saves the key and lets one bot use it, and that bot is woken with the result. If a key is already on the page, give only 'target'. If the site needs its Copy button, give that as 'press'. One key per call.",
        "inputSchema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "New Vault name, such as SERVICE_API_KEY (letters, digits, underscores). A name that is already in Vault is refused." },
                "for_bot": { "type": "string", "description": "The one bot that may use the key if the person agrees. Defaults to you." },
                "label": { "type": "string", "description": "Short title for the person's card." },
                "description": { "type": "string", "description": "What the key is for and what it may do. The person reads it. Never put a secret here." },
                "press": { "type": "string", "description": "The button that creates, reveals or copies the key: a CSS selector, an element id, a name or the button's exact text. Snapshot refs such as e12 do not work here." },
                "target": { "type": "string", "description": "The element that holds the key, or will hold it after the press: a CSS selector, an element id or a name. Needed only when the key is already shown or more than one new text appears." },
                "wait_seconds": { "type": "integer", "minimum": 1, "maximum": super::vault_capture::WAIT_MOST, "description": "How long to wait for the key after the press (default 20)." },
                "tab_index": { "type": "integer", "minimum": 0, "description": "Optional 0-based tab index (defaults to the active tab)." }
            },
            "required": ["name", "label", "description"],
            "additionalProperties": false
        },
        "annotations": {
            "title": "Capture a new key into Vault",
            "readOnlyHint": false,
            "destructiveHint": false,
            "openWorldHint": true
        }
    })
}

/// A `tools/list` result as the agent sees it: without the tools not offered, with `browser_take_back`,
/// `browser_hand_to_person`, `browser_stage_file`, `browser_totp_code`, `browser_passkeys_list`,
/// `browser_watch_page`, `browser_watch_cancel`, `browser_generate_password`, `browser_fill_vault_secret`, and
/// `browser_vault_capture` (once each).
fn with_take_back(mut result: Value) -> Value {
    if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| !NOT_OFFERED.iter().any(|name| tool["name"] == *name));
        if !tools.iter().any(|tool| tool["name"] == TAKE_BACK) {
            tools.push(take_back_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == HAND_TO_PERSON) {
            tools.push(hand_to_person_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == STAGE_FILE) {
            tools.push(stage_file_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == TOTP_CODE) {
            tools.push(totp_code_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == PASSKEYS_LIST) {
            tools.push(passkeys_list_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == WATCH_PAGE) {
            tools.push(watch_page_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == WATCH_CANCEL) {
            tools.push(watch_cancel_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == GENERATE_PASSWORD) {
            tools.push(generate_password_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == FILL_VAULT_SECRET) {
            tools.push(fill_vault_secret_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == FILL_VAULT_CARD) {
            tools.push(fill_vault_card_tool());
        }
        if !tools.iter().any(|tool| tool["name"] == VAULT_CAPTURE) {
            tools.push(vault_capture_tool());
        }
    }
    result
}

const NO_WORKSPACE: &str = "The SwarmHub workspace is not running, so the browser is unavailable.";
const NO_ANSWER: &str = "The SwarmHub workspace did not answer the browser tool.";
/// Every call's answer while the server's switch is off; the tool stays registered, so turning it on is enough.
pub(crate) const TOOL_OFF: &str =
    "Browser Box is off on this server. Turn it on in the SwarmHub app: Settings → Servers → Browser Box.";
/// The tools of the box's Playwright MCP (the version in `browser-box/Dockerfile`), listed while no box has
/// answered `tools/list` yet, so the agent sees its browser immediately without cold-booting a box.
const KNOWN_TOOLS: &str = include_str!("tools.json");

/// Who a launch key belongs to: the bot's id, or the refusal to send.
pub(super) type Lookup = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

const DISCOVERY: &str = "browser-relay-endpoint";
const SHORT_PREFIX: &str = "swarmhub-relay-";
const SHORT_RANDOM_LEN: usize = 16;

fn journal_dir(journal: &Path) -> io::Result<PathBuf> {
    let dir = journal.parent().ok_or_else(|| io::Error::other("Journal has no parent directory"))?.canonicalize()?;
    let metadata = fs::metadata(&dir)?;
    if !metadata.is_dir() || metadata.uid() != service_uid() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::other("Browser relay requires a service-owned journal directory without group or other write access"));
    }
    Ok(dir)
}

fn local_socket(dir: &Path) -> Option<PathBuf> {
    let path = dir.join("browser-relay/browser.sock");
    SocketAddr::from_pathname(&path).ok().map(|_| path)
}

fn trusted_tmp() -> io::Result<PathBuf> {
    let tmp = Path::new("/tmp").canonicalize()?;
    let metadata = fs::metadata(&tmp)?;
    if !metadata.is_dir() || metadata.uid() != 0 || (metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0) {
        return Err(io::Error::other("Browser relay requires a trusted system temporary directory"));
    }
    Ok(tmp)
}

fn short_dir(pointer: &Path, tmp: &Path) -> io::Result<PathBuf> {
    let metadata = fs::symlink_metadata(pointer)?;
    if !metadata.is_symlink() || metadata.uid() != service_uid() {
        return Err(io::Error::other("Invalid browser relay discovery entry"));
    }
    // Read the entry as data. Only an immediate child of the trusted temp directory is eligible.
    let dir = fs::read_link(pointer)?;
    if dir.parent() != Some(tmp) || !dir.file_name().and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(SHORT_PREFIX))
        .is_some_and(|suffix| suffix.len() == SHORT_RANDOM_LEN && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(io::Error::other("Invalid browser relay endpoint"));
    }
    Ok(dir)
}

fn socket_path(journal: &Path) -> io::Result<PathBuf> {
    let dir = journal_dir(journal)?;
    if let Some(socket) = local_socket(&dir) {
        return Ok(socket);
    }
    let socket = short_dir(&dir.join(DISCOVERY), &trusted_tmp()?)?.join("s");
    SocketAddr::from_pathname(&socket)?;
    Ok(socket)
}

fn service_uid() -> u32 {
    // SAFETY: geteuid returns the service account's effective UID.
    unsafe { libc::geteuid() }
}

fn private_dir(dir: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.is_dir() || metadata.uid() != service_uid() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other("Browser relay directory must be owned by the service account with no group or other access"));
    }
    Ok(metadata)
}

// MARK: The agent's side (`swarmhub-herdr mcp-browser`)

/// The MCP server agents start for the browser: pipes stdin and stdout through `browser.sock`.
/// Prints nothing of its own on stdout; a refusal goes to stderr and the exit code is 1.
/// Async deadlines bound socket waits. Filesystem discovery, peer credential syscalls, direct
/// stdin reads and synchronous stdout writes/flushes cannot be preempted by a Tokio timer.
/// A stalled filesystem or a blocked stdio consumer can therefore exceed the wall-clock budget.
pub(crate) async fn client() -> Result<(), Box<dyn Error>> {
    let (journal, key) = crate::agent::session()?;
    let input = ClientInput::new()?;
    let result = run_client_at(|| socket_path(&journal), &key, input, io::stdout(), RETRY_FOR).await;
    if let Err(why) = result {
        eprintln!("{why}");
        std::process::exit(1);
    }
    Ok(())
}

fn fd_flags(raw: RawFd) -> io::Result<libc::c_int> {
    loop {
        // SAFETY: `raw` is a live file descriptor owned or borrowed by the caller.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if flags < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(flags);
    }
}

fn set_fd_flags(raw: RawFd, flags: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: `raw` is a live file descriptor owned or borrowed by the caller.
        if unsafe { libc::fcntl(raw, libc::F_SETFL, flags) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(());
    }
}

fn read_fd(raw: RawFd, buf: &mut ReadBuf<'_>) -> io::Result<usize> {
    let bytes = buf.initialize_unfilled();
    loop {
        // SAFETY: `raw` is owned or borrowed by `ClientInput` for this call, and `bytes`
        // is a valid writable buffer of length `bytes.len()`.
        let n = unsafe { libc::read(raw, bytes.as_mut_ptr().cast(), bytes.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(n as usize);
    }
}

enum ClientInputState<F: AsRawFd> {
    Async {
        fd: AsyncFd<F>,
        restore_flags: Option<libc::c_int>,
    },
    Blocking(F),
}

/// Stdin has one reader. Read directly after readiness with `O_NONBLOCK` so there is no
/// blocking stdin worker left behind when the relay refuses the session or the retry budget expires.
struct ClientInput<F: AsRawFd = io::Stdin>(Option<ClientInputState<F>>);

impl ClientInput<io::Stdin> {
    fn new() -> io::Result<Self> {
        Self::from_fd(io::stdin())
    }
}

impl<F: AsRawFd> ClientInput<F> {
    fn from_fd(fd: F) -> io::Result<Self> {
        let raw = fd.as_raw_fd();
        let flags = fd_flags(raw)?;
        let restore_flags = if flags & libc::O_NONBLOCK == 0 {
            set_fd_flags(raw, flags | libc::O_NONBLOCK)?;
            Some(flags)
        } else {
            None
        };
        // SAFETY: `fd` stays open and exclusively owned inside `AsyncFd` until `into_inner()`
        // deregisters it in `Drop` before `fd` is dropped.
        match unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) } {
            Ok(fd) => Ok(Self(Some(ClientInputState::Async { fd, restore_flags }))),
            Err(err) => {
                let (fd, why) = err.into_parts();
                if let Some(original) = restore_flags {
                    let _ = set_fd_flags(fd.as_raw_fd(), original);
                }
                // Regular files and /dev/null can be read directly when the poller rejects them.
                if why.raw_os_error() == Some(libc::EPERM) {
                    Ok(Self(Some(ClientInputState::Blocking(fd))))
                } else {
                    Err(why)
                }
            }
        }
    }
}

impl<F: AsRawFd> Drop for ClientInput<F> {
    fn drop(&mut self) {
        if let Some(ClientInputState::Async { fd, restore_flags }) = self.0.take() {
            // Deregister from the reactor before restoring flags and closing `inner`.
            let inner = fd.into_inner();
            if let Some(original) = restore_flags {
                let _ = set_fd_flags(inner.as_raw_fd(), original);
            }
        }
    }
}

impl<F: AsRawFd> AsyncRead for ClientInput<F> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let n = match self.0.as_ref().expect("ClientInput state present until Drop") {
            ClientInputState::Async { fd, .. } => {
                let raw = fd.as_raw_fd();
                loop {
                    let mut ready = std::task::ready!(fd.poll_read_ready(cx))?;
                    match ready.try_io(|_| read_fd(raw, buf)) {
                        Ok(result) => break result?,
                        Err(_would_block) => continue,
                    }
                }
            }
            ClientInputState::Blocking(fd) => read_fd(fd.as_raw_fd(), buf)?,
        };
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

/// Discovery and consecutive reconnects share a budget until queued writes make progress.
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MOST: Duration = Duration::from_secs(5);
const RETRY_FOR: Duration = Duration::from_secs(120);
// A fixed window leaves time for an in-flight call after stdin closes.
const REPLY_DRAIN: Duration = Duration::from_secs(30);
const DRAIN_EXPIRED: &str = "The browser relay timed out draining replies after stdin closed.";
const UNSENT: &str = "The browser relay timed out sending queued input.";
const RESTARTED: &str = "The bridge restarted during this call; try again.";

#[derive(Default)]
struct ClientState {
    waiting: VecDeque<Vec<u8>>,
    input_line: Vec<u8>,
    initialize: Option<Value>,
    initialized: Option<Value>,
    pending: HashMap<String, (Value, String)>,
    discovered: bool,
    input_done: bool,
    incomplete_write: bool,
}

impl ClientState {
    fn receive(&mut self, read: usize) {
        if !self.input_line.is_empty() {
            self.waiting.push_back(std::mem::take(&mut self.input_line));
        }
        if read == 0 {
            self.input_done = true;
        }
    }

    fn request(line: &[u8]) -> Option<(Value, String)> {
        let message: Value = serde_json::from_slice(line).ok()?;
        let method = message.get("method")?.as_str()?;
        let id = message.get("id").filter(|id| !id.is_null())?;
        Some((id.clone(), method.to_string()))
    }

    fn sending(&mut self, line: &[u8]) {
        if let Some((id, method)) = Self::request(line) {
            self.pending.insert(id.to_string(), (id, method));
        }
    }

    fn sent(&mut self, line: &[u8]) {
        if let Ok(message) = serde_json::from_slice::<Value>(line) {
            match message["method"].as_str() {
                Some("initialize") => self.initialize = Some(message),
                Some("notifications/initialized") => self.initialized = Some(message),
                _ => {}
            }
        }
    }
}

enum Opened {
    Refused(String),
    Unreachable(String),
}

#[cfg(target_os = "linux")]
fn server_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of_val(&credentials) as libc::socklen_t;
    // SAFETY: the connected socket is borrowed and both output buffers are valid.
    let result = unsafe {
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(), &mut len)
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of_val(&credentials) {
        return Err(io::Error::other("Incomplete browser relay peer credentials"));
    }
    Ok(credentials.uid)
}

#[cfg(target_os = "macos")]
fn server_uid(stream: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the connected socket is borrowed and both output pointers are valid.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0 {
        Ok(uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

type ClientBridge = BufReader<UnixStream>;

fn before_deadline(deadline: Instant, why: &str) -> Result<(), Opened> {
    if Instant::now() >= deadline {
        return Err(Opened::Unreachable(why.into()));
    }
    Ok(())
}

/// Connects to `browser.sock` and passes the hello; the reader is positioned after the `ok` line.
async fn open_bridge(socket: &Path, key: &str, deadline: Instant) -> Result<ClientBridge, Opened> {
    let dir = socket.parent().expect("relay socket has a directory");
    private_dir(dir).map_err(|_| Opened::Unreachable(NO_WORKSPACE.into()))?;
    if !fs::symlink_metadata(socket).is_ok_and(|meta| {
        meta.file_type().is_socket() && meta.uid() == service_uid() && meta.mode() & 0o077 == 0
    }) {
        return Err(Opened::Unreachable(NO_WORKSPACE.into()));
    }
    before_deadline(deadline, NO_WORKSPACE)?;
    let stream = UnixStream::connect(socket).await.map_err(|_| Opened::Unreachable(NO_WORKSPACE.into()))?;
    bridge_hello(stream, service_uid(), key, deadline).await
}

async fn bridge_hello(stream: UnixStream, expected_uid: u32, key: &str, deadline: Instant) -> Result<ClientBridge, Opened> {
    before_deadline(deadline, NO_ANSWER)?;
    let verified = server_uid(&stream).is_ok_and(|uid| uid == expected_uid);
    before_deadline(deadline, NO_ANSWER)?;
    if !verified {
        return Err(Opened::Refused("Could not verify the browser relay's service account.".into()));
    }
    let hello = line_of(&json!({ "launch": key }));
    let mut reader = BufReader::new(stream);
    before_deadline(deadline, NO_ANSWER)?;
    reader.write_all(&hello).await.map_err(|_| Opened::Unreachable(NO_ANSWER.into()))?;
    before_deadline(deadline, NO_ANSWER)?;
    let mut first = Vec::new();
    (&mut reader).take(4096).read_until(b'\n', &mut first).await
        .map_err(|_| Opened::Unreachable(NO_ANSWER.into()))?;
    before_deadline(deadline, NO_ANSWER)?;
    if first.last() != Some(&b'\n') {
        return Err(Opened::Unreachable(NO_ANSWER.into()));
    }
    let first: Value = serde_json::from_slice(&first).map_err(|_| Opened::Unreachable(NO_ANSWER.into()))?;
    if let Some(refused) = first["refused"].as_str() {
        return Err(Opened::Refused(refused.to_string()));
    }
    if first["ok"] != true {
        return Err(Opened::Unreachable(NO_ANSWER.into()));
    }
    Ok(reader)
}

fn line_of(message: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(message).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

enum Connection {
    Ready(ClientBridge),
    End,
    TimedOut(String),
}

/// Read stdin during both backoff and handshake. Unsent lines stay in order through a
/// reconnect. An EOF with no queued input ends discovery immediately.
async fn connect_with_retry(
    resolve: &impl Fn() -> io::Result<PathBuf>,
    key: &str,
    input: &mut (impl AsyncBufRead + Unpin),
    state: &mut ClientState,
    opening: &[u8],
    mut pause: Duration,
    deadline: Instant,
) -> Result<Connection, String> {
    let retry = async {
        let mut why = NO_WORKSPACE.to_string();
        loop {
            let next = Instant::now() + pause;
            if next >= deadline {
                sleep_until(deadline).await;
                return Ok(Connection::TimedOut(why));
            }
            sleep_until(next).await;
            if Instant::now() >= deadline {
                return Ok(Connection::TimedOut(why));
            }
            let attempt = async {
                let socket = resolve().map_err(|_| Opened::Unreachable(NO_WORKSPACE.into()))?;
                before_deadline(deadline, NO_WORKSPACE)?;
                let mut bridge = open_bridge(&socket, key, deadline).await?;
                before_deadline(deadline, NO_ANSWER)?;
                bridge.write_all(opening).await.map_err(|_| Opened::Unreachable(NO_ANSWER.into()))?;
                before_deadline(deadline, NO_ANSWER)?;
                Ok(bridge)
            };
            let result = tokio::select! {
                biased;
                _ = sleep_until(deadline) => return Ok(Connection::TimedOut(NO_ANSWER.into())),
                result = attempt => result,
            };
            match result {
                Ok(bridge) => return Ok(Connection::Ready(bridge)),
                Err(Opened::Refused(refused)) => return Err(refused),
                Err(Opened::Unreachable(unreachable)) => why = unreachable,
            }
            pause = (pause * 2).clamp(RETRY_FIRST, RETRY_MOST);
        }
    };
    tokio::pin!(retry);
    loop {
        if state.input_done && state.waiting.is_empty() {
            return Ok(Connection::End);
        }
        tokio::select! {
            read = input.read_until(b'\n', &mut state.input_line), if !state.input_done => state.receive(read.map_err(|why| why.to_string())?),
            result = &mut retry => return result,
        }
    }
}

/// Pipe the accepted connection until it closes. Keep partly read lines across polls and
/// reconnects, and report a request whose write was attempted as lost if the bridge closes.
async fn relay_client(
    bridge: ClientBridge,
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut impl io::Write,
    state: &mut ClientState,
    mut replay_id: Option<Value>,
    recovery: &mut Option<Instant>,
) -> Result<(), String> {
    let (read, mut write) = tokio::io::split(bridge);
    let mut reader = BufReader::new(read);
    let mut reply = Vec::new();
    let mut sending = Vec::new();
    let mut offset = 0;
    let mut drain = None;
    // Only the backlog present at connection time is subject to the recovery
    // deadline. Keep the retry budget separately for a connection that closes
    // again without making progress.
    let mut write_recovery = (*recovery).filter(|_| !state.waiting.is_empty());
    loop {
        if offset == sending.len() && let Some(next) = state.waiting.pop_front() {
            sending = next;
            offset = 0;
        }
        if offset == sending.len() && state.input_done && drain.is_none() {
            let deadline = Instant::now() + REPLY_DRAIN;
            timeout_at(deadline, write.shutdown()).await.map_err(|_| DRAIN_EXPIRED.to_string())?
                .map_err(|why| why.to_string())?;
            drain = Some(deadline);
        }
        let write_deadline = write_recovery.filter(|_| offset < sending.len());
        tokio::select! {
            biased;
            () = until(drain) => return Err(DRAIN_EXPIRED.into()),
            () = until(write_deadline) => return Err(UNSENT.into()),
            received = reader.read_until(b'\n', &mut reply) => {
                if received.is_err() || reply.last() != Some(&b'\n') {
                    if offset == 0 && !sending.is_empty() {
                        state.waiting.push_front(sending);
                    } else if offset < sending.len() {
                        state.incomplete_write = true;
                    }
                    return Ok(());
                }
                let message: Value = serde_json::from_slice(&reply).unwrap_or(Value::Null);
                if message.get("method").is_none() && let Some(id) = message.get("id") {
                    if replay_id.as_ref() == Some(id) {
                        replay_id = None;
                        reply.clear();
                        continue;
                    }
                    if let Some((_, method)) = state.pending.remove(&id.to_string())
                        && method == "tools/list" && message["result"]["tools"].is_array()
                        && message.get("error").is_none()
                    {
                        state.discovered = true;
                    }
                }
                output.write_all(&reply).and_then(|()| output.flush()).map_err(|why| why.to_string())?;
                reply.clear();
            }
            written = write.write(&sending[offset..]), if offset < sending.len() => {
                if offset == 0 {
                    state.sending(&sending);
                }
                match written {
                    Ok(n) if n > 0 => {
                        offset += n;
                        if offset == sending.len() {
                            state.sent(&sending);
                            if state.waiting.is_empty() {
                                write_recovery = None;
                                *recovery = None;
                            }
                        }
                    }
                    // A completed write attempt is ambiguous on failure. Never put it back.
                    _ => {
                        state.incomplete_write = true;
                        return Ok(());
                    }
                }
            }
            read = input.read_until(b'\n', &mut state.input_line), if offset == sending.len() && !state.input_done => {
                state.receive(read.map_err(|why| why.to_string())?);
            }
        }
    }
}

#[cfg(test)]
async fn run_client(socket: &Path, key: &str, input: impl AsyncRead + Unpin, output: impl io::Write) -> Result<(), String> {
    run_client_at(|| Ok(socket.to_path_buf()), key, input, output, RETRY_FOR).await
}

async fn run_client_at(
    resolve: impl Fn() -> io::Result<PathBuf>,
    key: &str,
    input: impl AsyncRead + Unpin,
    mut output: impl io::Write,
    budget: Duration,
) -> Result<(), String> {
    let mut input = BufReader::new(input);
    let mut state = ClientState::default();
    let mut replays = 0;
    let mut pause = Duration::ZERO;
    let mut recovery = None;
    loop {
        let mut replay_id = None;
        let mut opening = Vec::new();
        if let Some(mut initialize) = state.initialize.clone() {
            replays += 1;
            let id = Value::String(format!("swarmhub-client-replay-{replays}"));
            initialize["id"] = id.clone();
            replay_id = Some(id);
            opening.extend(line_of(&initialize));
        }
        if let Some(initialized) = &state.initialized {
            opening.extend(line_of(initialized));
        }
        let deadline = recovery.unwrap_or_else(|| Instant::now() + budget);
        let bridge = match connect_with_retry(&resolve, key, &mut input, &mut state, &opening, pause, deadline).await? {
            Connection::Ready(bridge) => bridge,
            Connection::End => break,
            Connection::TimedOut(why) if !state.discovered => return Err(why),
            Connection::TimedOut(why) => {
                // Expire the backlog, not the agent's established stdio session. Only
                // fresh input starts another authenticated attempt. Attempted writes
                // were already failed when the previous bridge disconnected.
                for line in state.waiting.drain(..) {
                    if let Some((id, method)) = ClientState::request(&line) {
                        output.write_all(&line_of(&failed(&id, &method, &why)))
                            .and_then(|()| output.flush()).map_err(|why| why.to_string())?;
                    }
                }
                if state.input_done {
                    break;
                }
                let read = input.read_until(b'\n', &mut state.input_line).await.map_err(|why| why.to_string())?;
                state.receive(read);
                recovery = None;
                pause = Duration::ZERO;
                continue;
            }
        };
        if !state.waiting.is_empty() {
            recovery = Some(deadline);
        }
        let connected = Instant::now();
        relay_client(bridge, &mut input, &mut output, &mut state, replay_id, &mut recovery).await?;
        for (_, (id, method)) in state.pending.drain() {
            output.write_all(&line_of(&failed(&id, &method, RESTARTED)))
                .and_then(|()| output.flush()).map_err(|why| why.to_string())?;
        }
        if state.input_done && state.waiting.is_empty() {
            break;
        }
        // A connection that simply closes after hello cannot renew the retry budget.
        // An established idle connection can recover again after a later disconnect.
        if recovery.is_none() || (state.waiting.is_empty() && connected.elapsed() >= budget) {
            recovery = Some(Instant::now() + budget);
        }
        pause = RETRY_FIRST;
    }
    if state.incomplete_write {
        return Err("The browser relay disconnected during an input write.".into());
    }
    Ok(())
}

// MARK: The bridge's side

pub(super) fn lookup_for(history: crate::history::History, data: PathBuf) -> Lookup {
    Arc::new(move |key| {
        // Authorize each handshake against one committed snapshot without
        // blocking the relay worker behind unrelated journal writes.
        history
            .read_snapshot(|db| Ok(super::browser_bot_for_launch(db, &data, key)))
            .map_err(|_| super::UNREADABLE.to_string())?
    })
}

fn bind_private(path: &Path) -> io::Result<UnixListener> {
    let dir = path.parent().expect("relay socket has a directory");
    // A restrictive umask can subtract owner bits. The initial mode already
    // excludes every group and other bit before the directory is published.
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = private_dir(dir)?;
    if metadata.mode() & 0o7777 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == service_uid() => {
            let mut probe = std::pin::pin!(UnixStream::connect(path));
            match probe.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(path)?;
                }
                _ => return Err(io::Error::new(io::ErrorKind::AddrInUse, "Browser relay socket may still be active")),
            }
        }
        Ok(_) => return Err(io::Error::other("Browser relay path is not a service-owned socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(listener)
}

/// Serialize publication, stale-socket reuse and teardown across bridge processes.
struct Endpoint {
    _lock: fs::File,
    socket: PathBuf,
    socket_id: (u64, u64),
    dir_id: (u64, u64),
    short: Option<(PathBuf, PathBuf)>,
}

impl Endpoint {
    async fn acquire(journal: &Path) -> io::Result<(UnixListener, Self)> {
        let deadline = Instant::now() + RETRY_FOR;
        let mut pause = RETRY_FIRST;
        loop {
            match Self::bind(journal) {
                Err(why) if why.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    tokio::time::sleep_until((Instant::now() + pause).min(deadline)).await;
                    pause = (pause * 2).min(RETRY_MOST);
                }
                result => return result,
            }
        }
    }

    fn bind(journal: &Path) -> io::Result<(UnixListener, Self)> {
        let dir = journal_dir(journal)?;
        let lock = fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join("browser-relay.lock"))?;
        let meta = lock.metadata()?;
        if !meta.is_file() || meta.uid() != service_uid() || meta.mode() & 0o077 != 0 {
            return Err(io::Error::other("Invalid browser relay lock"));
        }
        lock.try_lock().map_err(|why| match why {
            fs::TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, "Another bridge owns the browser relay"),
            fs::TryLockError::Error(why) => why,
        })?;
        if meta.mode() & 0o7777 != 0o600 {
            lock.set_permissions(fs::Permissions::from_mode(0o600))?;
        }

        let mut temporary = None;
        let (socket, short) = if let Some(socket) = local_socket(&dir) {
            (socket, None)
        } else {
            let tmp = trusted_tmp()?;
            let pointer = dir.join(DISCOVERY);
            let existing = match short_dir(&pointer, &tmp) {
                Ok(path) => match private_dir(&path) {
                    Ok(_) => Some(path),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        fs::remove_file(&pointer)?;
                        None
                    }
                    Err(error) => return Err(error),
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            let path = match existing {
                Some(path) => path,
                None => {
                    let created = tempfile::Builder::new()
                        .prefix(SHORT_PREFIX)
                        .rand_bytes(SHORT_RANDOM_LEN)
                        .permissions(fs::Permissions::from_mode(0o700))
                        .tempdir_in(&tmp)?;
                    let path = created.path().to_path_buf();
                    temporary = Some(created);
                    path
                }
            };
            (path.join("s"), Some((pointer, path)))
        };
        let listener = bind_private(&socket)?;
        let meta = fs::symlink_metadata(&socket)?;
        let dir_meta = private_dir(socket.parent().unwrap())?;
        let endpoint = Self {
            _lock: lock,
            socket,
            socket_id: (meta.dev(), meta.ino()),
            dir_id: (dir_meta.dev(), dir_meta.ino()),
            short,
        };
        if let Some(temporary) = temporary {
            let (pointer, path) = endpoint.short.as_ref().unwrap();
            std::os::unix::fs::symlink(path, pointer)?;
            let _ = temporary.keep();
        }
        Ok((listener, endpoint))
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if !private_dir(self.socket.parent().unwrap())
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.dir_id)
        {
            return;
        }
        if fs::symlink_metadata(&self.socket).is_ok_and(|meta| {
            meta.file_type().is_socket() && meta.uid() == service_uid()
                && (meta.dev(), meta.ino()) == self.socket_id
        }) {
            let _ = fs::remove_file(&self.socket);
        }
        if let Some((pointer, dir)) = &self.short
            && fs::remove_dir(dir).is_ok()
            && fs::read_link(pointer).is_ok_and(|path| path == *dir)
        {
            let _ = fs::remove_file(pointer);
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct VaultContext {
    pub(super) history: Option<crate::history::History>,
    pub(super) vault: Option<crate::vault::Vault>,
}

/// Opens the owner-only relay for the agents' `mcp-browser`.
pub(crate) async fn listen(w: Workspace) -> io::Result<()> {
    let (listener, endpoint) = Endpoint::acquire(w.history.file()).await?;
    let data = super::data(&w).to_path_buf();
    let boxes = w.browser_boxes.clone();
    let lookup = lookup_for(w.history.clone(), data.clone());
    let vault_ctx = VaultContext {
        history: Some(w.history.clone()),
        vault: w.vault.clone(),
    };
    serve_owned(listener, lookup, boxes, data.clone(), vault_ctx, Some(endpoint));
    if let Some(vault) = w.vault.clone() {
        tokio::spawn(watch_captures(vault, w.history.clone(), data));
    }
    Ok(())
}

/// Tells the bots about captured keys that were lost: those a restart ended, then those nobody decided on.
async fn watch_captures(vault: crate::vault::Vault, history: crate::history::History, data: PathBuf) {
    let mut first = true;
    loop {
        let (vault, history, data) = (vault.clone(), history.clone(), data.clone());
        let ended = tokio::task::spawn_blocking(move || {
            if first { vault.captures_lost(&history, &data) } else { vault.sweep_captures(&history, &data) }
        })
        .await;
        match ended {
            Ok(Ok(true)) => crate::bots::desk::kick(),
            Ok(Ok(false)) => {}
            // Tried again: the note on disk stays until its bots were told.
            _ => {
                tokio::time::sleep(CAPTURE_SWEEP).await;
                continue;
            }
        }
        first = false;
        tokio::time::sleep(CAPTURE_SWEEP).await;
    }
}

const CAPTURE_SWEEP: Duration = Duration::from_secs(30);

#[cfg(test)]
pub(super) fn serve_on(listener: UnixListener, lookup: Lookup, boxes: Arc<Boxes>, data: PathBuf) {
    serve_owned(listener, lookup, boxes, data, VaultContext::default(), None);
}

#[cfg(test)]
pub(super) fn serve_on_with_vault(
    listener: UnixListener,
    lookup: Lookup,
    boxes: Arc<Boxes>,
    data: PathBuf,
    vault_ctx: VaultContext,
) {
    serve_owned(listener, lookup, boxes, data, vault_ctx, None);
}

fn serve_owned(
    listener: UnixListener,
    lookup: Lookup,
    boxes: Arc<Boxes>,
    data: PathBuf,
    vault_ctx: VaultContext,
    endpoint: Option<Endpoint>,
) {
    let uid = service_uid();
    let slots = Arc::new(Semaphore::new(SESSIONS));
    tokio::spawn(async move {
        let _endpoint = endpoint;
        let listener = listener;
        while let Ok((stream, _)) = listener.accept().await {
            if !stream.peer_cred().is_ok_and(|peer| peer.uid() == uid) {
                continue;
            }
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let (lookup, boxes, data, vault_ctx) =
                (lookup.clone(), boxes.clone(), data.clone(), vault_ctx.clone());
            tokio::spawn(async move {
                let _slot = slot;
                serve(stream, lookup, boxes, data, vault_ctx).await;
            });
        }
    });
}

#[derive(Deserialize)]
struct Hello {
    launch: String,
}

async fn serve(
    stream: UnixStream,
    lookup: Lookup,
    boxes: Arc<Boxes>,
    data: PathBuf,
    vault_ctx: VaultContext,
) {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut first = Vec::new();
    let hello = timeout(HELLO_WAIT, (&mut read).take(HELLO_LIMIT as u64).read_until(b'\n', &mut first)).await;
    if !matches!(hello, Ok(Ok(_))) {
        return;
    }
    let (launch_key, bot) = match serde_json::from_slice::<Hello>(&first) {
        Ok(hello) => {
            let res = lookup(&hello.launch);
            (hello.launch, res)
        }
        Err(_) => (String::new(), Err(NOT_A_BOT.to_string())),
    };
    let bot = match bot {
        Ok(bot) => bot,
        Err(refused) => {
            let _ = send(&mut write, &json!({ "refused": refused })).await;
            return;
        }
    };
    if send(&mut write, &json!({ "ok": true })).await.is_err() {
        return;
    }
    let (from_client, mut client_lines) = mpsc::channel(4);
    let _reader = Reader(tokio::spawn(read_lines(read, 0, from_client)));
    let (box_tx, mut box_lines) = mpsc::channel(4);
    let key = crate::desktop::Screen::Box { bot: bot.clone() }.key();
    let mut relay = Relay {
        bot,
        launch: launch_key,
        key,
        boxes,
        data,
        vault_ctx,
        write,
        box_tx,
        upstream: None,
        connections: 0,
        initialize: None,
        initialized: None,
        pending: HashMap::new(),
    };
    let mut take_overs = crate::desktop::take_overs();
    let mut drain = None;
    loop {
        if drain.is_some() && relay.pending.is_empty() {
            return;
        }
        let idle = relay.idle_at();
        tokio::select! {
            biased;
            () = until(drain) => return,
            line = box_lines.recv() => {
                let Some(line) = line else { return };
                let forward = relay.from_box(line);
                let sent = match drain {
                    Some(deadline) => timeout_at(deadline, forward).await.unwrap_or(false),
                    None => forward.await,
                };
                if !sent {
                    return;
                }
            }
            Ok(()) = take_overs.changed(), if drain.is_none() => {
                if !relay.let_go_while_taken().await {
                    return;
                }
            }
            () = until(idle) => relay.drop_if_idle(),
            line = client_lines.recv(), if drain.is_none() => {
                let line = match line {
                    Some((_, Line::Data(line))) => line,
                    Some((_, Line::Closed)) => {
                        // EOF ends requests. The peer can still read outstanding replies.
                        drain = Some(Instant::now() + REPLY_DRAIN);
                        continue;
                    }
                    _ => return,
                };
                relay.drop_if_idle();
                // A box that closed meanwhile is noticed before the message goes out.
                while let Ok(line) = box_lines.try_recv() {
                    if !relay.from_box(line).await {
                        return;
                    }
                }
                if !relay.from_client(&line, &mut box_lines).await {
                    return;
                }
            }
        }
    }
}

enum Line {
    Data(Vec<u8>),
    Closed,
    /// Over `LINE_LIMIT`; holds the line's first and last KiB, where a reply's id is.
    TooLong { head: Vec<u8>, tail: Vec<u8> },
}

/// Reads one line of at most `LINE_LIMIT` bytes, without its newline.
async fn read_line(read: &mut (impl AsyncBufRead + Unpin), buf: &mut Vec<u8>) -> Line {
    buf.clear();
    match (&mut *read).take(LINE_LIMIT as u64 + 1).read_until(b'\n', buf).await {
        Ok(0) | Err(_) => Line::Closed,
        Ok(_) if buf.last() == Some(&b'\n') => {
            buf.pop();
            Line::Data(std::mem::take(buf))
        }
        Ok(_) if buf.len() > LINE_LIMIT => {
            let head = buf[..TOO_LONG_HEAD].to_vec();
            let mut tail = buf[buf.len() - TOO_LONG_HEAD..].to_vec();
            // The rest of the line is read and thrown away, keeping only its end (the MCP SDK
            // writes `id` last), up to a bound so a box cannot hold the relay forever.
            let mut more = 0;
            while more < TOO_LONG_SCAN {
                buf.clear();
                match (&mut *read).take(1024 * 1024).read_until(b'\n', buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        more += n;
                        let ended = buf.last() == Some(&b'\n');
                        if ended {
                            buf.pop();
                        }
                        tail.extend_from_slice(buf);
                        let cut = tail.len().saturating_sub(TOO_LONG_HEAD);
                        tail.drain(..cut);
                        if ended {
                            break;
                        }
                    }
                }
            }
            buf.clear();
            Line::TooLong { head, tail }
        }
        // EOF without a newline does not complete a frame.
        Ok(_) => Line::Closed,
    }
}

/// Sends each line of `read` tagged with `connection`, ending with `Closed` or `TooLong`.
async fn read_lines(mut read: impl AsyncBufRead + Unpin, connection: u64, lines: mpsc::Sender<(u64, Line)>) {
    let mut buf = Vec::new();
    loop {
        let line = read_line(&mut read, &mut buf).await;
        let last = !matches!(line, Line::Data(_));
        if lines.send((connection, line)).await.is_err() || last {
            return;
        }
    }
}

/// The id of a line too long to parse: the last `"id":` in its end (where the MCP SDK puts it),
/// else the first in its start.
fn id_of_long_line(head: &[u8], tail: &[u8]) -> Option<Value> {
    let value_at = |bytes: &[u8], at: usize| {
        serde_json::Deserializer::from_slice(&bytes[at + 5..]).into_iter::<Value>().next()?.ok()
    };
    let key = |w: &[u8]| w == b"\"id\":";
    tail.windows(5)
        .rposition(key)
        .and_then(|at| value_at(tail, at))
        .or_else(|| head.windows(5).position(key).and_then(|at| value_at(head, at)))
}

/// A reading task that stops with its owner.
struct Reader(JoinHandle<()>);
impl Drop for Reader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Waits until the moment, or forever without one.
async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// What keeps an upstream's browser: a count on the box, or the Chrome-mode tool (whose drop ends its session).
enum UpstreamHold {
    Box(#[allow(dead_code)] super::ToolHeld),
    Chrome(ChromeTool),
}

/// The connection of the moment to the bot's browser tool: the box's door, or the Chrome-mode tool's stdio.
/// Fields drop in order: the write half closes first, so the tool sees its input end.
struct Upstream {
    write: Box<dyn AsyncWrite + Send + Sync + Unpin>,
    connection: u64,
    mode: Mode,
    /// The last call sent or answer received: a Chrome-mode upstream idle for `IDLE` is let go.
    last_call: Instant,
    _reader: Reader,
    hold: UpstreamHold,
}

/// How long a Chrome-mode upstream may idle before it is let go, so Chrome's "is being debugged" bar goes away.
const IDLE: Duration = super::IDLE;

/// The session path of a CDP endpoint URL (`/s/<64 lowercase hex>`), as Playwright's connectOverCDP errors echo it.
const SESSION_PATH: &[u8] = b"/s/";

/// Each `/s/<64 lowercase hex>` in a line from the Chrome-mode tool, as `/s/…`.
fn mask_session(line: &[u8]) -> Vec<u8> {
    let hex = |b: &u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    let mut out = Vec::with_capacity(line.len());
    let mut at = 0;
    while at < line.len() {
        let rest = &line[at..];
        if rest.starts_with(SESSION_PATH)
            && rest.len() >= SESSION_PATH.len() + 64
            && rest[3..67].iter().all(hex)
        {
            out.extend_from_slice("/s/…".as_bytes());
            at += SESSION_PATH.len() + 64;
        } else {
            out.push(line[at]);
            at += 1;
        }
    }
    out
}

/// A line from an upstream as the agent may see it: in Chrome mode, without the session's secret.
fn masked(mode: Mode, line: Vec<u8>) -> Vec<u8> {
    if mode == Mode::Chrome && line.windows(SESSION_PATH.len()).any(|w| w == SESSION_PATH) {
        mask_session(&line)
    } else {
        line
    }
}

/// What the box answered once, kept per image so later sessions need no box to open.
#[derive(Clone, Default)]
pub(super) struct Opening {
    initialize: Option<Value>,
    tools: Option<Value>,
}

/// Playwright may include headings or a code block around the tab rows.
fn only_blank_tab(reply: &Value) -> bool {
    let mut rows = reply["result"]["content"].as_array().into_iter().flatten()
        .filter_map(|item| item["text"].as_str())
        .flat_map(str::lines)
        .filter_map(|line| {
            let (index, tab) = line.trim().strip_prefix("- ")?.split_once(':')?;
            index.parse::<u64>().ok()?;
            Some(tab.trim())
        });
    rows.next().is_some_and(|tab| tab.ends_with("(about:blank)")) && rows.next().is_none()
}

/// A request sent to the box and not yet answered.
struct Pending {
    held_tabs: bool,
    /// Keeps a capture from starting while this call runs.
    _flight: Option<super::vault_capture::Flight>,
    id: Value,
    method: String,
    tool: Option<String>,
    started: Instant,
}

struct Relay {
    bot: String,
    launch: String,
    /// The box's screen key, held while a person has control.
    key: String,
    boxes: Arc<Boxes>,
    data: PathBuf,
    vault_ctx: VaultContext,
    write: unix::OwnedWriteHalf,
    box_tx: mpsc::Sender<(u64, Line)>,
    upstream: Option<Upstream>,
    connections: u64,
    /// The client's own `initialize` and `notifications/initialized`, replayed to each new box connection.
    initialize: Option<Value>,
    initialized: Option<Value>,
    /// Requests forwarded to the current connection, by their id as JSON text.
    pending: HashMap<String, Pending>,
}

async fn send<W: AsyncWriteExt + Unpin>(write: &mut W, message: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    write.write_all(&bytes).await
}

async fn send_line<W: AsyncWriteExt + Unpin>(write: &mut W, line: &[u8]) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line);
    bytes.push(b'\n');
    write.write_all(&bytes).await
}

/// A local answer to a tool call, built for its id.
type Answer = Box<dyn Fn(&Value) -> Value + Send>;

fn answer_with(text: &'static str) -> Option<Answer> {
    Some(Box::new(
        move |id: &Value| json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}}),
    ))
}

fn refuse_with(text: &'static str) -> Option<Answer> {
    Some(Box::new(move |id: &Value| tool_error(id, text)))
}

fn refuse_owned(text: String) -> Option<Answer> {
    Some(Box::new(move |id: &Value| tool_error(id, &text)))
}

fn format_minutes_floor(ms: i64) -> String {
    if ms < 60_000 {
        "<1m".into()
    } else {
        format!("{}m", ms / 60_000)
    }
}

fn format_minutes_ceil(ms: i64) -> String {
    if ms < 60_000 {
        "<1m".into()
    } else {
        format!("{}m", ms.saturating_add(59_999) / 60_000)
    }
}

fn waiting_for_person_error(wait: &super::WaitingForPerson, now_ms: i64) -> String {
    let elapsed_ms = now_ms.saturating_sub(wait.since_ms).max(0);
    let remaining_ms = super::WAITING_FOR_PERSON_TTL_MS.saturating_sub(elapsed_ms).max(0);
    let age = format_minutes_floor(elapsed_ms);
    let rem = format_minutes_ceil(remaining_ms);
    let mut text = format!(
        "Browser Box has a waiting-for-person hold (set {age} ago, expires in {rem}; person has not taken control)"
    );
    if let Some(reason) = &wait.reason {
        text.push_str(" for ");
        text.push_str(reason);
    }
    if let Some(tab_index) = wait.tab_index {
        text.push_str(&format!(" on tab {tab_index}"));
    }
    text.push_str("; defer other browser tasks until they reply, hand it back, or the hold expires.");
    text
}

/// Read-only inspection tools allowed while `WaitingForPerson` is active AND Take Control is NOT active.
/// All tools remain strictly blocked during live Take Control (`desktop::controlled`).
fn is_read_only_box_inspection(tool: &str, message: &Value) -> bool {
    is_tabs_list_call(tool, message)
        || matches!(
            tool,
            "browser_snapshot" | "browser_take_screenshot" | "browser_find"
        )
}

/// Only read-only page/tab inspection, `browser_hand_to_person`, and page-watch controls are allowed
/// while waiting on the person (and only when live Take Control is NOT active).
fn allowed_while_waiting_for_person(tool: &str, message: &Value) -> bool {
    if matches!(tool, HAND_TO_PERSON | WATCH_PAGE | WATCH_CANCEL) {
        return true;
    }
    is_read_only_box_inspection(tool, message)
}

fn is_tabs_list_call(tool: &str, message: &Value) -> bool {
    tool == "browser_tabs"
        && message
            .get("params")
            .and_then(|p| p.get("arguments"))
            .and_then(|a| a.get("action"))
            .and_then(Value::as_str)
            == Some("list")
}

fn tool_error(id: &Value, text: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"isError":true}})
}

fn rpc_error(id: &Value, code: i64, text: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":text}})
}

/// The answer to a request the box will not answer: a tool result for calls, an error otherwise.
fn failed(id: &Value, method: &str, text: &str) -> Value {
    if method == "tools/call" { tool_error(id, text) } else { rpc_error(id, -32000, text) }
}

fn could_not_start(why: String) -> String {
    if why.starts_with("The browser box could not start")
        || why == super::REMOVED
        || why == chrome::MODE_UNREADABLE
    {
        why
    } else {
        format!("The browser box could not start: {why}")
    }
}

/// The version in the image name (`…:dev` → `dev`), or "1" for a digest or a bare name.
fn image_version(image: &str) -> String {
    let name = image.split('@').next().unwrap_or(image);
    let last = name.rsplit('/').next().unwrap_or(name);
    match last.split_once(':') {
        Some((_, tag)) if !image.contains('@') && !tag.is_empty() => tag.to_string(),
        _ => "1".to_string(),
    }
}

/// The protocol version answered to this `initialize`: the client's own when supported.
fn chosen_version(request: &Value) -> &str {
    let asked = request["params"]["protocolVersion"].as_str().unwrap_or_default();
    if PROTOCOLS.contains(&asked) { asked } else { PROTOCOLS[1] }
}

/// The local answer to `initialize`: what the box said once, else a minimal valid result.
fn initialize_result(cached: Option<Value>, request: &Value, image: &str) -> Value {
    let version = chosen_version(request);
    let mut result = cached.unwrap_or_else(|| {
        json!({"capabilities":{"tools":{}},"serverInfo":{"name":"browser","version":image_version(image)}})
    });
    result["protocolVersion"] = json!(version);
    result
}

impl Relay {
    /// Kept per bot and image: what one bot's box said never reaches another bot.
    fn opening_key(&self) -> (String, String) {
        (self.bot.clone(), self.boxes.image.clone())
    }

    fn opening(&self) -> Opening {
        self.boxes.openings.lock().unwrap().get(&self.opening_key()).cloned().unwrap_or_default()
    }

    fn remember(&self, fill: impl FnOnce(&mut Opening)) {
        fill(self.boxes.openings.lock().unwrap().entry(self.opening_key()).or_default());
    }

    async fn to_client(&mut self, message: &Value) -> bool {
        send(&mut self.write, message).await.is_ok()
    }

    /// What a call in flight is told when its upstream goes away.
    fn lost_text(&self) -> &'static str {
        match self.upstream.as_ref().map(|up| up.mode) {
            Some(Mode::Chrome) => chrome::DISCONNECTED,
            _ => STOPPED,
        }
    }

    /// When an idle Chrome-mode upstream is let go: `IDLE` after its last call, while no call is in flight.
    fn idle_at(&self) -> Option<Instant> {
        let up = self.upstream.as_ref()?;
        (up.mode == Mode::Chrome && self.pending.is_empty()).then(|| up.last_call + IDLE)
    }

    /// Lets go of a Chrome-mode upstream that idled for `IDLE` (nothing is owed: nothing is in flight).
    fn drop_if_idle(&mut self) {
        if self.idle_at().is_some_and(|at| at <= Instant::now()) {
            self.upstream = None;
        }
    }

    fn record_hang(&self, op: &str, elapsed_ms: u64) {
        if op == "browser_wait_for" {
            return;
        }
        if let Some(history) = self.vault_ctx.history.as_ref() {
            let watchdog = history.bots_cache().live_watchdog();
            if elapsed_ms > watchdog.browser_box_hang_warn_ms() {
                watchdog.record_browser_box_hang(&self.bot, op, elapsed_ms);
            }
        }
    }

    /// Lets go of the box connection and answers every request it still owed; `owner` (the
    /// id of an answer too large to pass) gets `owner_text`, the rest `text`.
    async fn drop_upstream(&mut self, text: &str, owner: Option<(String, &str)>) -> bool {
        self.upstream = None;
        let pending: Vec<(String, Pending)> = self.pending.drain().collect();
        for (key, request) in pending {
            self.record_hang(
                request.tool.as_deref().unwrap_or(request.method.as_str()),
                request.started.elapsed().as_millis() as u64,
            );
            let text = match &owner {
                Some((owner, owner_text)) if *owner == key => owner_text,
                _ => text,
            };
            if !self.to_client(&failed(&request.id, &request.method, text)).await {
                return false;
            }
        }
        true
    }

    /// Handles one line from the box; false ends the session.
    async fn from_box(&mut self, (connection, line): (u64, Line)) -> bool {
        if self.upstream.as_ref().is_none_or(|up| up.connection != connection) {
            return true; // From a connection already let go.
        }
        match line {
            Line::Data(line) => {
                // Checked before anything is read from it: a password, passkey privateKey, or TOTP seed never passes,
                // nor a line that cannot be checked.
                let mut redact_secrets = super::secrets::load(&self.data, &self.bot);
                redact_secrets.extend(super::keys::sensitive_strings(&self.data, &self.bot));
                let line = match super::secrets::redact(&line, &redact_secrets) {
                    super::secrets::Redacted::Clean => line,
                    super::secrets::Redacted::Masked(masked) => masked,
                    super::secrets::Redacted::Unreadable => {
                        let tail = &line[line.len().saturating_sub(TOO_LONG_HEAD)..];
                        let head = &line[..line.len().min(TOO_LONG_HEAD)];
                        return match id_of_long_line(head, tail).and_then(|id| self.pending.remove(&id.to_string())) {
                            Some(request) => {
                                self.to_client(&failed(&request.id, &request.method, HIDDEN)).await
                            }
                            None => true, // Nobody to answer: dropped.
                        };
                    }
                };
                let line = match super::card_guard::redact(&self.data, &self.bot, &line) {
                    super::secrets::Redacted::Clean => line,
                    super::secrets::Redacted::Masked(masked) => masked,
                    super::secrets::Redacted::Unreadable => {
                        let tail = &line[line.len().saturating_sub(TOO_LONG_HEAD)..];
                        let head = &line[..line.len().min(TOO_LONG_HEAD)];
                        return match id_of_long_line(head, tail).and_then(|id| self.pending.remove(&id.to_string())) {
                            Some(request) => self.to_client(&failed(&request.id, &request.method, HIDDEN)).await,
                            None => true,
                        };
                    }
                };
                let mode = self.upstream.as_ref().map_or(Mode::Box, |up| up.mode);
                let line = masked(mode, line);
                let line = if self.boxes.capture.quiet(&self.bot) { super::vault_capture::hide_keys(line) } else { line };
                let reply: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
                if reply.get("method").is_none()
                    && let Some(id) = reply.get("id")
                    && let Some(request) = self.pending.remove(&id.to_string())
                {
                    self.record_hang(
                        request.tool.as_deref().unwrap_or(request.method.as_str()),
                        request.started.elapsed().as_millis() as u64,
                    );
                    // An answer is a use too: a long call is not idle when it ends.
                    self.boxes.touch(&self.bot);
                    if let Some(up) = self.upstream.as_mut() {
                        up.last_call = Instant::now();
                    }
                    // The key can have come back into view while the picture was taken.
                    if super::vault_capture::has_picture(&reply)
                        && let Some(why) = self.boxes.capture_shield(&self.data, &self.bot, true, false).await
                    {
                        return self.to_client(&tool_error(id, why)).await;
                    }
                    if request.held_tabs && only_blank_tab(&reply) {
                        return self.to_client(&tool_error(id,
                            "The held Browser Box now shows only about:blank. Chrome may have restarted or the tabs were closed. Ask the person to check Desktop before continuing."
                        )).await;
                    }
                    if request.method == "tools/list"
                        && let Some(tools) = reply.get("result")
                    {
                        let tools = tools.clone();
                        self.remember(|o| o.tools = Some(tools.clone()));
                        self.boxes.mark_mcp_tools_listed(&self.launch);
                        let mut reply = reply.clone();
                        reply["result"] = with_take_back(tools);
                        let sent = self.to_client(&reply).await;
                        return sent && (!self.pending.is_empty() || self.let_go_while_taken().await);
                    }
                }
                if self.boxes.capture.busy(&self.bot) {
                    return true; // A log line or progress note could quote the page.
                }
                let sent = send_line(&mut self.write, &line).await.is_ok();
                // A connection opened during a take-over (a tool list) is let go once nothing is owed.
                sent && (!self.pending.is_empty() || self.let_go_while_taken().await)
            }
            Line::Closed => self.drop_upstream(self.lost_text(), None).await,
            Line::TooLong { head, tail } => {
                // Stdio MCP servers are not restarted, so the agent's session stays: only the
                // box connection goes, and the next call opens a new one.
                match id_of_long_line(&head, &tail)
                    .map(|id| id.to_string())
                    .filter(|id| self.pending.contains_key(id))
                {
                    Some(owner) => {
                        self.drop_upstream(self.lost_text(), Some((owner, TOO_LARGE)))
                            .await
                    }
                    None => self.drop_upstream(TOO_LARGE, None).await,
                }
            }
        }
    }

    /// While the person has control, no box connection stays open: closing it ends the box's Playwright
    /// MCP, so no DevTools session is attached to the pages (a captcha checks for one). A call still in
    /// flight gets the take-over answer. The next call after the take-over connects and replays the opening.
    async fn let_go_while_taken(&mut self) -> bool {
        if self.upstream.is_none() || !crate::desktop::controlled(&self.key) {
            return true;
        }
        self.drop_upstream(PAUSED, None).await
    }

    /// While the person has taken over or Browser Box is waiting on the person: `None` lets the call go on,
    /// else the answer to give instead.
    /// Take Control always takes precedence (no tool works meanwhile, not even a screenshot, and CDP detaches).
    /// When Take Control is not active and a soft waiting-for-person lock is held, mutating and focus-changing
    /// tools are refused until the person replies, completes Take Control -> hand back, the hold expires, or
    /// `browser_take_back` releases the unowned hold, while read-only `browser_tabs(action="list")` and
    /// `browser_hand_to_person` remain allowed.
    async fn take_over(
        &self,
        tool: &str,
        message: &Value,
        wait: &mut Option<super::WaitingForPerson>,
    ) -> Option<Answer> {
        // Serialize release and the idle timestamp update with the sweep's final check.
        let _held = if wait.is_some() {
            Some(self.boxes.start_lock(&self.bot).lock_owned().await)
        } else {
            None
        };
        let controller = if let Some(since) = crate::desktop::controlled_since(&self.key) {
            // A notification must never disconnect the person.
            if message["id"].is_null() {
                return refuse_with(PAUSED);
            }
            let (name, asked) = self.boxes.asked(&self.bot, since);
            if !asked {
                return refuse_with(PAUSED);
            }
            Some(name)
        } else {
            None
        };
        let mut released = false;
        if let Some(hold) = wait.as_ref() {
            let live_control = controller.is_some() || crate::desktop::controlled(&self.key);
            let now_ms = crate::history::now();
            let handed_back = crate::desktop::handback_seq(&self.key) > hold.handback_seq;
            let expired = !live_control && hold.is_expired(now_ms);
            let take_back_unowned = !live_control && tool == TAKE_BACK && !message["id"].is_null();
            if !handed_back && !self.boxes.asked(&self.bot, hold.since_ms).1 && !expired && !take_back_unowned {
                return if live_control {
                    refuse_with(PAUSED)
                } else if allowed_while_waiting_for_person(tool, message) {
                    None
                } else {
                    refuse_owned(waiting_for_person_error(hold, now_ms))
                };
            }
            match super::cleanup::release(&self.data, &self.bot, hold) {
                Ok(true) => {
                    *wait = None;
                    released = true;
                }
                Ok(false) => {
                    if (expired || take_back_unowned) && matches!(super::cleanup::handoff(&self.data, &self.bot), Ok(None)) {
                        *wait = None;
                        released = true;
                    } else {
                        return refuse_owned("Browser handoff changed. Retry the request.".into());
                    }
                }
                Err(why) => return refuse_owned(why),
            }
        }
        // Only disconnect the person once every gate, including durable release, succeeded.
        if let Some(name) = &controller {
            crate::desktop::take_back(&self.key, format!("{} took the browser back.", crate::bots::notes::line(name)));
        }
        if released || controller.is_some() || tool == TAKE_BACK {
            self.boxes.touch(&self.bot);
            self.boxes.cancel_page_watch(&self.bot);
        }
        if tool == TAKE_BACK {
            answer_with(if controller.is_some() { TOOK_BACK } else if released { WAITING_CLEARED } else { NOT_TAKEN })
        } else {
            None
        }
    }

    /// Records the soft waiting-for-person lock on the Browser Box without detaching CDP,
    /// and (unless `watch_for_change: false`) arms an automatic page-change watcher for phone 2FA.
    async fn handle_hand_to_person(&self, id: &Value, message: &Value) -> Value {
        let args = match message.get("params").and_then(|p| p.get("arguments")) {
            None | Some(Value::Null) => None,
            Some(Value::Object(obj)) => Some(obj),
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot hand browser to person: 'arguments' must be an object.",
                );
            }
        };
        let reason = match args.and_then(|a| a.get("reason")) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot hand browser to person: 'reason' must be a string.",
                );
            }
        };
        let tab_index = match args.and_then(|a| a.get("tab_index")) {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => match n.as_u64() {
                Some(idx) => Some(idx),
                None => {
                    return tool_error(
                        id,
                        "Cannot hand browser to person: 'tab_index' must be a non-negative integer.",
                    );
                }
            },
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot hand browser to person: 'tab_index' must be a non-negative integer.",
                );
            }
        };
        let watch_for_change = match args.and_then(|a| a.get("watch_for_change")) {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot hand browser to person: 'watch_for_change' must be a boolean.",
                );
            }
        };
        // Acknowledge only a live generation. Serialize with the final idle/cleanup check,
        // and never publish a hold against a replacement that won the race.
        let (_, secrets) = match self.boxes.running(&self.bot) {
            Some(pair) => pair,
            None if self.upstream.is_some() => return tool_error(id, super::HELD_UNAVAILABLE),
            None => match self.boxes.ensure(&self.data, &self.bot).await {
                Ok(pair) => pair,
                Err(why) => return tool_error(id, &why),
            },
        };
        let guards = match self.boxes.lock_lifecycle_and_bot(&self.data, &self.bot).await {
            Ok(guard) => guard,
            Err(why) => return tool_error(id, &why),
        };
        if !super::enabled(&self.data) || self.boxes.running(&self.bot).is_none_or(|(_, s)| s.tool != secrets.tool) {
            return tool_error(id, super::HELD_UNAVAILABLE);
        }
        let since_ms = crate::history::now();
        let handback_seq = crate::desktop::handback_seq(&self.key);
        let wait = super::WaitingForPerson {
            since_ms,
            handback_seq,
            reason: reason.as_ref().map(|text| super::watch::redact_notice_text(
                &self.data, &self.bot, super::watch::clean_inline(text, 256), "(redacted)",
            )),
            tab_index,
            door_digest: secrets.digest(),
        };
        if let Err(why) = super::cleanup::hold(&self.data, &self.bot, &wait) {
            return tool_error(id, &why);
        }
        // Replace or clear any prior watch cleanly while serialized with the new hold.
        self.boxes.cancel_page_watch(&self.bot);
        drop(guards);
        self.boxes.touch(&self.bot);
        #[cfg(test)]
        const ARM_WATCH_RETRY_DELAY: Duration = Duration::from_millis(15);
        #[cfg(not(test))]
        const ARM_WATCH_RETRY_DELAY: Duration = Duration::from_secs(1);

        let (armed, watch_error) = if watch_for_change {
            let spec = super::watch::WatchSpec {
                reason: reason.clone(),
                url_contains: None,
                url_not_contains: None,
                text_appears: None,
                text_gone: None,
                on_reload: None,
                on_dom_change: None,
                clear_waiting: Some(wait.clone()),
                timeout: Duration::from_secs(super::watch::DEFAULT_TIMEOUT_SECS),
                notify_on_timeout: false,
                tab_index,
            };
            let mut armed_ok = None;
            let mut last_err = None;
            for attempt in 0..3 {
                if attempt > 0 {
                    if !self.boxes.handoff_watch_still_valid(&self.data, &self.bot, &wait) {
                        last_err = None;
                        break;
                    }
                    tokio::time::sleep(ARM_WATCH_RETRY_DELAY).await;
                    if !self.boxes.handoff_watch_still_valid(&self.data, &self.bot, &wait) {
                        last_err = None;
                        break;
                    }
                }
                match self
                    .boxes
                    .arm_page_watch_for_handoff(&self.data, &self.bot, &wait, spec.clone())
                    .await
                {
                    Ok(Some(a)) => {
                        armed_ok = Some(a);
                        last_err = None;
                        break;
                    }
                    Ok(None) => {
                        // Superseded by Take Control, handback, human reply, newer handoff, or newer watch.
                        last_err = None;
                        break;
                    }
                    Err(why) => {
                        if !self.boxes.handoff_watch_still_valid(&self.data, &self.bot, &wait) {
                            last_err = None;
                            break;
                        }
                        last_err = Some(why);
                    }
                }
            }
            (armed_ok, last_err)
        } else {
            (None, None)
        };
        let mut summary = String::from("Browser Box is now held for the person");
        if let Some(reason) = &reason {
            summary.push_str(" for ");
            summary.push_str(reason);
        }
        if let Some(tab_index) = tab_index {
            summary.push_str(&format!(" on tab {tab_index}"));
        }
        summary.push_str(". Other mutating or focus-changing browser tasks will be deferred until the person replies, completes Take Control and hands it back, or the hold expires after 15 minutes without Take Control.");
        if armed.is_some() {
            summary.push_str(" Auto-watch is armed: if the page transitions (e.g. after phone 2FA approval) while the person is not in Take Control, Browser Box will automatically release this hold and wake you so you can continue immediately.");
        } else if let Some(err) = &watch_error {
            summary.push_str(&format!(
                " Warning: auto-watch could not be armed ({err}); wait for the person's reply or retry browser_watch_page once a page is open."
            ));
        }
        let body = json!({
            "waiting_for_person": true,
            "since_ms": since_ms,
            "expires_at_ms": wait.expires_at_ms(),
            "reason": reason,
            "tab_index": tab_index,
            "watching": armed.is_some(),
            "watch_error": watch_error,
            "baseline_url": armed.as_ref().map(|a| &a.baseline_url),
            "timeout_seconds": armed.as_ref().map(|a| a.timeout_seconds),
            "message": summary,
        });
        let text = serde_json::to_string(&body).unwrap_or(summary);
        json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}})
    }

    async fn handle_watch_page(&self, id: &Value, message: &Value) -> Value {
        let args = match message.get("params").and_then(|p| p.get("arguments")) {
            None | Some(Value::Null) => None,
            Some(Value::Object(obj)) => Some(obj),
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot arm page watch: 'arguments' must be an object.",
                );
            }
        };
        let opt_str = |field: &str| -> Result<Option<String>, Value> {
            match args.and_then(|a| a.get(field)) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(trimmed.to_string()))
                    }
                }
                Some(_) => Err(tool_error(
                    id,
                    &format!("Cannot arm page watch: '{field}' must be a string."),
                )),
            }
        };
        let reason = match opt_str("reason") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let url_contains = match opt_str("url_contains") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let url_not_contains = match opt_str("url_not_contains") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let text_appears = match opt_str("text_appears") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let text_gone = match opt_str("text_gone") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let on_reload = match args.and_then(|a| a.get("on_reload")) {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot arm page watch: 'on_reload' must be a boolean.",
                );
            }
        };
        let on_dom_change = match args.and_then(|a| a.get("on_dom_change")) {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot arm page watch: 'on_dom_change' must be a boolean.",
                );
            }
        };
        let timeout_seconds = match args.and_then(|a| a.get("timeout_seconds")) {
            None | Some(Value::Null) => super::watch::DEFAULT_TIMEOUT_SECS,
            Some(Value::Number(n)) => match n.as_u64() {
                Some(secs) => secs.clamp(
                    super::watch::MIN_TIMEOUT_SECS,
                    super::watch::MAX_TIMEOUT_SECS,
                ),
                None => {
                    return tool_error(
                        id,
                        "Cannot arm page watch: 'timeout_seconds' must be a non-negative integer.",
                    );
                }
            },
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot arm page watch: 'timeout_seconds' must be a non-negative integer.",
                );
            }
        };
        let notify_on_timeout = match args.and_then(|a| a.get("notify_on_timeout")) {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot arm page watch: 'notify_on_timeout' must be a boolean.",
                );
            }
        };
        let tab_index = match args.and_then(|a| a.get("tab_index")) {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => match n.as_u64() {
                Some(idx) => Some(idx),
                None => {
                    return tool_error(
                        id,
                        "Cannot arm page watch: 'tab_index' must be a non-negative integer.",
                    );
                }
            },
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot arm page watch: 'tab_index' must be a non-negative integer.",
                );
            }
        };
        let spec = super::watch::WatchSpec {
            reason: reason.clone(),
            url_contains,
            url_not_contains,
            text_appears,
            text_gone,
            on_reload,
            on_dom_change,
            clear_waiting: None,
            timeout: Duration::from_secs(timeout_seconds),
            notify_on_timeout,
            tab_index,
        };
        match self.boxes.arm_page_watch(&self.data, &self.bot, spec).await {
            Ok(armed) => {
                self.boxes.touch(&self.bot);
                let message = format!(
                    "Page watcher armed on {} (timeout {}s). End your turn now — Browser Box will wake you automatically once the page changes.",
                    armed.baseline_url, armed.timeout_seconds
                );
                let body = json!({
                    "watching": true,
                    "mode": armed.mode,
                    "on_reload": armed.on_reload,
                    "on_dom_change": armed.on_dom_change,
                    "target_id": armed.target_id,
                    "baseline_url": armed.baseline_url,
                    "baseline_title": armed.baseline_title,
                    "timeout_seconds": armed.timeout_seconds,
                    "notify_on_timeout": armed.notify_on_timeout,
                    "reason": reason,
                    "message": message,
                });
                let text = serde_json::to_string(&body).unwrap_or(message);
                json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}})
            }
            Err(why) => tool_error(id, &why),
        }
    }

    fn handle_watch_cancel(&self, id: &Value, message: &Value) -> Value {
        match message.get("params").and_then(|p| p.get("arguments")) {
            None | Some(Value::Null) | Some(Value::Object(_)) => {}
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot cancel page watch: 'arguments' must be an object.",
                );
            }
        }
        let cancelled = self.boxes.cancel_page_watch(&self.bot);
        let message = if cancelled {
            "Browser Box page watcher cancelled."
        } else {
            "No Browser Box page watcher was active."
        };
        let body = json!({
            "cancelled": cancelled,
            "message": message,
        });
        let text = serde_json::to_string(&body).unwrap_or_else(|_| message.to_string());
        json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}})
    }

    async fn handle_generate_password(&self, id: &Value, message: &Value) -> Value {
        let Some(args) = message
            .get("params")
            .and_then(|p| p.get("arguments"))
            .and_then(Value::as_object)
        else {
            return tool_error(
                id,
                "Cannot generate password: 'arguments' must be an object with 'vault_name'.",
            );
        };
        let Some(raw_name) = args.get("vault_name").and_then(Value::as_str) else {
            return tool_error(
                id,
                "Cannot generate password: 'vault_name' must be a non-empty string.",
            );
        };
        let vault_name = raw_name.trim().to_string();
        if vault_name.is_empty() {
            return tool_error(
                id,
                "Cannot generate password: 'vault_name' must be a non-empty string.",
            );
        }
        let length = match args.get("length") {
            None | Some(Value::Null) => super::vault_fill::DEFAULT_PASSWORD_LENGTH,
            Some(Value::Number(n)) => match n.as_u64() {
                Some(len) => (len as usize).clamp(
                    super::vault_fill::MIN_PASSWORD_LENGTH,
                    super::vault_fill::MAX_PASSWORD_LENGTH,
                ),
                None => {
                    return tool_error(
                        id,
                        "Cannot generate password: 'length' must be a positive integer.",
                    );
                }
            },
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot generate password: 'length' must be a positive integer.",
                );
            }
        };
        let opt_bool = |field: &str, default: bool| -> Result<bool, Value> {
            match args.get(field) {
                None | Some(Value::Null) => Ok(default),
                Some(Value::Bool(b)) => Ok(*b),
                Some(_) => Err(tool_error(
                    id,
                    &format!("Cannot generate password: '{field}' must be a boolean."),
                )),
            }
        };
        let require_upper = match opt_bool("require_upper", true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let require_lower = match opt_bool("require_lower", true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let require_digit = match opt_bool("require_digit", true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let require_symbol = match opt_bool("require_symbol", true) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let symbols = match args.get("symbols") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return tool_error(
                    id,
                    "Cannot generate password: 'symbols' must be a string.",
                );
            }
        };
        let refs = match parse_target_refs(args, false) {
            Ok(r) => r,
            Err(why) => return tool_error(id, &why),
        };
        let tab_index = match parse_tab_index(args) {
            Ok(t) => t,
            Err(why) => return tool_error(id, &why),
        };

        // Fail closed on Vault availability, unlock status, and duplicate name BEFORE touching browser.
        let (Some(vault), Some(history)) = (&self.vault_ctx.vault, &self.vault_ctx.history) else {
            return tool_error(
                id,
                "SwarmHub Vault is not configured on this server. Configure Vault before generating and saving a password.",
            );
        };
        if let Err(why) = vault.check_can_create_blind(history, &vault_name) {
            return tool_error(id, &why);
        }

        // Validate password rules and generate CSPRNG password server-side.
        let spec = super::vault_fill::PasswordSpec {
            length,
            require_upper,
            require_lower,
            require_digit,
            require_symbol,
            symbols,
        };
        let password = match super::vault_fill::generate_password(&spec) {
            Ok(pw) => pw,
            Err(why) => return tool_error(id, &why),
        };
        let password_len = password.chars().count();
        let only_empty = refs.is_empty();

        // Preflight the page read-only before creating a Vault entry so we do not leave an
        // orphaned Vault secret if no visible password fields exist on the current page.
        let preflight = super::vault_fill::PasswordFillRequest {
            secret: None,
            refs: refs.clone(),
            only_empty,
            tab_index,
            expected_origin: None,
        };
        let expected_origin = match self.boxes.fill_password(&self.bot, preflight).await {
            Ok(seen) => Some(seen.origin),
            Err(why) => return tool_error(id, &why),
        };

        // Save directly into Vault BEFORE filling the form (zero bot read grant created).
        let (entry_id, revision) = match vault.create_blind(history, &vault_name, password.clone()) {
            Ok(pair) => pair,
            Err(why) => return tool_error(id, &super::vault_fill::scrub_secret(&why, &password)),
        };

        // Register for relay snapshot/evaluate redaction so the filled value can never echo back.
        let _ = super::secrets::remember(&self.data, &self.bot, [password.as_str()]);

        // Fill verified visible <input type="password"> fields via CDP.
        self.boxes.cancel_page_watch(&self.bot);
        let fill_req = super::vault_fill::PasswordFillRequest {
            secret: Some(password.clone()),
            refs,
            only_empty,
            tab_index,
            expected_origin,
        };
        let outcome = match self.boxes.fill_password(&self.bot, fill_req).await {
            Ok(out) => out,
            Err(why) => {
                vault.rollback_blind(history, &entry_id, revision);
                return tool_error(id, &super::vault_fill::scrub_secret(&why, &password));
            }
        };
        self.boxes.touch(&self.bot);

        let body = json!({
            "ok": true,
            "vault_name": vault_name,
            "vault_status": "saved",
            "filled_count": outcome.filled_count,
            "length": password_len,
            "origin": outcome.origin,
        });
        let text = serde_json::to_string(&body).unwrap_or_default();
        json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}})
    }

    async fn handle_fill_vault_secret(&self, id: &Value, message: &Value) -> Value {
        let Some(args) = message
            .get("params")
            .and_then(|p| p.get("arguments"))
            .and_then(Value::as_object)
        else {
            return tool_error(
                id,
                "Cannot fill Vault secret: 'arguments' must be an object with 'vault_name'.",
            );
        };
        let Some(raw_name) = args.get("vault_name").and_then(Value::as_str) else {
            return tool_error(
                id,
                "Cannot fill Vault secret: 'vault_name' must be a non-empty string.",
            );
        };
        let vault_name = raw_name.trim().to_string();
        if vault_name.is_empty() {
            return tool_error(
                id,
                "Cannot fill Vault secret: 'vault_name' must be a non-empty string.",
            );
        }
        let refs = match parse_target_refs(args, true) {
            Ok(r) => r,
            Err(why) => return tool_error(id, &why),
        };
        let tab_index = match parse_tab_index(args) {
            Ok(t) => t,
            Err(why) => return tool_error(id, &why),
        };

        let (Some(vault), Some(history)) = (&self.vault_ctx.vault, &self.vault_ctx.history) else {
            return tool_error(
                id,
                "SwarmHub Vault is not configured on this server.",
            );
        };
        // Preflight the browser target read-only BEFORE consuming a launch-scoped Vault approval
        // so a missing/non-password target or offline Browser Box never exhausts a one-time grant.
        let preflight = super::vault_fill::PasswordFillRequest {
            secret: None,
            refs: refs.clone(),
            only_empty: false,
            tab_index,
            expected_origin: None,
        };
        let expected_origin = match self.boxes.fill_password(&self.bot, preflight).await {
            Ok(seen) => Some(seen.origin),
            Err(why) => return tool_error(id, &why),
        };

        let secret = match vault.lookup_authorized_for_browser(
            history,
            &self.bot,
            &self.launch,
            &vault_name,
        ) {
            Ok(val) => val,
            Err(why) => return tool_error(id, &why),
        };

        // Register for relay snapshot/evaluate redaction so the filled value can never echo back.
        let _ = super::secrets::remember(&self.data, &self.bot, [secret.as_str()]);

        self.boxes.cancel_page_watch(&self.bot);
        let fill_req = super::vault_fill::PasswordFillRequest {
            secret: Some(secret.clone()),
            refs,
            only_empty: false,
            tab_index,
            expected_origin,
        };
        let outcome = match self.boxes.fill_password(&self.bot, fill_req).await {
            Ok(out) => out,
            Err(why) => {
                return tool_error(id, &super::vault_fill::scrub_secret(&why, &secret));
            }
        };
        self.boxes.touch(&self.bot);

        let body = json!({
            "ok": true,
            "vault_name": vault_name,
            "filled_count": outcome.filled_count,
            "origin": outcome.origin,
        });
        let text = serde_json::to_string(&body).unwrap_or_default();
        json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}})
    }

    /// Reads a new key from the page into the person's Vault card; the answer holds its length, never the key.
    async fn handle_fill_vault_card(&self, id: &Value, message: &Value) -> Value {
        let Some(args) = message.pointer("/params/arguments").and_then(Value::as_object) else {
            return tool_error(id, "Cannot fill the card: 'arguments' must be an object.");
        };
        let ask = match parse_tab_index(args).and_then(|tab| super::card_fill::Ask::parse(args, tab)) {
            Ok(ask) => ask,
            Err(why) => return tool_error(id, &why),
        };
        let (Some(vault), Some(history)) = (self.vault_ctx.vault.clone(), self.vault_ctx.history.clone()) else {
            return tool_error(id, "SwarmHub Vault is not configured on this server.");
        };
        self.boxes.cancel_page_watch(&self.bot);
        // Its own task: when the bot's connection ends half way, the fill still ends in a known state.
        let run = tokio::spawn(super::card_fill::purchase(
            self.boxes.clone(), self.data.clone(), vault, history, self.bot.clone(), self.launch.clone(), ask,
        ));
        match run.await {
            Ok(Ok(body)) => json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":body.to_string()}]}}),
            Ok(Err(why)) => tool_error(id, &why),
            Err(_) => tool_error(id, "Filling the card stopped unexpectedly. Do not press Pay. Reload the page and tell the person."),
        }
    }

    async fn handle_vault_capture(&self, id: &Value, message: &Value) -> Value {
        use super::vault_capture::{How, WAIT_DEFAULT, WAIT_MOST, capture};
        let Some(args) = message.pointer("/params/arguments").and_then(Value::as_object) else {
            return tool_error(id, "'arguments' must be an object with 'name', 'label' and 'description'.");
        };
        let text = |key: &str| match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.trim().to_owned())),
            Some(_) => Err(format!("'{key}' must be a non-empty string.")),
        };
        let parsed = (|| {
            let need = |key: &str| text(key)?.ok_or_else(|| format!("'{key}' is required."));
            let wait = match args.get("wait_seconds") {
                None | Some(Value::Null) => WAIT_DEFAULT,
                Some(value) => value.as_u64().filter(|s| (1..=WAIT_MOST).contains(s))
                    .ok_or_else(|| format!("'wait_seconds' must be 1 to {WAIT_MOST}."))?,
            };
            let how = How {
                press: text("press")?,
                target: text("target")?,
                tab_index: parse_tab_index(args)?,
                wait: Duration::from_secs(wait),
            };
            if how.press.is_none() && how.target.is_none() {
                return Err("Give 'press', the button that makes the key, or 'target', the element that holds it.".to_string());
            }
            Ok((need("name")?, text("for_bot")?, need("label")?, need("description")?, how))
        })();
        let (name, for_bot, label, description, how) = match parsed {
            Ok(parsed) => parsed,
            Err(why) => return tool_error(id, &why),
        };
        let (Some(vault), Some(history)) = (self.vault_ctx.vault.clone(), &self.vault_ctx.history) else {
            return tool_error(id, "SwarmHub Vault is not configured on this server.");
        };
        let order = match vault.capture_order(history, &self.bot, for_bot.as_deref(), &name) {
            Ok(order) => order,
            Err(why) => return tool_error(id, &why),
        };
        let (boxes, data, bot) = (self.boxes.clone(), self.data.clone(), self.bot.clone());
        // Its own task: once the button is pressed this must finish even if the agent goes away.
        let done = tokio::spawn(async move {
            let found = capture(&boxes, &data, &bot, &how).await?;
            vault.capture_waits(&data, &order, &found.host, &label, &description, &found.value)?;
            Ok::<_, String>(json!({
                "captured": true,
                "name": name,
                "for_bot": order.for_bot(),
                "host": found.host,
                "length": found.value.len(),
                "status": "waiting for the person",
                "next": "The person has one card in Vault that saves the key and lets that bot use it. That bot is woken with the decision. Do not poll and do not show the key. Close the site's dialog now: screenshots stay off while the key is shown.",
            }))
        })
        .await;
        match done {
            Ok(Ok(body)) => json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":body.to_string()}]}}),
            Ok(Err(why)) => tool_error(id, &why),
            Err(_) => tool_error(id, "The capture stopped unexpectedly. Look for a new key at the site and delete it."),
        }
    }

    /// Konrad's Pause in Chrome, in place of the box's take-over: every tool waits (a screenshot too, since the
    /// tab is his while paused), and `browser_take_back` asks him in the app to switch Pause off.
    fn take_over_chrome(&self, tool: &str) -> Option<Answer> {
        let paused = self.boxes.chrome.status().paused;
        match (paused, tool == TAKE_BACK) {
            (true, true) => {
                let (name, _) = self.boxes.asked(&self.bot, i64::MAX);
                self.boxes.chrome.ask_unpause(&name);
                answer_with(chrome::UNPAUSE_ASKED)
            }
            (true, false) => refuse_with(chrome::CHROME_PAUSED),
            (false, true) => answer_with(NOT_TAKEN),
            (false, false) => None,
        }
    }

    /// The answer to a call that does not reach Chrome: no uploads, no `/files` staging, no fallback to the box
    /// while Chrome is offline, and Konrad's Pause.
    fn chrome_gate(&self, tool: &str) -> Option<Answer> {
        if tool == FILE_UPLOAD {
            return refuse_with(chrome::NO_UPLOAD);
        }
        if tool == STAGE_FILE {
            return refuse_with(NO_STAGE_CHROME);
        }
        if tool == HAND_TO_PERSON {
            return refuse_with(NO_HAND_TO_PERSON_CHROME);
        }
        if tool == TOTP_CODE {
            return refuse_with("2FA (TOTP) keys are configured per Browser Box.");
        }
        if tool == PASSKEYS_LIST {
            return refuse_with("Virtual WebAuthn passkeys are managed per Browser Box (in Chrome mode, Chrome uses its own passkeys).");
        }
        if tool == WATCH_PAGE || tool == WATCH_CANCEL {
            return refuse_with(NO_WATCH_CHROME);
        }
        if tool == GENERATE_PASSWORD || tool == FILL_VAULT_SECRET {
            return refuse_with(NO_VAULT_FILL_CHROME);
        }
        if tool == FILL_VAULT_CARD {
            return refuse_with("browser_fill_vault_card is only available in Browser Box, never in the person's own Chrome.");
        }
        if tool == VAULT_CAPTURE {
            return refuse_with(NO_VAULT_CAPTURE_CHROME);
        }
        if !self.boxes.chrome.status().connected {
            return refuse_with(chrome::NOT_CONNECTED);
        }
        self.take_over_chrome(tool)
    }

    /// Copies one regular file from the bot's own host workspace into persistent Browser Box `/files`
    /// with proper `10001:10001` ownership and quota enforcement via `Boxes::write_file`.
    async fn stage_workspace_file(&self, message: &Value) -> Result<Value, String> {
        let args = message
            .get("params")
            .and_then(|p| p.get("arguments"))
            .and_then(Value::as_object)
            .ok_or_else(|| "Cannot stage file: missing arguments object.".to_string())?;
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "Cannot stage file: 'path' must be a string.".to_string())?;
        let custom_name = match args.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => {
                if !super::valid_box_filename(name) {
                    return Err(format!(
                        "Cannot stage file: destination file name '{name}' is not valid for the Browser Box."
                    ));
                }
                Some(name.clone())
            }
            Some(_) => {
                return Err("Cannot stage file: 'name' must be a string.".to_string());
            }
        };
        let root = self.boxes.bot_workspace(&self.bot).ok_or_else(|| {
            "Cannot stage file from host workspace: bot workspace folder could not be resolved."
                .to_string()
        })?;
        let (dest_name, bytes) = read_workspace_upload(&root, raw_path, custom_name).await?;
        let stored = self
            .boxes
            .write_file(&self.data, &self.bot, &dest_name, bytes)
            .await
            .map_err(files_error_message)?;
        let path = format!("/files/{}", stored.name);
        Ok(json!({
            "name": stored.name,
            "path": path,
            "size": stored.size,
            "modified_ms": stored.modified_ms,
        }))
    }

    /// Stages any host-workspace paths in a `browser_file_upload` call into the bot's isolated
    /// `/files` volume and rewrites them to `/files/<name>` before forwarding to the Browser Box.
    async fn stage_upload_paths(&self, message: &mut Value) -> Result<(), String> {
        let Some(paths) = message
            .get_mut("params")
            .and_then(|p| p.get_mut("arguments"))
            .and_then(|a| a.get_mut("paths"))
            .and_then(Value::as_array_mut)
        else {
            return Ok(());
        };
        let mut staged: Vec<(usize, String, Vec<u8>)> = Vec::new();
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut workspace_root: Option<PathBuf> = None;
        for (idx, entry) in paths.iter().enumerate() {
            let Some(raw) = entry.as_str() else {
                return Err("Cannot upload file: each path must be a string.".into());
            };
            if let Some(rest) = raw.strip_prefix("/files/") {
                if !super::valid_box_filename(rest) {
                    return Err(format!("Cannot upload '{raw}': invalid /files/ path."));
                }
                if !seen_names.insert(rest.to_owned()) {
                    return Err(format!(
                        "Cannot upload multiple files with the same file name '{rest}' in one call."
                    ));
                }
                continue;
            }
            let root = match &workspace_root {
                Some(root) => root,
                None => {
                    let resolved = self.boxes.bot_workspace(&self.bot).ok_or_else(|| {
                        "Cannot upload from host workspace: bot workspace folder could not be resolved.".to_string()
                    })?;
                    workspace_root.insert(resolved)
                }
            };
            let (name, bytes) = read_workspace_upload(root, raw, None).await?;
            if !seen_names.insert(name.clone()) {
                return Err(format!(
                    "Cannot upload multiple files with the same file name '{name}' in one call."
                ));
            }
            staged.push((idx, name, bytes));
        }
        for (idx, name, bytes) in staged {
            self.boxes
                .write_file(&self.data, &self.bot, &name, bytes)
                .await
                .map_err(files_error_message)?;
            paths[idx] = Value::String(format!("/files/{name}"));
        }
        Ok(())
    }

    /// Whether the upstream is a Chrome session that no longer holds the endpoint (`ChromeTool::current`).
    fn chrome_session_ended(&self) -> bool {
        self.upstream
            .as_ref()
            .is_some_and(|up| matches!(&up.hold, UpstreamHold::Chrome(tool) if !tool.current()))
    }

    // Reconnect and file preparation can yield after take_over. Linearize the actual
    // write with handoff publication on every attempt, including notifications.
    // Never hold the bot lock while connecting (which can acquire it again).
    async fn forward(&mut self, mode: Option<Mode>, message: &Value) -> Result<bool, String> {
        let tool = message["params"]["name"].as_str().unwrap_or_default();
        let read_only = mode == Some(Mode::Box) && is_read_only_box_inspection(tool, message);
        let mutation = mode == Some(Mode::Box) && !read_only;
        let _held = if mode == Some(Mode::Box) {
            let guard = self.boxes.start_lock(&self.bot).lock_owned().await;
            if crate::desktop::controlled(&self.key) {
                return Err(PAUSED.into());
            }
            if mutation {
                if let Some(wait) = self.boxes.active_handoff_or_release(&self.data, &self.bot)? {
                    return Err(waiting_for_person_error(&wait, crate::history::now()));
                }
                self.boxes.cancel_page_watch(&self.bot);
            }
            Some(guard)
        } else {
            None
        };
        let Some(up) = self.upstream.as_mut() else { return Ok(false) };
        let write = send(&mut up.write, message);
        // A stalled door must not block a handoff indefinitely while holding the per-bot lock.
        Ok(if _held.is_some() {
            matches!(timeout(REPLAY_WAIT, write).await, Ok(Ok(())))
        } else {
            write.await.is_ok()
        })
    }

    /// Handles one line from the agent; false ends the session. Only a single JSON object is
    /// relayed, and it goes out re-serialized, so the box sees exactly what was checked here.
    async fn from_client(&mut self, line: &[u8], box_lines: &mut mpsc::Receiver<(u64, Line)>) -> bool {
        let mut message: Value = match serde_json::from_slice(line) {
            Ok(Value::Object(object)) => Value::Object(object),
            Ok(Value::Array(_)) => return self.to_client(&rpc_error(&Value::Null, -32600, "Batches are not supported")).await,
            Ok(_) => return self.to_client(&rpc_error(&Value::Null, -32600, "Invalid Request")).await,
            Err(_) => return self.to_client(&rpc_error(&Value::Null, -32700, "Parse error")).await,
        };
        let method = message.get("method").and_then(Value::as_str).map(str::to_owned);
        let id = message.get("id").filter(|id| !id.is_null()).cloned();
        let Some(method) = method else {
            // The agent's answer to something the box asked; it belongs to that connection only.
            return match self.upstream.as_mut() {
                Some(up) => {
                    if send(&mut up.write, &message).await.is_err() {
                        return self.drop_upstream(STOPPED, None).await;
                    }
                    true
                }
                None => true,
            };
        };
        if method == "tools/call" && NOT_OFFERED.iter().any(|name| message["params"]["name"] == *name) {
            return match &id {
                Some(id) => self.to_client(&tool_error(id, REFUSED_TOOL)).await,
                None => true,
            };
        }
        if method == "tools/call" && let Some(id) = &id {
            // Checked at every call: the switch, and that this bot still has the browser (it can be given away).
            let refused = if super::enabled(&self.data) {
                self.boxes.check_present(&self.bot).err()
            } else {
                Some(TOOL_OFF.to_string())
            };
            if let Some(why) = refused {
                // A Chrome session is not kept for a bot that may not use it.
                if self
                    .upstream
                    .as_ref()
                    .is_some_and(|up| up.mode == Mode::Chrome)
                    && !self.drop_upstream(self.lost_text(), None).await
                {
                    return false;
                }
                return self.to_client(&tool_error(id, &why)).await;
            }
            if self.boxes.capture.busy(&self.bot) {
                return self.to_client(&tool_error(id, super::vault_capture::BUSY)).await;
            }
        }
        // Read once per tool call, and only there: the gate below and the connection (`reconnect`) use this one
        // reading, so a call never mixes the box's gating with a Chrome upstream. A mode that cannot be read
        // refuses the call; it is never taken as the box.
        let mode = if method == "tools/call" {
            match self.boxes.mode(&self.bot) {
                Ok(mode) => Some(mode),
                Err(why) => {
                    return match &id {
                        Some(id) => self.to_client(&tool_error(id, &why)).await,
                        None => true,
                    };
                }
            }
        } else {
            None
        };
        // Read the durable hold before dispatch, including on the first call of a new mission.
        // Reattach before a reply can release it, or a cold start would replace the held box.
        let mut wait = if mode == Some(Mode::Box) {
            drop(self.boxes.startup.read().await);
            match super::cleanup::handoff(&self.data, &self.bot) {
                Ok(wait) => wait,
                Err(why) => return match &id {
                    Some(id) => self.to_client(&tool_error(id, &why)).await,
                    None => true,
                },
            }
        } else {
            None
        };
        if wait.as_ref().is_some_and(|w| !w.is_expired(crate::history::now()))
            && !crate::desktop::controlled(&self.key)
            && self.boxes.running(&self.bot).is_none()
            && let Err(why) = self.boxes.ensure(&self.data, &self.bot).await
        {
            return match &id {
                Some(id) => self.to_client(&tool_error(id, &why)).await,
                None => true,
            };
        }
        if let Some(mode) = mode
            && let Some(id) = &id
        {
            // A switch of mode restarts the session: the other browser's calls in flight end, and the next
            // connection replays `initialize`.
            if self.upstream.as_ref().is_some_and(|up| up.mode != mode)
                && !self.drop_upstream(STOPPED, None).await
            {
                return false;
            }
            let tool = message["params"]["name"].as_str().unwrap_or_default().to_string();
            let answer = match mode {
                Mode::Chrome => self.chrome_gate(&tool),
                Mode::Box => self.take_over(&tool, &message, &mut wait).await,
            };
            if let Some(answer) = answer {
                return self.to_client(&answer(id)).await;
            }
            // Before the call runs: the first one can wait for the box to start.
            self.boxes.mark_browser_call(&self.launch, crate::history::now());
            if mode == Mode::Box && tool == HAND_TO_PERSON {
                let reply = self.handle_hand_to_person(id, &message).await;
                return self.to_client(&reply).await;
            }
            if mode == Mode::Box {
                let page = super::card_fill::BoxPage { boxes: &self.boxes, bot: &self.bot };
                super::card_fill::refresh_guard(
                    &page, &self.data, &self.bot, self.vault_ctx.vault.as_ref(), self.vault_ctx.history.as_ref(),
                ).await;
                let to_file = message.pointer("/params/arguments/filename").is_some_and(|name| !name.is_null());
                if let Some(why) = super::card_guard::refusal(&self.data, &self.bot, &tool, to_file) {
                    return self.to_client(&tool_error(id, why)).await;
                }
                if tool == "browser_evaluate" {
                    // Noted before it runs: no card is filled into a page that ran the bot's own code.
                    let loaders = super::card_fill::open_documents(&page).await.ok().filter(|open| !open.is_empty())
                        .and_then(|open| open.into_iter().map(|(_, loaders)| loaders).collect::<Option<Vec<_>>>())
                        .map(|loaders| loaders.concat());
                    if super::card_guard::note_code(&self.data, &self.bot, loaders).is_err() {
                        return self.to_client(&tool_error(id, "SwarmHub could not write its browser state, so browser_evaluate did not run. Tell the person.")).await;
                    }
                }
            }
            if mode == Mode::Box && tool == FILL_VAULT_CARD {
                let reply = self.handle_fill_vault_card(id, &message).await;
                return self.to_client(&reply).await;
            }
            if mode == Mode::Box && tool == WATCH_PAGE {
                let reply = self.handle_watch_page(id, &message).await;
                return self.to_client(&reply).await;
            }
            if mode == Mode::Box && tool == WATCH_CANCEL {
                let reply = self.handle_watch_cancel(id, &message);
                return self.to_client(&reply).await;
            }
            if mode == Mode::Box && tool == GENERATE_PASSWORD {
                let reply = self.handle_generate_password(id, &message).await;
                return self.to_client(&reply).await;
            }
            if mode == Mode::Box && tool == FILL_VAULT_SECRET {
                let reply = self.handle_fill_vault_secret(id, &message).await;
                return self.to_client(&reply).await;
            }
            if mode == Mode::Box && tool == VAULT_CAPTURE {
                let reply = self.handle_vault_capture(id, &message).await;
                return self.to_client(&reply).await;
            }
            if mode == Mode::Box {
                let to_file = message.pointer("/params/arguments/filename").is_some_and(|name| !name.is_null());
                let picture = super::vault_capture::is_picture(&tool);
                if let Some(why) = self.boxes.capture_shield(&self.data, &self.bot, picture, to_file).await {
                    return self.to_client(&tool_error(id, why)).await;
                }
            }
            if mode == Mode::Box
                && tool == TOTP_CODE
            {
                let issuer_or_id = message["params"]["arguments"]["issuer_or_id"].as_str();
                return self
                    .to_client(&answer_totp_code(id, &self.data, &self.bot, issuer_or_id))
                    .await;
            }
            if mode == Mode::Box && tool == PASSKEYS_LIST {
                let rp_id = match message.pointer("/params/arguments/rp_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.as_str()),
                    Some(_) => {
                        return self
                            .to_client(&tool_error(id, "Invalid rp_id: expected a string."))
                            .await;
                    }
                };
                return self
                    .to_client(&answer_passkeys_list(
                        id, &self.data, &self.bot, rp_id, self.boxes.webauthn_active(&self.bot),
                    ))
                    .await;
            }
            if mode == Mode::Box && tool == STAGE_FILE {
                self.boxes.cancel_page_watch(&self.bot);
                let reply = match self.stage_workspace_file(&message).await {
                    Ok(staged) => {
                        self.boxes.touch(&self.bot);
                        let text = serde_json::to_string(&staged).unwrap_or_default();
                        json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}})
                    }
                    Err(why) => tool_error(id, &why),
                };
                return self.to_client(&reply).await;
            }
            if mode == Mode::Box
                && tool == FILE_UPLOAD
                && let Err(why) = self.stage_upload_paths(&mut message).await
            {
                return self.to_client(&tool_error(id, &why)).await;
            }
            // Its session was ended from outside (a switch away and back, an unpair, a new holder): a new one.
            if self.chrome_session_ended() && !self.drop_upstream(chrome::DISCONNECTED, None).await
            {
                return false;
            }
        }
        if let Some(mode) = mode
            && id.is_none()
        {
            let tool = message["params"]["name"].as_str().unwrap_or_default();
            if matches!(
                tool,
                STAGE_FILE
                    | HAND_TO_PERSON
                    | TAKE_BACK
                    | TOTP_CODE
                    | PASSKEYS_LIST
                    | WATCH_PAGE
                    | WATCH_CANCEL
                    | GENERATE_PASSWORD
                    | FILL_VAULT_SECRET
                    | FILL_VAULT_CARD
                    | VAULT_CAPTURE
            ) {
                return true;
            }
            // Code run without an answer could not be noted, and a guarded card needs every call checked.
            if mode == Mode::Box && (tool == "browser_evaluate" || super::card_guard::active(&self.data, &self.bot)) {
                return true;
            }
            // Nobody hears an answer to this, so nothing is lost: no unseen picture or file around a captured key.
            if self.boxes.capture.busy(&self.bot)
                || super::vault_capture::is_picture(tool)
                || message.pointer("/params/arguments/filename").is_some()
            {
                return true;
            }
            // Only a live connection in the current mode can accept a notification.
            if self.upstream.as_ref().is_none_or(|up| up.mode != mode) {
                return true;
            }
            let held = match mode {
                Mode::Chrome => {
                    let status = self.boxes.chrome.status();
                    !status.connected || status.paused
                }
                Mode::Box => self.take_over(tool, &message, &mut wait).await.is_some(),
            };
            if held {
                return true; // Nobody would hear why it was refused: dropped.
            }
            if mode == Mode::Box
                && tool == FILE_UPLOAD
                && self.stage_upload_paths(&mut message).await.is_err()
            {
                return true;
            }
        }
        match method.as_str() {
            "initialize" => {
                self.initialize = Some(message.clone());
                let Some(id) = &id else { return true };
                let result = initialize_result(self.opening().initialize, &message, &self.boxes.image);
                return self.to_client(&json!({"jsonrpc":"2.0","id":id,"result":result})).await;
            }
            "notifications/initialized" => {
                // Sent to each box connection as it opens.
                self.initialized = Some(message);
                return true;
            }
            "ping" if self.upstream.is_none() => {
                let Some(id) = &id else { return true };
                return self.to_client(&json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
            }
            "logging/setLevel" if self.upstream.is_none() => {
                let Some(id) = &id else { return true };
                return self.to_client(&rpc_error(id, -32601, "Method not found")).await;
            }
            "tools/list" if self.upstream.is_none() => {
                let Some(id) = &id else { return true };
                let tools = self.opening().tools.unwrap_or_else(|| {
                    serde_json::from_str(KNOWN_TOOLS).expect("tools.json")
                });
                self.boxes.mark_mcp_tools_listed(&self.launch);
                return self.to_client(&json!({"jsonrpc":"2.0","id":id,"result":with_take_back(tools)})).await;
            }
            "resources/list" | "resources/templates/list" | "prompts/list" if self.upstream.is_none() => {
                let Some(id) = &id else { return true };
                let result = match method.as_str() {
                    "resources/list" => json!({"resources": []}),
                    "resources/templates/list" => json!({"resourceTemplates": []}),
                    _ => json!({"prompts": []}),
                };
                return self.to_client(&json!({"jsonrpc":"2.0","id":id,"result":result})).await;
            }
            _ => {}
        }
        let Some(id) = id else {
            // A notification: only a live box connection has any use for it.
            if self.upstream.is_some() && matches!(self.forward(mode, &message).await, Ok(false))
            {
                return self.drop_upstream(STOPPED, None).await;
            }
            return true;
        };
        let held_tabs = wait.is_some()
            && is_tabs_list_call(message["params"]["name"].as_str().unwrap_or_default(), &message);
        let flight = if method == "tools/call" {
            match self.boxes.capture.enter(&self.bot) {
                Ok(flight) => Some(flight),
                Err(why) => return self.to_client(&tool_error(&id, &why)).await,
            }
        } else {
            None
        };
        let mut why = String::new();
        // A write that fails finds a box that went away: one fresh connection is tried.
        for _ in 0..2 {
            if self.upstream.is_none()
                && let Err(failed) = self.reconnect(box_lines, mode).await
            {
                why = could_not_start(failed);
                break;
            }
            let sent = match self.forward(mode, &message).await {
                Err(why) => return self.to_client(&tool_error(&id, &why)).await,
                Ok(sent) => sent,
            };
            if sent {
                let now_inst = Instant::now();
                let tool = (method == "tools/call")
                    .then(|| message["params"]["name"].as_str().map(str::to_owned))
                    .flatten();
                self.upstream.as_mut().unwrap().last_call = now_inst;
                self.pending.insert(
                    id.to_string(),
                    Pending {
                        held_tabs,
                        _flight: flight,
                        id: id.clone(),
                        method: method.clone(),
                        tool,
                        started: now_inst,
                    },
                );
                if method == "tools/call" {
                    self.boxes.touch(&self.bot);
                }
                return true;
            }
            if !self.drop_upstream(self.lost_text(), None).await {
                return false;
            }
            why = could_not_start("the connection to the box was lost.".into());
        }
        self.to_client(&failed(&id, &method, &why)).await
    }

    /// Connects to the bot's browser tool in its mode (starting the box, or a Chrome-mode tool) and replays the
    /// session's opening to it. `mode` is the one a tool call's gate used; other requests read it here.
    async fn reconnect(
        &mut self,
        box_lines: &mut mpsc::Receiver<(u64, Line)>,
        mode: Option<Mode>,
    ) -> Result<(), String> {
        let mode = match mode {
            Some(mode) => mode,
            None => self.boxes.mode(&self.bot)?,
        };
        let (write, read, hold): (
            Box<dyn AsyncWrite + Send + Sync + Unpin>,
            Box<dyn tokio::io::AsyncRead + Send + Unpin>,
            _,
        ) = match mode {
            Mode::Box => {
                let stream = self
                    .boxes
                    .connect(&self.data, &self.bot, Service::Tool)
                    .await?;
                // Taken only now that a box runs, so it counts on that box.
                let held = self.boxes.tool(&self.bot);
                let (read, write) = stream.into_split();
                (Box::new(write), Box::new(read), UpstreamHold::Box(held))
            }
            Mode::Chrome => {
                // The tool already read its session's secret: what follows on its stdin is MCP.
                let (stdin, stdout, tool) =
                    self.boxes.start_chrome_tool(&self.data, &self.bot).await?;
                (
                    Box::new(stdin),
                    Box::new(stdout),
                    UpstreamHold::Chrome(tool),
                )
            }
        };
        self.connections += 1;
        let connection = self.connections;
        let reader = Reader(tokio::spawn(read_lines(
            BufReader::new(read),
            connection,
            self.box_tx.clone(),
        )));
        self.upstream = Some(Upstream {
            write,
            connection,
            mode,
            last_call: Instant::now(),
            _reader: reader,
            hold,
        });
        let replayed = self.replay(connection, box_lines).await;
        if replayed.is_err() {
            self.drop_upstream(self.lost_text(), None).await;
        }
        replayed
    }

    async fn replay(&mut self, connection: u64, box_lines: &mut mpsc::Receiver<(u64, Line)>) -> Result<(), String> {
        let Some(mut initialize) = self.initialize.clone() else { return Ok(()) };
        let lost = || "the browser box did not answer.".to_string();
        let id = Value::String(format!("swarmhub-replay-{connection}"));
        initialize["id"] = id.clone();
        // The box is asked for the version the client was told.
        let version = chosen_version(&initialize).to_string();
        // Params that are not an object (an array, a number, none) carry no version: an object replaces them.
        match initialize.get_mut("params") {
            Some(Value::Object(params)) => {
                params.insert("protocolVersion".into(), json!(version));
            }
            _ => initialize["params"] = json!({ "protocolVersion": version }),
        }
        let up = self.upstream.as_mut().ok_or_else(lost)?;
        send(&mut up.write, &initialize).await.map_err(|_| lost())?;
        let answered = timeout(REPLAY_WAIT, async {
            loop {
                match box_lines.recv().await {
                    Some((from, _)) if from != connection => continue,
                    Some((_, Line::Data(line))) => {
                        let reply: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
                        if reply.get("id") == Some(&id) {
                            return Ok(reply.get("result").cloned());
                        }
                        // Anything else the box says meanwhile (logs) still reaches the agent.
                        let mode = self.upstream.as_ref().map_or(Mode::Box, |up| up.mode);
                        send_line(&mut self.write, &masked(mode, line))
                            .await
                            .map_err(|_| lost())?;
                    }
                    _ => return Err(lost()),
                }
            }
        })
        .await;
        if let Some(mut result) = answered.map_err(|_| lost())?? {
            // Kept for later sessions' local `initialize`; the version is chosen per client.
            if let Some(result) = result.as_object_mut() {
                result.remove("protocolVersion");
            }
            self.remember(|o| o.initialize = Some(result));
        }
        if let Some(initialized) = self.initialized.clone() {
            let up = self.upstream.as_mut().ok_or_else(lost)?;
            send(&mut up.write, &initialized).await.map_err(|_| lost())?;
        }
        Ok(())
    }
}

fn files_error_message(err: super::FilesError) -> String {
    match err {
        super::FilesError::NotFound => "That file is not in the Browser Box.".into(),
        super::FilesError::TooLarge => format!(
            "Files in the Browser Box can be at most {} MB.",
            super::MAX_FILE_BYTES / (1024 * 1024)
        ),
        super::FilesError::QuotaExceeded => format!(
            "The Browser Box files folder is full (limit {} MB). Delete old files and try again.",
            super::MAX_TOTAL_FILES_BYTES / (1024 * 1024)
        ),
        super::FilesError::InvalidFile => {
            "That file name cannot be stored in the Browser Box.".into()
        }
        super::FilesError::Unavailable(why) => why,
    }
}

/// Validates and reads a host file inside `workspace_root` for staging into Browser Box `/files`.
/// Returns `(safe_filename, bytes)` on success, or a clear user-facing error message.
async fn read_workspace_upload(
    workspace_root: &Path,
    raw_path: &str,
    dest_name: Option<String>,
) -> Result<(String, Vec<u8>), String> {
    let workspace_root = workspace_root.to_path_buf();
    let raw_path = raw_path.to_string();
    tokio::task::spawn_blocking(move || {
        read_workspace_upload_blocking(&workspace_root, &raw_path, dest_name.as_deref())
    })
    .await
    .map_err(|_| "Cannot upload file: host file reader task failed.".to_string())?
}

fn read_workspace_upload_blocking(
    workspace_root: &Path,
    raw_path: &str,
    dest_name: Option<&str>,
) -> Result<(String, Vec<u8>), String> {
    if raw_path.is_empty() || raw_path.as_bytes().contains(&0) {
        return Err("Cannot upload file: path is empty or invalid.".into());
    }
    let canonical_root = fs::canonicalize(workspace_root).map_err(|_| {
        "Cannot upload from host workspace: your workspace folder does not exist.".to_string()
    })?;
    let root_meta = fs::metadata(&canonical_root).map_err(|_| {
        "Cannot upload from host workspace: your workspace folder is not accessible.".to_string()
    })?;
    if !root_meta.is_dir() {
        return Err("Cannot upload from host workspace: your workspace path is not a directory.".into());
    }

    let candidate = Path::new(raw_path);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };
    let canonical_file = fs::canonicalize(&resolved).map_err(|_| {
        format!("Cannot upload '{raw_path}': file not found in your workspace.")
    })?;
    if !canonical_file.starts_with(&canonical_root) {
        return Err(format!(
            "Cannot upload '{raw_path}': path must be inside your own workspace folder or /files/."
        ));
    }
    let meta = fs::metadata(&canonical_file).map_err(|_| {
        format!("Cannot upload '{raw_path}': could not read file metadata.")
    })?;
    if !meta.is_file() {
        return Err(format!("Cannot upload '{raw_path}': path is not a regular file."));
    }
    if meta.len() > super::MAX_FILE_BYTES as u64 {
        return Err(format!(
            "Cannot upload '{raw_path}': file exceeds the {} MB Browser Box limit.",
            super::MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    let name = match dest_name {
        Some(custom) => {
            if !super::valid_box_filename(custom) {
                return Err(format!(
                    "Cannot stage '{raw_path}': destination file name '{custom}' is not valid for the Browser Box."
                ));
            }
            custom.to_owned()
        }
        None => canonical_file
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| super::valid_box_filename(n))
            .map(str::to_owned)
            .ok_or_else(|| {
                format!("Cannot upload '{raw_path}': file name is not valid for the Browser Box.")
            })?,
    };

    let mut file = fs::File::open(&canonical_file).map_err(|_| {
        format!("Cannot upload '{raw_path}': could not open file.")
    })?;
    let opened_meta = file.metadata().map_err(|_| {
        format!("Cannot upload '{raw_path}': could not read file metadata.")
    })?;
    if !opened_meta.is_file() {
        return Err(format!("Cannot upload '{raw_path}': path is not a regular file."));
    }
    if opened_meta.len() > super::MAX_FILE_BYTES as u64 {
        return Err(format!(
            "Cannot upload '{raw_path}': file exceeds the {} MB Browser Box limit.",
            super::MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    let limit = super::MAX_FILE_BYTES as u64 + 1;
    let mut bytes = Vec::with_capacity((opened_meta.len() as usize).min(super::MAX_FILE_BYTES));
    (&mut file)
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|_| format!("Cannot upload '{raw_path}': could not read file."))?;
    if bytes.len() > super::MAX_FILE_BYTES {
        return Err(format!(
            "Cannot upload '{raw_path}': file exceeds the {} MB Browser Box limit.",
            super::MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    Ok((name, bytes))
}

fn parse_target_refs(
    args: &serde_json::Map<String, Value>,
    allow_single_ref: bool,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if allow_single_ref {
        match args.get("ref") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err("'ref' must be a non-empty string.".into());
                }
                out.push(trimmed.to_string());
            }
            Some(_) => return Err("'ref' must be a string.".into()),
        }
    }
    match args.get("refs") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err("Each entry in 'refs' must be a string.".into());
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err("Each entry in 'refs' must be a non-empty string.".into());
                }
                out.push(trimmed.to_string());
            }
        }
        Some(_) => return Err("'refs' must be an array of strings.".into()),
    }
    Ok(out)
}

fn parse_tab_index(args: &serde_json::Map<String, Value>) -> Result<Option<u64>, String> {
    match args.get("tab_index") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| "'tab_index' must be a non-negative integer.".into()),
        Some(_) => Err("'tab_index' must be a non-negative integer.".into()),
    }
}

fn answer_totp_code(id: &Value, data: &Path, bot: &str, issuer_or_id: Option<&str>) -> Value {
    let format_labels = |items: &[super::keys::TotpView]| -> String {
        items
            .iter()
            .map(|t| {
                if t.account.is_empty() {
                    format!("{} (id: {})", t.issuer, t.id)
                } else {
                    format!("{} — {} (id: {})", t.issuer, t.account, t.id)
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let text = match super::keys::lookup_totp_code_for_bot(data, bot, issuer_or_id) {
        Ok(super::keys::TotpLookup::NoneConfigured) => {
            "No 2FA (TOTP) keys are configured in this Browser Box. Add one in the SwarmHub app under Desktop → Passkeys & 2FA.".to_string()
        }
        Ok(super::keys::TotpLookup::Single(c)) => {
            let who = if c.account.is_empty() {
                c.issuer
            } else {
                format!("{} ({})", c.issuer, c.account)
            };
            format!("2FA code for {who}: {} (valid for {}s)", c.code, c.seconds_remaining)
        }
        Ok(super::keys::TotpLookup::Multiple(items)) => {
            format!(
                "Multiple 2FA keys matched. Call browser_totp_code with issuer_or_id set to one of: {}",
                format_labels(&items)
            )
        }
        Ok(super::keys::TotpLookup::NotFound(items)) => {
            format!(
                "No 2FA key matched that query. Available 2FA keys: {}",
                format_labels(&items)
            )
        }
        Err(why) => return tool_error(id, &why),
    };
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}})
}

fn answer_passkeys_list(
    id: &Value,
    data: &Path,
    bot: &str,
    rp_id: Option<&str>,
    active: bool,
) -> Value {
    let views = match super::keys::list_views(data, bot) {
        Ok(v) => v,
        Err(why) => return tool_error(id, &why),
    };
    let filter = rp_id.map(str::trim).filter(|s| !s.is_empty());
    let filter_lower = filter.map(|s| s.to_ascii_lowercase());
    let passkeys: Vec<Value> = views
        .passkeys
        .into_iter()
        .filter(|p| match &filter_lower {
            Some(q) => p.rp_id.to_ascii_lowercase().contains(q),
            None => true,
        })
        .map(|p| {
            json!({
                "rpId": p.rp_id,
                "userName": p.user_name,
                "signCount": p.sign_count,
                "createdAtMs": p.created_at_ms,
                "lastUsedAtMs": p.last_used_at_ms,
            })
        })
        .collect();
    let payload = json!({
        "virtualAuthenticatorActive": active,
        "protocol": "ctap2",
        "rpIdFilter": filter,
        "passkeys": passkeys,
        "note": "Browser Box automatically attaches a persistent CTAP2 virtual WebAuthn authenticator to every tab. Passkeys registered on sites (Google, GitHub, Stripe, etc.) are persisted encrypted and automatically replayed on future sign-ins without touching a phone.",
    });
    let text = serde_json::to_string(&payload).unwrap_or_default();
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}]}})
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
