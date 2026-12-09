//! Direct-API Streaming "Fast Front Desk" (Item 1) & Adaptive Thinking Effort (Item 4).
//!
//! When configured with a direct Gemini or OpenAI-compatible API key (via workspace
//! `fast-desk.json` or environment variables), human messages to a bot are triaged over a
//! low-latency direct SSE stream using the bot's compact memory (`bots::memory`, <= 4 KB)
//! and recent exchanges:
//!
//! - `MODE: DIRECT` — conversational Q&A, status checks, brainstorming (no tools needed):
//!   streams tokens live via `live_reply::Drafts` -> `events` SSE even while the heavy CLI
//!   lane is busy, commits the final reply cleanly to `journal` and `bot_history`, and queues
//!   a deferred `[Fast-desk answered ...]` coherence note in `bot_outbox`.
//! - `MODE: ESCALATE <low|medium|high>` — needs tools, code, files, builds, or deep work:
//!   streams an immediate 1-sentence contextual acknowledgement live and forwards the turn
//!   to the heavy CLI lane tagged with the adaptive `EffortHint`.
//!
//! When unconfigured (no direct API key/config), everything falls back gracefully to the
//! existing `quick_ack` and heavy CLI lane with heuristic adaptive effort classification.

use crate::{
    Workspace,
    bots::{self, memory, rules},
    history::{History, State as DeliveryState, StoreError, now},
    live_reply::Drafts,
    runtimes::{ModelAgent, is_banned_model},
    secret_mask,
};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fmt,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

const CONFIG_FILE: &str = "fast-desk.json";
const MAX_CONFIG_BYTES: u64 = 16 * 1024;
const DEFAULT_GEMINI_BASE: &str = "https://generativelanguage.googleapis.com";
const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-flash";
const DEFAULT_OPENAI_BASE: &str = "https://api.openai.com/v1";
const DEFAULT_OPENAI_MODEL: &str = "gpt-4o-mini";
const DEFAULT_TIMEOUT_MS: u64 = 20_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RECENT_MESSAGES_LIMIT: usize = 15;
const MAX_HEADER_BUFFER_BYTES: usize = 160;
const MAX_REPLY_BYTES: usize = 24 * 1024;
const MAX_COHERENCE_CHARS: usize = 360;

/// Adaptive thinking effort hint propagated to heavy CLI turns and launches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EffortHint {
    Low,
    Medium,
    High,
}

impl EffortHint {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" | "minimal" | "easy" => Some(Self::Low),
            "medium" | "med" | "normal" => Some(Self::Medium),
            "high" | "hard" | "max" | "xhigh" => Some(Self::High),
            _ => None,
        }
    }

    /// Lightweight heuristic classifier used when Fast Front Desk is unconfigured or unavailable:
    /// - Short conversational Q&A / status / greetings -> `Low`
    /// - Architecture, debugging, multi-step, code/perf/security analysis -> `High`
    /// - Normal tasks -> `Medium`
    pub(crate) fn classify_heuristic(text: &str) -> Self {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Self::Low;
        }
        let lower = trimmed.to_ascii_lowercase();
        let line_count = trimmed.lines().filter(|l| !l.trim().is_empty()).count();
        let char_count = trimmed.chars().count();

        const HIGH_SIGNALS: &[&str] = &[
            "architect",
            "architecture",
            "refactor",
            "debug",
            "root cause",
            "investigate",
            "migration",
            "migrate",
            "security",
            "audit",
            "benchmark",
            "optimize",
            "performance",
            "deadlock",
            "race condition",
            "memory leak",
            "stack trace",
            "backtrace",
            "design doc",
            "multi-step",
            "end-to-end",
            "implement ",
            "rewrite",
        ];
        if trimmed.contains("```")
            || char_count > 360
            || line_count >= 5
            || HIGH_SIGNALS.iter().any(|kw| lower.contains(kw))
        {
            return Self::High;
        }

        const MEDIUM_ACTION_SIGNALS: &[&str] = &[
            "fix ",
            "edit ",
            "write ",
            "create ",
            "update ",
            "delete ",
            "remove ",
            "run ",
            "build ",
            "test ",
            "commit",
            "deploy",
            "merge",
            "pr ",
            "pull request",
            "helper",
            "patch",
            "file ",
            "cargo ",
            "git ",
            "docker",
            "sql",
        ];
        if MEDIUM_ACTION_SIGNALS.iter().any(|kw| lower.contains(kw)) {
            return Self::Medium;
        }

        const LOW_STATUS_SIGNALS: &[&str] = &[
            "status",
            "progress",
            "update?",
            "how is ",
            "how's ",
            "what are ",
            "what's ",
            "where are we",
            "summary",
            "recap",
            "thanks",
            "thank you",
            "sounds good",
            "got it",
            "ok",
            "okay",
            "hi",
            "hello",
            "hey",
            "ping",
            "brainstorm",
            "thoughts on",
            "what do you think",
            "explain ",
            "why did ",
        ];
        if char_count <= 160
            && line_count <= 2
            && (LOW_STATUS_SIGNALS.iter().any(|kw| lower.contains(kw)) || trimmed.ends_with('?'))
        {
            return Self::Low;
        }

        if char_count <= 48 && line_count == 1 {
            return Self::Low;
        }

        Self::Medium
    }
}

/// Per-bot adaptive effort override stored in `bot_state` under `effort_override:<bot_id>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffortOverride {
    Off,
    Fixed(EffortHint),
}

fn adaptive_effort_globally_disabled() -> bool {
    std::env::var("SWARMHUB_ADAPTIVE_EFFORT")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

pub(crate) fn bot_effort_override(db: &Connection, bot_id: &str) -> Option<EffortOverride> {
    let key = format!("effort_override:{}", bot_id.to_ascii_lowercase());
    let raw: Option<String> = db
        .query_row("SELECT value FROM bot_state WHERE key = ?1", [&key], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    let raw = raw?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" | "false" | "0" => Some(EffortOverride::Off),
        "auto" | "" => None,
        other => EffortHint::parse(other).map(EffortOverride::Fixed),
    }
}

#[cfg(test)]
pub(crate) fn set_bot_effort_override(
    db: &Connection,
    bot_id: &str,
    value: &str,
) -> rusqlite::Result<()> {
    let key = format!("effort_override:{}", bot_id.to_ascii_lowercase());
    db.execute(
        "INSERT INTO bot_state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Resolves the effective effort hint for `bot_id`, honoring global opt-out and per-bot overrides.
pub(crate) fn resolve_effort_for_bot(
    db: &Connection,
    bot_id: Option<&str>,
    triaged: Option<EffortHint>,
    fallback_text: Option<&str>,
) -> Option<EffortHint> {
    if adaptive_effort_globally_disabled() {
        return None;
    }
    if let Some(id) = bot_id {
        match bot_effort_override(db, id) {
            Some(EffortOverride::Off) => return None,
            Some(EffortOverride::Fixed(fixed)) => return Some(fixed),
            None => {}
        }
    }
    triaged.or_else(|| fallback_text.map(EffortHint::classify_heuristic))
}

/// Persists the most recent triaged effort for `bot_id` into `bot_state` so cold/rotated
/// heavy CLI launches and inspection endpoints observe it.
pub(crate) fn record_turn_effort(
    db: &Connection,
    bot_id: &str,
    effort: EffortHint,
    source: &str,
) -> rusqlite::Result<()> {
    let key = format!("turn_effort:{}", bot_id.to_ascii_lowercase());
    let value = json!({
        "effort": effort.as_str(),
        "source": source,
        "at_ms": now(),
    })
    .to_string();
    db.execute(
        "INSERT INTO bot_state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Reads the most recently recorded turn effort for `bot_id` (if recent, within 15 minutes).
pub(crate) fn latest_turn_effort(db: &Connection, bot_id: &str) -> Option<EffortHint> {
    if adaptive_effort_globally_disabled() {
        return None;
    }
    match bot_effort_override(db, bot_id) {
        Some(EffortOverride::Off) => return None,
        Some(EffortOverride::Fixed(fixed)) => return Some(fixed),
        None => {}
    }
    let key = format!("turn_effort:{}", bot_id.to_ascii_lowercase());
    let raw: String = db
        .query_row("SELECT value FROM bot_state WHERE key = ?1", [&key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let at_ms = val["at_ms"].as_i64().unwrap_or(0);
    if now().saturating_sub(at_ms) > 15 * 60 * 1_000 {
        return None;
    }
    val["effort"].as_str().and_then(EffortHint::parse)
}

/// Harness-specific CLI flags for `EffortHint`.
pub(crate) fn harness_effort_args(agent: ModelAgent, effort: EffortHint) -> Vec<OsString> {
    let level = effort.as_str();
    match agent {
        ModelAgent::Antigravity | ModelAgent::Claude => {
            vec![OsString::from("--effort"), OsString::from(level)]
        }
        ModelAgent::Codex => {
            vec![
                OsString::from("-c"),
                OsString::from(format!("model_reasoning_effort=\"{level}\"")),
            ]
        }
        ModelAgent::OpenCode | ModelAgent::Gemini => Vec::new(),
    }
}

/// Maps tiered Antigravity model IDs (ending in `-low` / `-medium` / `-high`) to match
/// `effort`, while leaving non-tiered models and other harnesses untouched and never
/// producing banned model IDs.
pub(crate) fn map_model_for_effort(
    agent: ModelAgent,
    model: Option<&str>,
    effort: EffortHint,
) -> Option<String> {
    let raw = model?.trim();
    if raw.is_empty() || is_banned_model(raw) {
        return None;
    }
    if !matches!(agent, ModelAgent::Antigravity) {
        return Some(raw.to_owned());
    }
    for suffix in ["-low", "-medium", "-high"] {
        if let Some(stem) = raw.strip_suffix(suffix) {
            let candidate = format!("{stem}-{}", effort.as_str());
            if !is_banned_model(&candidate) {
                return Some(candidate);
            }
        }
    }
    Some(raw.to_owned())
}

/// Direct API provider supported by Fast Front Desk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Provider {
    Gemini,
    OpenAi,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default = "default_true")]
    enabled: bool,
    provider: Option<Provider>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    timeout_ms: Option<u64>,
}

fn default_true() -> bool {
    true
}

/// Runtime configuration for the Direct-API Fast Front Desk.
#[derive(Clone)]
pub(crate) struct FastDeskConfig {
    pub provider: Provider,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub timeout: Duration,
}

impl fmt::Debug for FastDeskConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FastDeskConfig")
            .field("provider", &self.provider)
            .field("api_key", &"[REDACTED]")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl FastDeskConfig {
    /// Loads Fast Front Desk configuration from `<journal_dir>/fast-desk.json` or environment
    /// variables. Returns `None` when disabled or when no API key is configured.
    pub(crate) fn load(journal_path: &Path) -> Option<Self> {
        let env_lookup = |k: &str| std::env::var(k).ok();
        Self::load_with_env(journal_path, env_lookup)
    }

    pub(crate) fn load_with_env(
        journal_path: &Path,
        env_var: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        if env_var("SWARMHUB_FAST_DESK")
            .as_deref()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
        {
            return None;
        }

        let file_cfg = read_file_config(&journal_path.with_file_name(CONFIG_FILE));
        if let Some(cfg) = &file_cfg
            && !cfg.enabled
        {
            return None;
        }

        let env_nonempty = |name: &str| {
            env_var(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };

        let explicit_provider = file_cfg
            .as_ref()
            .and_then(|c| c.provider)
            .or_else(|| {
                env_nonempty("SWARMHUB_FAST_DESK_PROVIDER").and_then(|p| match p.to_ascii_lowercase().as_str() {
                    "gemini" | "google" => Some(Provider::Gemini),
                    "openai" | "openai-compatible" | "compatible" => Some(Provider::OpenAi),
                    _ => None,
                })
            });

        let file_key = file_cfg
            .as_ref()
            .and_then(|c| c.api_key.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let gemini_env_key =
            env_nonempty("SWARMHUB_FAST_DESK_GEMINI_API_KEY").or_else(|| env_nonempty("GEMINI_API_KEY"));
        let openai_env_key =
            env_nonempty("SWARMHUB_FAST_DESK_OPENAI_API_KEY").or_else(|| env_nonempty("OPENAI_API_KEY"));

        let (provider, api_key) = match explicit_provider {
            Some(Provider::Gemini) => {
                let key = file_key.or(gemini_env_key)?;
                (Provider::Gemini, key)
            }
            Some(Provider::OpenAi) => {
                let key = file_key.or(openai_env_key)?;
                (Provider::OpenAi, key)
            }
            None => {
                if let Some(key) = gemini_env_key {
                    (Provider::Gemini, key)
                } else if let Some(key) = openai_env_key {
                    (Provider::OpenAi, key)
                } else if let Some(key) = file_key {
                    (Provider::Gemini, key)
                } else {
                    return None;
                }
            }
        };

        let base_url = file_cfg
            .as_ref()
            .and_then(|c| c.base_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| env_nonempty("SWARMHUB_FAST_DESK_BASE_URL"))
            .or_else(|| match provider {
                Provider::Gemini => env_nonempty("GEMINI_BASE_URL"),
                Provider::OpenAi => env_nonempty("SWARMHUB_FAST_DESK_OPENAI_BASE_URL")
                    .or_else(|| env_nonempty("OPENAI_BASE_URL")),
            })
            .unwrap_or_else(|| match provider {
                Provider::Gemini => DEFAULT_GEMINI_BASE.to_owned(),
                Provider::OpenAi => DEFAULT_OPENAI_BASE.to_owned(),
            });

        let model = file_cfg
            .as_ref()
            .and_then(|c| c.model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| env_nonempty("SWARMHUB_FAST_DESK_MODEL"))
            .unwrap_or_else(|| match provider {
                Provider::Gemini => DEFAULT_GEMINI_MODEL.to_owned(),
                Provider::OpenAi => DEFAULT_OPENAI_MODEL.to_owned(),
            });

        if is_banned_model(&model) {
            return None;
        }

        let timeout_ms = file_cfg
            .as_ref()
            .and_then(|c| c.timeout_ms)
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1_000, 60_000);

        Some(Self {
            provider,
            api_key,
            base_url: base_url.trim_end_matches('/').to_owned(),
            model,
            timeout: Duration::from_millis(timeout_ms),
        })
    }

    fn endpoint_url(&self) -> String {
        match self.provider {
            Provider::Gemini => format!(
                "{}/v1beta/models/{}:streamGenerateContent?alt=sse",
                self.base_url, self.model
            ),
            Provider::OpenAi => format!("{}/chat/completions", self.base_url),
        }
    }
}

fn read_file_config(path: &Path) -> Option<FileConfig> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// Defense-in-depth redaction applied to all Fast Front Desk streamed and committed output.
pub(crate) fn redact_output(text: &str, api_key: &str) -> String {
    let mut masked = secret_mask::mask(text);
    if api_key.len() >= 8 && masked.contains(api_key) {
        masked = masked.replace(api_key, "[secret hidden: API key]");
    }
    for (k, v) in std::env::vars() {
        if (k.starts_with("SWARMHUB_") || k.starts_with("HC_") || k.ends_with("_API_KEY"))
            && v.len() >= 12
            && masked.contains(&v)
        {
            masked = masked.replace(&v, "[secret hidden: credential]");
        }
    }
    masked
}

/// One recent exchange line fed to Fast Front Desk.
#[derive(Clone, Debug)]
pub(crate) struct RecentMessage {
    pub role: &'static str,
    pub text: String,
}

/// Full context bundle fed to the Fast Front Desk model for triage.
#[derive(Clone, Debug)]
pub(crate) struct TriageContext {
    pub bot_name: String,
    pub bot_instructions: String,
    pub memory: String,
    pub recent_messages: Vec<RecentMessage>,
    pub user_message: String,
}

/// Structured first-line routing decision parsed from the Fast Front Desk stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Direct,
    Escalate(EffortHint),
}

/// Final result of a Fast Front Desk triage & streaming pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Direct { reply: String },
    Escalate { effort: EffortHint, ack: Option<String> },
}

/// Incremental SSE frame parser supporting arbitrary TCP chunk boundaries, `\r\n` & `\n`,
/// comments (`: ...`), and multi-line `data:` fields.
#[derive(Default)]
pub(crate) struct SseParser {
    line_buf: Vec<u8>,
    data_lines: Vec<String>,
}

impl SseParser {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                if self.line_buf.last() == Some(&b'\r') {
                    self.line_buf.pop();
                }
                let line = String::from_utf8_lossy(&self.line_buf).into_owned();
                self.line_buf.clear();
                self.handle_line(line, &mut events);
            } else {
                self.line_buf.push(b);
            }
        }
        events
    }

    pub(crate) fn finish(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        if !self.line_buf.is_empty() {
            if self.line_buf.last() == Some(&b'\r') {
                self.line_buf.pop();
            }
            let line = String::from_utf8_lossy(&self.line_buf).into_owned();
            self.line_buf.clear();
            self.handle_line(line, &mut events);
        }
        if !self.data_lines.is_empty() {
            events.push(self.data_lines.join("\n"));
            self.data_lines.clear();
        }
        events
    }

    fn handle_line(&mut self, line: String, events: &mut Vec<String>) {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                events.push(self.data_lines.join("\n"));
                self.data_lines.clear();
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            self.data_lines.push(value.to_owned());
        }
    }
}

/// Extracts text deltas from a single SSE `data` payload for the given provider.
/// Returns `Ok(None)` for `[DONE]` or empty keepalive chunks.
pub(crate) fn extract_sse_delta(provider: Provider, data: &str) -> Option<String> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    match provider {
        Provider::Gemini => {
            let parts = val.get("candidates")?.get(0)?.get("content")?.get("parts")?.as_array()?;
            let mut out = String::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        Provider::OpenAi => {
            let text = val
                .get("choices")?
                .get(0)?
                .get("delta")?
                .get("content")?
                .as_str()?;
            (!text.is_empty()).then(|| text.to_owned())
        }
    }
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

/// Parses the structured first routing line (and any inline reply/ack text on the same line):
/// - `MODE: DIRECT`
/// - `MODE: ESCALATE low|medium|high`
fn parse_route_prefix<'a>(line: &'a str, fallback_effort: EffortHint) -> Option<(Route, &'a str)> {
    let inner = line
        .trim_end_matches(['\r', '\n'])
        .trim_start()
        .trim_start_matches('`')
        .trim_start();
    let after_mode = strip_ascii_prefix(inner, "MODE:")?.trim_start();
    if let Some(after_direct) = strip_ascii_prefix(after_mode, "DIRECT") {
        let tail = if after_direct.is_empty() {
            ""
        } else if let Some(rest) = after_direct.strip_prefix(':') {
            rest.trim_start_matches(['`', ' ', '\t'])
        } else if let Some(rest) = after_direct.strip_prefix('`') {
            rest.trim_start_matches(['`', ':', ' ', '\t'])
        } else if after_direct.starts_with([' ', '\t', '\r']) {
            after_direct.trim_start_matches([' ', '\t', '\r'])
        } else {
            return None;
        };
        return Some((Route::Direct, tail));
    }
    if let Some(after_esc) = strip_ascii_prefix(after_mode, "ESCALATE") {
        let valid_boundary = after_esc.is_empty()
            || after_esc.starts_with([' ', '\t', '\r', ':', '`']);
        if valid_boundary {
            let tail = after_esc.trim_start_matches(['`', ':', ' ', '\t', '<', '>']);
            let token_end = tail
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '>' | '<' | '|' | ',' | '.' | '`')
                })
                .unwrap_or(tail.len());
            let token = &tail[..token_end];
            let (effort, rest) = match EffortHint::parse(token) {
                Some(eff) => (
                    eff,
                    tail[token_end..].trim_start_matches(['`', '>', ':', ' ', '\t']),
                ),
                None => (fallback_effort, tail),
            };
            return Some((Route::Escalate(effort), rest));
        }
    }
    None
}

/// Incremental state machine that parses the first routing line and then streams body deltas.
pub(crate) struct TriageStream {
    fallback_effort: EffortHint,
    header_buf: String,
    route: Option<Route>,
    body: String,
}

impl TriageStream {
    pub(crate) fn new(fallback_effort: EffortHint) -> Self {
        Self {
            fallback_effort,
            header_buf: String::new(),
            route: None,
            body: String::new(),
        }
    }

    pub(crate) fn route(&self) -> Option<Route> {
        self.route
    }

    /// Feeds a raw text delta from the SSE stream. Returns any new body text ready to stream live.
    pub(crate) fn push(&mut self, delta: &str) -> Option<String> {
        if delta.is_empty() {
            return None;
        }
        if self.route.is_some() {
            let take = remaining_capacity(self.body.len(), delta);
            if take.is_empty() {
                return None;
            }
            self.body.push_str(take);
            return Some(take.to_owned());
        }

        self.header_buf.push_str(delta);
        if let Some(nl) = self.header_buf.find('\n') {
            let first_line = self.header_buf[..nl].to_owned();
            let rest = self.header_buf[nl + 1..].to_owned();
            self.header_buf.clear();
            if let Some((route, inline_tail)) = parse_route_prefix(&first_line, self.fallback_effort) {
                self.route = Some(route);
                let trimmed_rest = rest.trim_start_matches(['\r', '\n']);
                let initial = match (inline_tail.is_empty(), trimmed_rest.is_empty()) {
                    (true, true) => String::new(),
                    (true, false) => trimmed_rest.to_owned(),
                    (false, true) => inline_tail.to_owned(),
                    (false, false) => format!("{inline_tail}\n{trimmed_rest}"),
                };
                let take = remaining_capacity(self.body.len(), &initial);
                if !take.is_empty() {
                    self.body.push_str(take);
                    return Some(take.to_owned());
                }
                return None;
            }
            // Model omitted the structured header: fail-safe to ESCALATE so tool-needing turns
            // are never silently dropped, while treating the first line as contextual ack text.
            self.route = Some(Route::Escalate(self.fallback_effort));
            let combined = format!("{first_line}\n{rest}");
            let take = remaining_capacity(self.body.len(), combined.trim_start());
            if !take.is_empty() {
                self.body.push_str(take);
                return Some(take.to_owned());
            }
            return None;
        }

        // Guard against a model emitting a long paragraph without any newline or MODE prefix.
        if self.header_buf.len() >= MAX_HEADER_BUFFER_BYTES {
            let buffered = std::mem::take(&mut self.header_buf);
            if let Some((route, inline_tail)) = parse_route_prefix(&buffered, self.fallback_effort) {
                self.route = Some(route);
                let take = remaining_capacity(self.body.len(), inline_tail);
                if !take.is_empty() {
                    self.body.push_str(take);
                    return Some(take.to_owned());
                }
                return None;
            }
            self.route = Some(Route::Escalate(self.fallback_effort));
            let take = remaining_capacity(self.body.len(), buffered.trim_start());
            if !take.is_empty() {
                self.body.push_str(take);
                return Some(take.to_owned());
            }
        }
        None
    }

    /// Finalizes the stream at EOF and produces the parsed `Outcome`.
    pub(crate) fn finish(mut self, api_key: &str) -> Option<Outcome> {
        if self.route.is_none() && !self.header_buf.trim().is_empty() {
            let buffered = std::mem::take(&mut self.header_buf);
            if let Some((route, inline_tail)) = parse_route_prefix(&buffered, self.fallback_effort) {
                self.route = Some(route);
                let take = remaining_capacity(self.body.len(), inline_tail);
                self.body.push_str(take);
            } else {
                self.route = Some(Route::Escalate(self.fallback_effort));
                let take = remaining_capacity(self.body.len(), buffered.trim());
                self.body.push_str(take);
            }
        }
        let route = self.route?;
        let cleaned = redact_output(self.body.trim(), api_key);
        match route {
            Route::Direct => {
                if cleaned.is_empty() {
                    None
                } else {
                    Some(Outcome::Direct { reply: cleaned })
                }
            }
            Route::Escalate(effort) => {
                let ack = crate::quick_ack::clean(&cleaned);
                Some(Outcome::Escalate { effort, ack })
            }
        }
    }
}

fn remaining_capacity(current: usize, slice: &str) -> &str {
    let rem = MAX_REPLY_BYTES.saturating_sub(current);
    if slice.len() <= rem {
        return slice;
    }
    let mut end = rem;
    while end > 0 && !slice.is_char_boundary(end) {
        end -= 1;
    }
    &slice[..end]
}

fn build_triage_prompts(ctx: &TriageContext) -> (String, String) {
    let instructions_preview = memory::one_line(&ctx.bot_instructions, 320);
    let system = format!(
        "You are the Fast Front Desk for SwarmHub bot \"{name}\".\n\
         Your job is ultra-fast triage and response using ONLY the provided Bot Memory and recent conversation.\n\
         You have NO tools, NO shell, NO file access, and NO web access.\n\n\
         Output format (MANDATORY):\n\
         Line 1 MUST be EXACTLY one of:\n\
         - MODE: DIRECT\n\
         - MODE: ESCALATE low\n\
         - MODE: ESCALATE medium\n\
         - MODE: ESCALATE high\n\n\
         Routing rules:\n\
         - Choose `MODE: DIRECT` ONLY when you can answer accurately right now from the Bot Memory and conversation WITHOUT needing any tools, code/file inspection, commands, builds, tests, git, or external actions (e.g., status updates, helper progress, open cards/hand-offs, brainstorming, clarifying questions, conversational Q&A).\n\
         - Choose `MODE: ESCALATE <effort>` whenever the request requires tools, reading/editing files, running commands/tests/builds, starting helpers, messaging other bots, or deep engineering work.\n\
           * `low`: quick lookup or trivial single-step action\n\
           * `medium`: normal coding, investigation, or file changes\n\
           * `high`: complex debugging, architecture, multi-step refactors, security/perf audits\n\n\
         After the newline following Line 1:\n\
         - For `MODE: DIRECT`: write a clear, helpful, concise answer directly as {name} in the user's language.\n\
         - For `MODE: ESCALATE <effort>`: write ONE short contextual acknowledgement sentence (at most 25 words, first person as {name}, in the user's language) stating what you are about to do. Never claim work is already finished.\n\
         {role_hint}",
        name = memory::one_line(&ctx.bot_name, 64),
        role_hint = if instructions_preview.is_empty() {
            String::new()
        } else {
            format!("\nBot role summary: {instructions_preview}\n")
        }
    );

    let mut user = String::with_capacity(ctx.memory.len() + ctx.user_message.len() + 512);
    if !ctx.memory.trim().is_empty() {
        user.push_str(&ctx.memory);
        if !user.ends_with('\n') {
            user.push('\n');
        }
        user.push('\n');
    }
    if !ctx.recent_messages.is_empty() {
        user.push_str("Recent conversation (oldest first):\n");
        for msg in &ctx.recent_messages {
            user.push_str(&format!("{}: {}\n", msg.role, memory::one_line(&msg.text, 300)));
        }
        user.push('\n');
    }
    user.push_str("New message from user:\n");
    user.push_str(&ctx.user_message);
    (system, user)
}

fn build_request_body(config: &FastDeskConfig, system: &str, user: &str, max_tokens: u32) -> Value {
    match config.provider {
        Provider::Gemini => json!({
            "system_instruction": {
                "parts": [{ "text": system }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": user }]
            }],
            "generationConfig": {
                "temperature": 0.2,
                "maxOutputTokens": max_tokens
            }
        }),
        Provider::OpenAi => json!({
            "model": config.model,
            "stream": true,
            "temperature": 0.2,
            "max_tokens": max_tokens,
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": user }
            ]
        }),
    }
}

fn http_client(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
}

fn build_headers(config: &FastDeskConfig) -> Option<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    match config.provider {
        Provider::Gemini => {
            headers.insert("x-goog-api-key", HeaderValue::from_str(&config.api_key).ok()?);
        }
        Provider::OpenAi => {
            let bearer = format!("Bearer {}", config.api_key);
            headers.insert(AUTHORIZATION, HeaderValue::from_str(&bearer).ok()?);
        }
    }
    Some(headers)
}

/// Streams a triage & response call against the configured Direct API, invoking `on_delta`
/// with each redacted body token delta as it arrives.
pub(crate) async fn stream_triage(
    config: &FastDeskConfig,
    ctx: &TriageContext,
    mut on_delta: impl FnMut(Route, &str),
) -> Option<Outcome> {
    let (system, user) = build_triage_prompts(ctx);
    let body = build_request_body(config, &system, &user, 1024);
    let headers = build_headers(config)?;
    let client = http_client(config.timeout).ok()?;
    let mut resp = client
        .post(config.endpoint_url())
        .headers(headers)
        .body(body.to_string())
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }

    let fallback_effort = EffortHint::classify_heuristic(&ctx.user_message);
    let mut sse = SseParser::default();
    let mut triage = TriageStream::new(fallback_effort);
    let mut accumulated = String::new();

    while let Some(chunk) = resp.chunk().await.ok()? {
        for payload in sse.push(&chunk) {
            if let Some(delta) = extract_sse_delta(config.provider, &payload)
                && let Some(body_delta) = triage.push(&delta)
                && let Some(route) = triage.route()
            {
                accumulated.push_str(&body_delta);
                let safe = redact_output(&accumulated, &config.api_key);
                on_delta(route, &safe);
            }
        }
    }
    for payload in sse.finish() {
        if let Some(delta) = extract_sse_delta(config.provider, &payload)
            && let Some(body_delta) = triage.push(&delta)
            && let Some(route) = triage.route()
        {
            accumulated.push_str(&body_delta);
            let safe = redact_output(&accumulated, &config.api_key);
            on_delta(route, &safe);
        }
    }

    triage.finish(&config.api_key)
}

/// Loads up to `RECENT_MESSAGES_LIMIT` recent exchanges for the bot's session (oldest first).
pub(crate) fn load_recent_messages(
    db: &Connection,
    bot_id: &str,
    agent_name: &str,
) -> rusqlite::Result<Vec<RecentMessage>> {
    let mut stmt = db.prepare_cached(
        "SELECT kind, text FROM (
            SELECT id, kind, text
            FROM journal
            WHERE (parent_bot_id = ?1 OR agent = ?2)
              AND (kind = 'reply' OR (kind = 'task' AND state = 'sent'))
              AND length(trim(text)) > 0
              AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch = journal.id)
            ORDER BY id DESC
            LIMIT ?3
         ) ORDER BY id ASC",
    )?;
    let rows = stmt
        .query_map(params![bot_id, agent_name, RECENT_MESSAGES_LIMIT as i64], |r| {
            let kind: String = r.get(0)?;
            let raw: String = r.get(1)?;
            let role = if kind == "task" { "person" } else { "bot" };
            let text = clean_exchange_text(&raw);
            Ok(RecentMessage { role, text })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().filter(|m| !m.text.is_empty()).collect())
}

fn clean_exchange_text(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("[SwarmHub message #")
        && let Some((_, after)) = rest.split_once("]\n")
    {
        s = after.trim();
    }
    if let Some(at) = s.find("\n\nMy first message:\n") {
        s = s[at + "\n\nMy first message:\n".len()..].trim();
    }
    memory::one_line(s, 300)
}

/// Builds a `TriageContext` from a fast, read-only SQLite snapshot.
pub(crate) fn build_context(
    db: &Connection,
    bot_id: &str,
    user_message: &str,
) -> rusqlite::Result<Option<TriageContext>> {
    let Some(bot) = bots::one(db, &bot_id.to_ascii_lowercase())? else {
        return Ok(None);
    };
    let mem = memory::build(db, &bot.id)?
        .map(|s| s.text)
        .unwrap_or_default();
    let recent_messages = load_recent_messages(db, &bot.id, &bot.agent_name)?;
    Ok(Some(TriageContext {
        bot_name: bot.name,
        bot_instructions: bot.instructions,
        memory: mem,
        recent_messages,
        user_message: user_message.to_owned(),
    }))
}

/// Formats the compact deferred coherence note queued for the heavy CLI lane after a
/// Fast Front Desk `DIRECT` reply so the heavy agent stays coherent on its next turn.
pub(crate) fn format_coherence_note(user_message: &str, reply: &str) -> String {
    let q = memory::one_line(&secret_mask::mask(user_message), 120);
    let a = memory::one_line(&secret_mask::mask(reply), 180);
    let raw = format!("[Fast-desk answered user directly] User asked: \"{q}\" -> Replied: \"{a}\"");
    memory::clip_utf8(&raw, MAX_COHERENCE_CHARS)
}

/// Commits a `DIRECT` Fast Front Desk reply atomically:
/// 1. Marks the person's journal task row as `Sent`.
/// 2. Inserts the assistant reply into `journal` (`publish_reply_on`, source `"fast_desk"`).
/// 3. Records the reply in `bot_history` (`kind = 'said'`, `code = 'fast_desk'`).
/// 4. Queues a compact deferred `[Fast-desk answered ...]` coherence note in `bot_outbox`
///    (`deferred: true`, `cause: "note"`) so the heavy CLI lane reads it on its next turn
///    without being woken right now.
/// 5. Notifies live history watchers and clears the live `fast_desk` streaming draft.
pub(crate) fn commit_direct_reply(
    history: &History,
    drafts: &Drafts,
    bot_id: &str,
    launch_key: &str,
    task_record: i64,
    user_message: &str,
    reply: &str,
) -> Result<(), StoreError> {
    let event_key = format!("fast-desk-{task_record}");
    let coherence = format_coherence_note(user_message, reply);

    bots::attempt(history, |ctx| {
        let updated = ctx.db.execute(
            "UPDATE journal SET state = ?2 WHERE id = ?1 AND state = 'pending'",
            params![task_record, DeliveryState::Sent.as_str()],
        )?;
        if updated == 0 {
            return Ok(Err(StoreError));
        }
        match crate::history::publish_reply_on(
            ctx.db,
            launch_key,
            "fast_desk",
            reply,
            Some(&event_key),
        ) {
            Ok(true) => {}
            Ok(false) | Err(_) => return Ok(Err(StoreError)),
        }
        rules::entry(
            ctx,
            bot_id,
            "said",
            reply,
            rules::About {
                code: Some("fast_desk"),
                journal: Some(task_record),
                ..Default::default()
            },
            false,
            false,
        )?;
        rules::post(
            ctx,
            rules::Post {
                bot: bot_id,
                text: &coherence,
                cause: "note",
                quiet: true,
                deferred: true,
                ..rules::Post::default()
            },
        )?;
        let _ = record_turn_effort(ctx.db, bot_id, EffortHint::Low, "fast_desk_direct");
        Ok(Ok(()))
    })??;

    // Saved rows go first so SSE readers receive the committed history row before the draft clears.
    history.notify_changed();
    drafts.clear_fast_draft(launch_key);
    Ok(())
}

/// Result returned to `send_message` after running the Fast Front Desk lane.
#[derive(Debug)]
pub(crate) enum DispatchOutcome {
    /// Answered directly and committed to `journal` + `bot_history` + coherence note queued.
    Direct { reply: String },
    /// Escalate to the heavy CLI lane with triaged effort and optional streamed 1-sentence ack.
    Escalate {
        effort: Option<EffortHint>,
        ack: Option<String>,
    },
    /// Fast Front Desk is unconfigured or unavailable; fall back cleanly to heavy lane + heuristic effort.
    Fallback { effort: Option<EffortHint> },
}

/// Entry point called from `send_message` for bot conversations.
/// Streams live deltas through `w.drafts` (waking `events` SSE streams in real time) even
/// when the heavy CLI lane is busy with a helper wakeup or active turn.
pub(crate) async fn handle_bot_message(
    w: &Workspace,
    bot_id: &str,
    launch_key: &str,
    task_record: i64,
    user_message: &str,
) -> DispatchOutcome {
    let config = FastDeskConfig::load(w.history.file());
    handle_bot_message_with_config(
        &w.history,
        &w.drafts,
        config.as_ref(),
        bot_id,
        launch_key,
        task_record,
        user_message,
    )
    .await
}

pub(crate) async fn handle_bot_message_with_config(
    history: &History,
    drafts: &Drafts,
    config: Option<&FastDeskConfig>,
    bot_id: &str,
    launch_key: &str,
    task_record: i64,
    user_message: &str,
) -> DispatchOutcome {
    let Some(config) = config else {
        let effort = history
            .db()
            .ok()
            .and_then(|db| {
                let eff = resolve_effort_for_bot(&db, Some(bot_id), None, Some(user_message));
                if let Some(e) = eff {
                    let _ = record_turn_effort(&db, bot_id, e, "heuristic");
                }
                eff
            });
        return DispatchOutcome::Fallback { effort };
    };

    let ctx = match history
        .db()
        .ok()
        .and_then(|db| build_context(&db, bot_id, user_message).ok().flatten())
    {
        Some(ctx) => ctx,
        None => {
            let effort = history
                .db()
                .ok()
                .and_then(|db| resolve_effort_for_bot(&db, Some(bot_id), None, Some(user_message)));
            return DispatchOutcome::Fallback { effort };
        }
    };

    let draft_id = format!("fast-desk-{task_record}");
    let outcome = stream_triage(config, &ctx, |_route, safe_so_far| {
        drafts.set_fast_draft(launch_key, &draft_id, safe_so_far);
    })
    .await;

    match outcome {
        Some(Outcome::Direct { reply }) => {
            if commit_direct_reply(
                history,
                drafts,
                bot_id,
                launch_key,
                task_record,
                user_message,
                &reply,
            )
            .is_ok()
            {
                DispatchOutcome::Direct { reply }
            } else {
                drafts.clear_fast_draft(launch_key);
                let effort = history
                    .db()
                    .ok()
                    .and_then(|db| resolve_effort_for_bot(&db, Some(bot_id), None, Some(user_message)));
                DispatchOutcome::Fallback { effort }
            }
        }
        Some(Outcome::Escalate { effort, ack }) => {
            if let Some(ref sentence) = ack {
                drafts.set_fast_draft(launch_key, &draft_id, sentence);
            } else {
                drafts.clear_fast_draft(launch_key);
            }
            let effective = history.db().ok().and_then(|db| {
                let eff = resolve_effort_for_bot(&db, Some(bot_id), Some(effort), None);
                if let Some(e) = eff {
                    let _ = record_turn_effort(&db, bot_id, e, "fast_desk");
                }
                eff
            });
            DispatchOutcome::Escalate {
                effort: effective,
                ack,
            }
        }
        None => {
            drafts.clear_fast_draft(launch_key);
            let effort = history.db().ok().and_then(|db| {
                let eff = resolve_effort_for_bot(&db, Some(bot_id), None, Some(user_message));
                if let Some(e) = eff {
                    let _ = record_turn_effort(&db, bot_id, e, "heuristic_fallback");
                }
                eff
            });
            DispatchOutcome::Fallback { effort }
        }
    }
}

/// Direct-API 1-sentence contextual acknowledgement for `POST /api/bots/{id}/acknowledge`
/// (replaces the slow 15-30s CLI subprocess when Fast Desk is configured).
pub(crate) async fn quick_ack_sentence(
    history: &History,
    bot_id: &str,
    system_prompt: &str,
    user_prompt: &str,
) -> Option<String> {
    let config = FastDeskConfig::load(history.file())?;
    quick_ack_sentence_with_config(&config, history, bot_id, system_prompt, user_prompt).await
}

pub(crate) async fn quick_ack_sentence_with_config(
    config: &FastDeskConfig,
    history: &History,
    bot_id: &str,
    system_prompt: &str,
    user_prompt: &str,
) -> Option<String> {
    let mem = history
        .db()
        .ok()
        .and_then(|db| memory::build(&db, bot_id).ok().flatten())
        .map(|s| s.text)
        .unwrap_or_default();
    let full_user = if mem.is_empty() {
        user_prompt.to_owned()
    } else {
        format!("{mem}\n{user_prompt}")
    };
    let body = build_request_body(config, system_prompt, &full_user, 96);
    let headers = build_headers(config)?;
    let client = http_client(Duration::from_secs(8)).ok()?;
    let mut resp = client
        .post(config.endpoint_url())
        .headers(headers)
        .body(body.to_string())
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let mut sse = SseParser::default();
    let mut out = String::new();
    'chunks: while let Some(chunk) = resp.chunk().await.ok()? {
        for payload in sse.push(&chunk) {
            if let Some(delta) = extract_sse_delta(config.provider, &payload) {
                out.push_str(&delta);
                if out.len() >= 1024 {
                    break 'chunks;
                }
            }
        }
    }
    if out.len() < 1024 {
        for payload in sse.finish() {
            if let Some(delta) = extract_sse_delta(config.provider, &payload) {
                out.push_str(&delta);
                if out.len() >= 1024 {
                    break;
                }
            }
        }
    }
    let redacted = redact_output(&out, &config.api_key);
    crate::quick_ack::clean(&redacted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Registration, register};
    use std::collections::BTreeMap;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn test_history() -> (tempfile::TempDir, History) {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("data")).unwrap();
        (dir, history)
    }

    fn seed_bot_and_launch(history: &History, bot_id: &str, name: &str, launch_key: &str) -> i64 {
        let db = history.db().unwrap();
        let reg = Registration {
            id: bot_id.into(),
            name: Some(name.into()),
            agent_name: Some(name.to_ascii_lowercase()),
            main: Some(false),
            template: Some("swarmhub-codex".into()),
            model: Some("gpt-6.2-sol".into()),
            instructions: Some("Ship fast and keep replies crisp.".into()),
            projects: Some(vec![]),
            may_message: Some(true),
            takes_messages: Some(true),
            takes_initiative: Some(true),
            sleeping: Some(false),
            notifications: Some(true),
            fallback: Some(true),
            mission: None,
            base_revision: None,
            base: None,
            expected_tool_review: false,
            verified_role: None,
        };
        register(&db, &reg, 1_000).unwrap().unwrap();
        db.execute(
            "INSERT INTO journal (launch_key, parent_bot_id, core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES (?1, ?2, 'core-1', 'agent-1', 100, ?3, 'task', 'sent', 'init', 1000)",
            params![launch_key, bot_id, name.to_ascii_lowercase()],
        )
        .unwrap();
        db.query_row(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES ('core-1', 'agent-1', 100, ?1, 'task', 'pending', 'What is the status?', 2000) RETURNING id",
            [name.to_ascii_lowercase()],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Spawns a local mock HTTP/1.1 SSE server (zero external network calls) that records the
    /// incoming request and streams `chunks` back as `text/event-stream`.
    async fn spawn_mock_sse_server(
        chunks: Vec<String>,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut req_buf = vec![0u8; 16_384];
            let n = socket.read(&mut req_buf).await.unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&req_buf[..n]).into_owned());
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(header.as_bytes()).await;
            for chunk in chunks {
                let _ = socket.write_all(chunk.as_bytes()).await;
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = socket.shutdown().await;
        });
        (format!("http://{addr}"), rx)
    }

    #[test]
    fn sse_parser_handles_split_chunks_crlf_comments_and_done() {
        let mut parser = SseParser::default();
        let mut events = Vec::new();
        events.extend(parser.push(b": keepalive\r\ndata: {\"a\":"));
        assert!(events.is_empty());
        events.extend(parser.push(b"1}\r\n\r\ndata: [DONE]\n\n"));
        events.extend(parser.finish());
        assert_eq!(events, vec!["{\"a\":1}", "[DONE]"]);

        assert_eq!(
            extract_sse_delta(
                Provider::Gemini,
                r#"{"candidates":[{"content":{"parts":[{"text":"Hello "},{"text":"world"}]}}]}"#
            ),
            Some("Hello world".into())
        );
        assert_eq!(
            extract_sse_delta(
                Provider::OpenAi,
                r#"{"choices":[{"delta":{"content":"Hi!"}}]}"#
            ),
            Some("Hi!".into())
        );
        assert_eq!(extract_sse_delta(Provider::OpenAi, "[DONE]"), None);
    }

    #[test]
    fn triage_stream_parses_direct_escalate_and_missing_header_fallback() {
        let mut direct = TriageStream::new(EffortHint::Medium);
        assert_eq!(direct.push("MODE: DIR"), None);
        assert_eq!(direct.push("ECT\nHello "), Some("Hello ".into()));
        assert_eq!(direct.push("world!"), Some("world!".into()));
        assert_eq!(direct.route(), Some(Route::Direct));
        assert_eq!(
            direct.finish("secret-key-9999"),
            Some(Outcome::Direct {
                reply: "Hello world!".into()
            })
        );

        let mut esc = TriageStream::new(EffortHint::Low);
        assert_eq!(esc.push("MODE: ESCALATE high\nI'll dig into the crash logs now."), Some("I'll dig into the crash logs now.".into()));
        assert_eq!(esc.route(), Some(Route::Escalate(EffortHint::High)));
        assert_eq!(
            esc.finish("secret-key-9999"),
            Some(Outcome::Escalate {
                effort: EffortHint::High,
                ack: Some("I'll dig into the crash logs now.".into())
            })
        );

        let mut missing = TriageStream::new(EffortHint::Medium);
        assert_eq!(missing.push("On it right away.\nMore details."), Some("On it right away.\nMore details.".into()));
        assert_eq!(missing.route(), Some(Route::Escalate(EffortHint::Medium)));
    }

    #[tokio::test]
    async fn gemini_sse_direct_streams_live_even_when_heavy_lane_is_busy_and_records_coherence() {
        let (_dir, history) = test_history();
        let drafts = Drafts::default();
        let launch_key = "11111111111111111111111111111111";
        let task_id = seed_bot_and_launch(&history, "bot-ada", "Ada", launch_key);

        // Simulate heavy CLI lane being actively busy with a helper wakeup / active task!
        {
            let db = history.db().unwrap();
            let busy_task_id: i64 = db
                .query_row(
                    "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
                     VALUES ('core-1', 'agent-1', 100, 'ada', 'task', 'sent', 'long-running background job', 1500) RETURNING id",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO session_active_task (launch_key, task_id, is_user, dispatched_ms) VALUES (?1, ?2, 0, 1500)",
                params![launch_key, busy_task_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_missions (id, bot, objective, state, interval_seconds, cycle, next_ms, next_step, report_due_ms, created_ms, updated_ms)
                 VALUES (1, 'bot-ada', 'Ship GrokBot speed', 'active', 3600, 2, 9000, 'Done soon', 99000, 1000, 1500)",
                [],
            )
            .unwrap();
        }

        let chunks = vec![
            format!("data: {}\n\n", json!({"candidates":[{"content":{"parts":[{"text":"MODE: DIRECT\n"}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"parts":[{"text":"Mission is on cycle 2: "}]}}]})),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"parts":[{"text":"shipping GrokBot speed."}]}}]})),
        ];
        let (base_url, req_rx) = spawn_mock_sse_server(chunks).await;
        let fake_key = "test-gemini-direct-key-123456";
        let cfg = FastDeskConfig {
            provider: Provider::Gemini,
            api_key: fake_key.into(),
            base_url,
            model: "gemini-2.5-flash".into(),
            timeout: Duration::from_secs(5),
        };

        // Subscribe to live Drafts changes before running so we observe real-time token streaming!
        let mut live_rx = drafts.changes();
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let observed_bg = observed.clone();
        let drafts_bg = drafts.clone();
        let watcher = tokio::spawn(async move {
            while live_rx.changed().await.is_ok() {
                if let Ok(preview) = drafts_bg.preview(launch_key)
                    && let Some(d) = preview.draft
                {
                    observed_bg.lock().unwrap().push(d.text);
                }
            }
        });

        let outcome = handle_bot_message_with_config(
            &history,
            &drafts,
            Some(&cfg),
            "bot-ada",
            launch_key,
            task_id,
            "What's the current mission status?",
        )
        .await;

        watcher.abort();

        let req_raw = req_rx.await.unwrap();
        assert!(req_raw.contains("POST /v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"));
        assert!(req_raw.to_ascii_lowercase().contains(&format!("x-goog-api-key: {fake_key}")));
        assert!(!req_raw.contains(&format!("key={fake_key}")), "API key must never be in URL query string");

        match outcome {
            DispatchOutcome::Direct { reply } => {
                assert_eq!(reply, "Mission is on cycle 2: shipping GrokBot speed.");
            }
            other => panic!("expected Direct outcome, got {other:?}"),
        }

        // Draft was cleared after committing saved rows.
        assert!(drafts.preview(launch_key).unwrap().draft.is_none());

        // Live streaming observed deltas before commit.
        let streamed = observed.lock().unwrap().clone();
        assert!(!streamed.is_empty(), "expected live streamed draft updates");

        // Verify reply committed to bot_history and journal, and deferred coherence note queued in bot_outbox!
        let db = history.db().unwrap();
        let bh_text: String = db
            .query_row(
                "SELECT text FROM bot_history WHERE bot = 'bot-ada' AND kind = 'said' AND code = 'fast_desk'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bh_text, "Mission is on cycle 2: shipping GrokBot speed.");

        let journal_reply: String = db
            .query_row(
                "SELECT text FROM journal WHERE reply_for = ?1 AND kind = 'reply' AND detail = 'fast_desk'",
                [launch_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(journal_reply, "Mission is on cycle 2: shipping GrokBot speed.");

        let (outbox_state, outbox_text): (String, String) = db
            .query_row(
                "SELECT state, text FROM bot_outbox WHERE bot = 'bot-ada' AND cause = 'note' ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(outbox_state, "deferred");
        assert!(outbox_text.starts_with("[Fast-desk answered user directly]"));
        assert!(outbox_text.contains("What's the current mission status?"));
    }

    #[tokio::test]
    async fn openai_sse_escalate_streams_ack_and_records_adaptive_effort() {
        let (_dir, history) = test_history();
        let drafts = Drafts::default();
        let launch_key = "22222222222222222222222222222222";
        let task_id = seed_bot_and_launch(&history, "bot-ada", "Ada", launch_key);

        let chunks = vec![
            format!("data: {}\n\n", json!({"choices":[{"delta":{"content":"MODE: ESCALATE high\n"}}]})),
            format!("data: {}\n\n", json!({"choices":[{"delta":{"content":"I'll debug the race condition "}}]})),
            format!("data: {}\n\n", json!({"choices":[{"delta":{"content":"in the store writer now."}}]})),
            "data: [DONE]\n\n".into(),
        ];
        let (base_url, req_rx) = spawn_mock_sse_server(chunks).await;
        let cfg = FastDeskConfig {
            provider: Provider::OpenAi,
            api_key: "test-openai-direct-key-123456".into(),
            base_url,
            model: "gpt-4o-mini".into(),
            timeout: Duration::from_secs(5),
        };

        let outcome = handle_bot_message_with_config(
            &history,
            &drafts,
            Some(&cfg),
            "bot-ada",
            launch_key,
            task_id,
            "Debug the race condition in async store writer and refactor it",
        )
        .await;

        let req_raw = req_rx.await.unwrap();
        assert!(req_raw.contains("POST /chat/completions"));
        assert!(req_raw.to_ascii_lowercase().contains("authorization: bearer test-openai-direct-key-123456"));

        match outcome {
            DispatchOutcome::Escalate { effort, ack } => {
                assert_eq!(effort, Some(EffortHint::High));
                assert_eq!(
                    ack.as_deref(),
                    Some("I'll debug the race condition in the store writer now.")
                );
            }
            other => panic!("expected Escalate outcome, got {other:?}"),
        }

        // Contextual ack remains visible as live draft until the heavy CLI starts streaming.
        let preview = drafts.preview(launch_key).unwrap();
        assert_eq!(
            preview.draft.as_ref().map(|d| d.text.as_str()),
            Some("I'll debug the race condition in the store writer now.")
        );

        // Adaptive effort persisted for the bot's heavy CLI launch/turn metadata.
        let db = history.db().unwrap();
        assert_eq!(latest_turn_effort(&db, "bot-ada"), Some(EffortHint::High));
    }

    #[tokio::test]
    async fn graceful_fallback_when_no_api_key_configured() {
        let (_dir, history) = test_history();
        let drafts = Drafts::default();
        let launch_key = "33333333333333333333333333333333";
        let task_id = seed_bot_and_launch(&history, "bot-ada", "Ada", launch_key);

        let empty_env = BTreeMap::<&str, &str>::new();
        assert!(FastDeskConfig::load_with_env(history.file(), |k| empty_env.get(k).map(|v| (*v).to_owned())).is_none());

        let outcome = handle_bot_message_with_config(
            &history,
            &drafts,
            None,
            "bot-ada",
            launch_key,
            task_id,
            "Refactor the distributed lock architecture and audit race conditions",
        )
        .await;

        match outcome {
            DispatchOutcome::Fallback { effort } => assert_eq!(effort, Some(EffortHint::High)),
            other => panic!("expected Fallback outcome, got {other:?}"),
        }
        assert!(drafts.preview(launch_key).unwrap().draft.is_none());
    }

    #[test]
    fn heuristic_effort_classification_overrides_and_harness_mapping() {
        assert_eq!(EffortHint::classify_heuristic("What is the status?"), EffortHint::Low);
        assert_eq!(EffortHint::classify_heuristic("thanks!"), EffortHint::Low);
        assert_eq!(EffortHint::classify_heuristic("Fix the typo in README.md"), EffortHint::Medium);
        assert_eq!(
            EffortHint::classify_heuristic("Debug the root cause of the deadlock in worker pool"),
            EffortHint::High
        );

        // Harness args
        assert_eq!(
            harness_effort_args(ModelAgent::Codex, EffortHint::High),
            vec![OsString::from("-c"), OsString::from("model_reasoning_effort=\"high\"")]
        );
        assert_eq!(
            harness_effort_args(ModelAgent::Antigravity, EffortHint::Low),
            vec![OsString::from("--effort"), OsString::from("low")]
        );
        assert_eq!(
            harness_effort_args(ModelAgent::Claude, EffortHint::Medium),
            vec![OsString::from("--effort"), OsString::from("medium")]
        );

        // Antigravity tiered model mapping
        assert_eq!(
            map_model_for_effort(ModelAgent::Antigravity, Some("gemini-4-neon-high"), EffortHint::Low).as_deref(),
            Some("gemini-4-neon-low")
        );
        assert_eq!(
            map_model_for_effort(ModelAgent::Codex, Some("gpt-6.2-sol"), EffortHint::Low).as_deref(),
            Some("gpt-6.2-sol")
        );

        // Per-bot overrides & opt-out
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        set_bot_effort_override(&db, "bot-a", "off").unwrap();
        assert_eq!(resolve_effort_for_bot(&db, Some("bot-a"), Some(EffortHint::High), None), None);
        set_bot_effort_override(&db, "bot-a", "low").unwrap();
        assert_eq!(
            resolve_effort_for_bot(&db, Some("bot-a"), Some(EffortHint::High), None),
            Some(EffortHint::Low)
        );
    }

    #[test]
    fn redacts_api_keys_and_debug_never_leaks_key() {
        let fake_key = "super-secret-fast-desk-key-987654";
        let cfg = FastDeskConfig {
            provider: Provider::Gemini,
            api_key: fake_key.into(),
            base_url: DEFAULT_GEMINI_BASE.into(),
            model: DEFAULT_GEMINI_MODEL.into(),
            timeout: Duration::from_secs(10),
        };
        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains(fake_key));
        assert!(debug_str.contains("[REDACTED]"));

        let gh = concat!("gh", "p_", "R2d2C3poX9yZ8wV7uT6sR5qP4oN3mL2kJ1hG");
        let leaked = format!("Here is {fake_key} and {gh}");
        let safe = redact_output(&leaked, fake_key);
        assert!(!safe.contains(fake_key));
        assert!(!safe.contains(gh));
        assert!(safe.contains("[secret hidden: API key]"));
        assert!(safe.contains("[secret hidden: GitHub token"));
    }

    #[test]
    fn triage_stream_preserves_direct_inline_text_without_newline_on_finish_and_overflow() {
        // Case 1: EOF in finish() with no newline after `MODE: DIRECT `.
        let mut eof_stream = TriageStream::new(EffortHint::Medium);
        assert_eq!(eof_stream.push("MODE: DIRECT hello without newline"), None);
        assert_eq!(eof_stream.route(), None);
        assert_eq!(
            eof_stream.finish("secret-key-9999"),
            Some(Outcome::Direct {
                reply: "hello without newline".into(),
            })
        );

        // Case 2: Header buffer overflow (>= MAX_HEADER_BUFFER_BYTES) with no newline.
        let mut overflow_stream = TriageStream::new(EffortHint::Medium);
        let padding = "x".repeat(MAX_HEADER_BUFFER_BYTES);
        let inline_text = format!("hello without newline {padding}");
        let emitted = overflow_stream.push(&format!("MODE: DIRECT {inline_text}"));
        assert_eq!(overflow_stream.route(), Some(Route::Direct));
        assert_eq!(emitted.as_deref(), Some(inline_text.as_str()));
        assert_eq!(overflow_stream.push(" tail."), Some(" tail.".into()));
        assert_eq!(
            overflow_stream.finish("secret-key-9999"),
            Some(Outcome::Direct {
                reply: format!("{inline_text} tail."),
            })
        );
    }

    #[tokio::test]
    async fn quick_ack_sentence_breaks_outer_chunk_loop_at_1024_bytes() {
        let (_dir, history) = test_history();
        let launch_key = "44444444444444444444444444444444";
        let _task_id = seed_bot_and_launch(&history, "bot-ada", "Ada", launch_key);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut req_buf = vec![0u8; 16_384];
            let _ = socket.read(&mut req_buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(header.as_bytes()).await;
            let chunk1 = format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content": format!("Checking the build logs now.\n{}", "a".repeat(600))}}]})
            );
            let chunk2 = format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content": "b".repeat(600)}}]})
            );
            let _ = socket.write_all(chunk1.as_bytes()).await;
            let _ = socket.flush().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            let _ = socket.write_all(chunk2.as_bytes()).await;
            let _ = socket.flush().await;
            // Hold the stream open: if quick_ack_sentence failed to break out of the outer
            // chunk loop at >= 1024 bytes, the caller would stall and hit the timeout below.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let cfg = FastDeskConfig {
            provider: Provider::OpenAi,
            api_key: "test-openai-ack-key-123456".into(),
            base_url: format!("http://{addr}"),
            model: "gpt-4o-mini".into(),
            timeout: Duration::from_secs(5),
        };

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            quick_ack_sentence_with_config(&cfg, &history, "bot-ada", "Be brief.", "Check logs"),
        )
        .await
        .expect("quick_ack_sentence must stop reading SSE chunks once >= 1024 bytes arrive");

        assert_eq!(result.as_deref(), Some("Checking the build logs now."));
    }

    #[test]
    fn commit_direct_reply_returns_err_and_rolls_back_when_publish_fails() {
        let (_dir, history) = test_history();
        let drafts = Drafts::default();
        let launch_key = "55555555555555555555555555555555";
        let task_id = seed_bot_and_launch(&history, "bot-ada", "Ada", launch_key);

        let err = commit_direct_reply(
            &history,
            &drafts,
            "bot-ada",
            "missing-launch-key-00000000000000",
            task_id,
            "What is the status?",
            "All clear.",
        );
        assert!(err.is_err(), "commit_direct_reply must propagate publish_reply_on failure");

        let db = history.db().unwrap();
        let state: String = db
            .query_row("SELECT state FROM journal WHERE id = ?1", [task_id], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "pending", "failed commit must not mark task sent");

        let bh_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM bot_history WHERE bot = 'bot-ada' AND code = 'fast_desk'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bh_count, 0, "failed commit must roll back bot_history entry");

        let outbox_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM bot_outbox WHERE bot = 'bot-ada' AND cause = 'note'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outbox_count, 0, "failed commit must roll back deferred coherence note");
    }
}
