//! Layer 2: Single shared per-bot episodic memory engine (strictly partitioned by `bot_id`).
//!
//! Complements (never replaces) Layer 1 Canonical Second Brains (`project_notes`) and live
//! snapshot memory (`bots/memory.rs`), providing hybrid FTS5 + `bge-m3` recall across natural
//! session rotations and past sessions without touching `500k/300k/10m` rotation thresholds.

mod cards;
pub(crate) mod embed;
mod handoff;
pub(crate) mod ingest;
mod ranking;
mod repair;
mod response;
pub(crate) mod search;
mod secrets;
mod steers;
mod telemetry;

use crate::{
    Workspace,
    bots::{self, Bot, Who},
    history::{self, History},
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    path::PathBuf,
};

/// Default Phase 0/1 pilot cohort (existing `500k/300k/10m` rotation thresholds unchanged).
pub(crate) const DEFAULT_PILOT_BOTS: &[&str] = &["Oskar", "Leon", "SwarmHub", "RunStage", "Operator"];

/// Per-bot SQLite storage cap (`<= 32 MiB/bot`), enforced via LRU eviction.
pub(crate) const DEFAULT_MAX_BOT_STORAGE_BYTES: usize = 32 * 1024 * 1024;

/// Memory for the vectors of all bots together (`search::BoundedVectorLru`). The five pilot bots take 46 MB, the
/// largest of them 18: with 32 MiB each search in another bot's memory pushed out the next one, and none was warm.
/// This holds nine bots like them with room to grow.
pub(crate) const DEFAULT_VECTOR_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
/// Less than this holds hardly any bot, and more is a slip of the finger.
const VECTOR_CACHE_BYTES_ALLOWED: std::ops::RangeInclusive<u64> = 1024 * 1024..=4 * 1024 * 1024 * 1024;

/// Default TTL retention for episodic rows (`90 days`).
pub(crate) const DEFAULT_RETENTION_DAYS: i64 = 90;

/// Default Phase 0 backfill lookback window (`14 days`).
pub(crate) const DEFAULT_BACKFILL_DAYS: i64 = 14;

/// Indexes that keep `memory_search` and the storage cap off the episode rows. A row is up to 6 KB of
/// text with its flags behind it, so a query that looked at a flag read the whole text.
///
/// `bot_episodes_search_meta` holds what decides whether an episode may be shown and who it is from;
/// queries in `search` name it. The two others hold the sizes that every stored reply adds up, under
/// the writer lock. `journal_steers_by_agent` serves the look for steers that no episode holds, every ten
/// minutes. Created at every start and not by a numbered migration, so an older server can
/// still open the database.
pub(crate) const INDEXES: &str =
    "CREATE INDEX IF NOT EXISTS bot_episodes_search_meta
         ON bot_episodes(id, bot_id, archived_ms, embed_state, kind, created_ms, task_origin, source_task_id);
     CREATE INDEX IF NOT EXISTS bot_episodes_sizes
         ON bot_episodes(bot_id, length(CAST(title AS BLOB)) + length(CAST(body AS BLOB)));
     CREATE INDEX IF NOT EXISTS bot_episode_chunks_sizes ON bot_episode_chunks(bot_id, length(vector));
     CREATE INDEX IF NOT EXISTS journal_steers_by_agent ON journal(agent, at_ms, state)
         WHERE kind='task' AND detail='steer';";

/// `bot_episode_cards`, and `reader_bot_id`, which marks a search in another bot's memory. Added like the indexes and
/// not by a numbered migration.
pub(crate) fn add_tables_and_columns(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(cards::TABLE)?;
    let known = db.prepare("SELECT 1 FROM pragma_table_info('bot_episode_search_events') WHERE name='reader_bot_id'")?.exists([])?;
    match (!known).then(|| db.execute_batch("ALTER TABLE bot_episode_search_events ADD COLUMN reader_bot_id TEXT")) {
        // Another process that opened the database at the same moment was first.
        Some(Err(error)) if !error.to_string().contains("duplicate column") => Err(error),
        _ => Ok(()),
    }
}

/// Conflict-precedence rule surfaced in every `memory_search` response and pilot prompt note.
pub(crate) const CONFLICT_RULE: &str = "Episodic memory reflects past session turns and rotation digests for this bot only. If an episodic hit conflicts with a Canonical Second Brain note (`note_context_pack`) or live system state, Canonical SB and live state ALWAYS win.";

/// Standing guidance line injected ONLY for pilot bots in `bots::launch_dynamic_note`.
pub(crate) const PILOT_PROMPT_NOTE: &str = "- Episodic Memory (this bot only): After a session rotation or when recalling prior exchanges not in `conversation-so-far.md`, call `memory_search` instead of re-reading raw logs or asking the user to repeat context. Canonical Second Brain (`note_context_pack`) and live state always override episodic memory.";

pub(crate) const CLI_USAGE: &str = "memory search '{\"query\":\"...\"}' | memory search --query TEXT [--bot NAME_OR_ID] [--kind all|turn_pair|rotation_summary] [--since-days N] [--limit N] [--max-chars N] | memory backfill [--days 14] [--bot NAME|--all] [--db PATH] | memory repair [--dry-run] [--days 14] [--backup PATH] [--db PATH] | memory repair --undo [--backup PATH] [--db PATH] | memory status [--bot NAME] [--db PATH]";

const ENV_FEATURE_FLAG: &str = "SWARMHUB_EPISODIC_MEMORY";
const ENV_PILOT_BOTS: &str = "SWARMHUB_EPISODIC_PILOT_BOTS";
/// Bytes for `DEFAULT_VECTOR_CACHE_MAX_BYTES`, read once at the first search.
const ENV_VECTOR_CACHE_MAX_BYTES: &str = "SWARMHUB_EPISODIC_CACHE_MAX_BYTES";
pub(crate) const ENV_EMBED_URL: &str = "SWARMHUB_EPISODIC_EMBED_URL";
pub(crate) const ENV_EMBED_MODEL: &str = "SWARMHUB_EPISODIC_EMBED_MODEL";
pub(crate) const ENV_EMBED_QUERY_TIMEOUT_MS: &str = "SWARMHUB_EPISODIC_EMBED_QUERY_TIMEOUT_MS";

/// A search that took this long says in the server's log which step the time went to.
const SLOW_SEARCH_MS: u64 = 2_000;

const STORAGE_ERR: &str = "The workspace could not use its saved history. Nothing was changed.";
const UNKNOWN_BOT_ERR: &str = "Episodic memory is only available to a registered SwarmHub bot launch.";
const DISABLED_ERR: &str = "Episodic memory is currently disabled.";
const NO_SUCH_BOT_ERR: &str = "There is no bot with this name or ID.";
const SHARED_NAME_ERR: &str = "Several bots have this name. Give the ID after `--bot`.";
const TARGET_NOT_PILOT_ERR: &str = "Episodic memory is not enabled for the bot after `--bot`.";
const NOT_PILOT_ERR: &str = "Episodic memory is not enabled for this bot.";

/// Master kill-switch (`SWARMHUB_EPISODIC_MEMORY=off|false|0|disabled|none` disables Layer 2 cleanly).
pub(crate) fn is_feature_enabled() -> bool {
    is_feature_enabled_value(std::env::var(ENV_FEATURE_FLAG).ok().as_deref())
}

pub(crate) fn is_feature_enabled_value(raw: Option<&str>) -> bool {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    !matches!(
        val.to_ascii_lowercase().as_str(),
        "off" | "false" | "0" | "disabled" | "none"
    )
}

pub(crate) fn vector_cache_max_bytes() -> usize {
    vector_cache_max_bytes_value(std::env::var(ENV_VECTOR_CACHE_MAX_BYTES).ok().as_deref())
}

/// The default for everything that is not a sensible number of bytes.
pub(crate) fn vector_cache_max_bytes_value(raw: Option<&str>) -> usize {
    raw.and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&bytes| VECTOR_CACHE_BYTES_ALLOWED.contains(&(bytes as u64)))
        .unwrap_or(DEFAULT_VECTOR_CACHE_MAX_BYTES)
}

/// Returns true iff `bot` is eligible for Layer 2 episodic memory under the active pilot config.
pub(crate) fn is_pilot_bot(bot: &Bot) -> bool {
    if !is_feature_enabled() {
        return false;
    }
    is_pilot_bot_with_config(
        &bot.id,
        &bot.name,
        &bot.agent_name,
        std::env::var(ENV_PILOT_BOTS).ok().as_deref(),
    )
}

pub(crate) fn is_pilot_bot_with_config(
    bot_id: &str,
    bot_name: &str,
    agent_name: &str,
    pilot_env: Option<&str>,
) -> bool {
    match pilot_env.map(str::trim) {
        None => DEFAULT_PILOT_BOTS
            .iter()
            .any(|p| p.eq_ignore_ascii_case(bot_name) || p.eq_ignore_ascii_case(bot_id)),
        Some(raw) => {
            if raw.is_empty()
                || matches!(
                    raw.to_ascii_lowercase().as_str(),
                    "off" | "none" | "false" | "0" | "disabled"
                )
            {
                return false;
            }
            if matches!(raw.to_ascii_lowercase().as_str(), "*" | "all") {
                return true;
            }
            raw.split(',').map(str::trim).filter(|s| !s.is_empty()).any(|token| {
                token.eq_ignore_ascii_case(bot_name)
                    || token.eq_ignore_ascii_case(bot_id)
                    || token.eq_ignore_ascii_case(agent_name)
            })
        }
    }
}

/// Optional system-prompt note for Turn 1 dynamic context — strictly gated to pilot bots.
pub(crate) fn prompt_note_for_bot(bot: &Bot) -> Option<&'static str> {
    is_pilot_bot(bot).then_some(PILOT_PROMPT_NOTE)
}

fn has_valid_domain_prefix(domain: &str, suffix: &str) -> bool {
    let Some(prefix) = domain.strip_suffix(suffix) else {
        return false;
    };
    if prefix.is_empty() {
        return false;
    }
    prefix.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// Validates that an embedding endpoint URL points ONLY to loopback, Tailscale (`100.64.0.0/10`,
/// `fd7a:115c:a1e0::/48`, `.ts.net`), RFC1918 private LAN, or `.local` — strictly blocking
/// public cloud / PAYG APIs by construction.
pub(crate) fn is_allowed_local_or_tailscale_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    if let Some(v6_str) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let Ok(v6) = v6_str.parse::<Ipv6Addr>() else {
            return false;
        };
        let segs = v6.segments();
        return v6.is_loopback()
            || (segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0)
            || (segs[0] & 0xfe00) == 0xfc00;
    }
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        let octets = v4.octets();
        return v4.is_loopback()
            || v4.is_private()
            || (octets[0] == 100 && (64..=127).contains(&octets[1]));
    }
    let domain = host.to_ascii_lowercase();
    domain == "localhost"
        || has_valid_domain_prefix(&domain, ".localhost")
        || has_valid_domain_prefix(&domain, ".ts.net")
        || has_valid_domain_prefix(&domain, ".local")
}

/// Episode kind filter for `memory_search`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EpisodeKindFilter {
    #[default]
    All,
    TurnPair,
    RotationSummary,
}

impl EpisodeKindFilter {
    pub(crate) fn as_sql_kind(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::TurnPair => Some("turn_pair"),
            Self::RotationSummary => Some("rotation_summary"),
        }
    }

    pub(crate) fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "turn_pair" => Ok(Self::TurnPair),
            "rotation_summary" => Ok(Self::RotationSummary),
            _ => Err("Argument `kind` must be `all`, `turn_pair`, or `rotation_summary`.".into()),
        }
    }
}

/// Typed command for `memory_search`. The MCP tool has no parameter for a bot; only `memory search --bot` sets `bot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SearchCommand {
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) kind: EpisodeKindFilter,
    #[serde(default)]
    pub(crate) since_days: Option<u32>,
    #[serde(default = "default_limit")]
    pub(crate) limit: usize,
    #[serde(default = "default_max_chars")]
    pub(crate) max_chars: usize,
    /// Name or ID of the bot whose memory is read, for measuring. Such a search changes nothing in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bot: Option<String>,
    // Internal road metadata. Never accept this from a tool argument or store the RPC id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mcp_frame_chars: Option<usize>,
}

const fn default_limit() -> usize {
    5
}

pub(crate) const RESPONSE_CAP: usize = 4000;

const fn default_max_chars() -> usize {
    RESPONSE_CAP
}

impl SearchCommand {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let trimmed = self.query.trim();
        let chars = trimmed.chars().count();
        if chars == 0 || chars > 256 {
            return Err("Argument `query` must be 1..256 characters.".into());
        }
        if let Some(days) = self.since_days
            && !(1..=90).contains(&days)
        {
            return Err("Argument `since_days` must be an integer between 1 and 90.".into());
        }
        if !(1..=12).contains(&self.limit) {
            return Err("Argument `limit` must be an integer between 1 and 12.".into());
        }
        if self.max_chars < 500 {
            return Err("Argument `max_chars` must be an integer of at least 500.".into());
        }
        Ok(())
    }

    /// Strict MCP argument parser rejecting unknown fields (including any attempted `bot_id`).
    pub(crate) fn parse_mcp(args: &Value) -> Result<Self, String> {
        let obj = args
            .as_object()
            .ok_or("Provide a JSON arguments object for `memory_search`.")?;
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "query" | "kind" | "since_days" | "limit" | "max_chars"
            ) {
                return Err(format!(
                    "Unexpected argument `{key}` for `memory_search` (bot scope is server-enforced)."
                ));
            }
        }
        let query = obj
            .get("query")
            .and_then(Value::as_str)
            .ok_or("Argument `query` must be a non-empty string.")?
            .trim()
            .to_owned();
        let kind = match obj.get("kind") {
            None | Some(Value::Null) => EpisodeKindFilter::All,
            Some(Value::String(s)) => EpisodeKindFilter::parse_str(s)?,
            Some(_) => {
                return Err(
                    "Argument `kind` must be `all`, `turn_pair`, or `rotation_summary`.".into(),
                )
            }
        };
        let since_days = match obj.get("since_days") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let n = v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or("Argument `since_days` must be an integer between 1 and 90.")?;
                Some(n)
            }
        };
        let limit = match obj.get("limit") {
            None | Some(Value::Null) => default_limit(),
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("Argument `limit` must be an integer between 1 and 12.")?,
        };
        let max_chars = match obj.get("max_chars") {
            None | Some(Value::Null) => default_max_chars(),
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("Argument `max_chars` must be an integer of at least 500.")?,
        };
        let cmd = Self {
            query,
            kind,
            since_days,
            limit,
            max_chars: max_chars.min(default_max_chars()),
            bot: None,
            mcp_frame_chars: None,
        };
        cmd.validate()?;
        Ok(cmd)
    }
}

/// MCP tool definition for `memory_search`.
pub(crate) fn mcp_definitions() -> Vec<Value> {
    vec![json!({
        "name": "memory_search",
        "description": "Search this bot's own episodic memory (distilled prior turns and session rotation digests) using hybrid lexical + semantic retrieval. Strictly scoped to the calling bot; never exposes another bot's memory or Canonical Second Brain notes. Canonical Second Brain (`note_context_pack`) and live state ALWAYS override episodic memory.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 256,
                    "description": "Search query (1..256 chars)."
                },
                "kind": {
                    "type": "string",
                    "enum": ["turn_pair", "rotation_summary", "all"],
                    "description": "Optional episode type filter (default: all)."
                },
                "since_days": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 90,
                    "description": "Optional recency filter in days (1..90)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 12,
                    "description": "Maximum episodes to return (default: 5)."
                },
                "max_chars": {
                    "type": "integer",
                    "minimum": 500,
                    "description": "Total serialized response budget including metadata and framing (default and hard cap: 4000 characters)."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        }
    })]
}

/// Resolves the authorized bot for `launch_key` (helpers inherit their parent bot's read scope).
pub(crate) fn resolve_caller_bot(
    db: &Connection,
    launch_key: &str,
) -> rusqlite::Result<Result<(Bot, &'static str), String>> {
    match bots::of_launch(db, launch_key)? {
        Who::Bot(bot) => Ok(Ok((*bot, "main"))),
        Who::Helper => match bots::helper_parent_bot(db, launch_key)? {
            Some(parent) => Ok(Ok((parent, "helper"))),
            None => Ok(Err(UNKNOWN_BOT_ERR.to_owned())),
        },
        Who::Nobody => Ok(Err(UNKNOWN_BOT_ERR.to_owned())),
    }
}

/// The one bot with this ID, or else with this name.
fn named_bot(db: &Connection, wanted: &str) -> rusqlite::Result<Result<Bot, String>> {
    let wanted = wanted.trim();
    let mut all = bots::all(db)?;
    if let Some(at) = all.iter().position(|bot| bot.id.eq_ignore_ascii_case(wanted)) {
        return Ok(Ok(all.swap_remove(at)));
    }
    let mut named = all.into_iter().filter(|bot| bot.name.to_lowercase() == wanted.to_lowercase());
    Ok(match (named.next(), named.next()) {
        (Some(bot), None) => Ok(bot),
        (Some(_), Some(_)) => Err(SHARED_NAME_ERR.to_owned()),
        _ => Err(NO_SUCH_BOT_ERR.to_owned()),
    })
}

/// Checks whether a launch session should see `memory_search` in MCP `tools/list`.
pub(crate) fn mcp_enabled_for_launch(db: &Connection, launch_key: &str) -> bool {
    if !is_feature_enabled() {
        return false;
    }
    match resolve_caller_bot(db, launch_key) {
        Ok(Ok((bot, _))) => is_pilot_bot(&bot),
        _ => false,
    }
}

/// Async entry point invoked from `bots::desk` for `Ask::MemorySearch`.
pub(crate) async fn bot_command_async(
    w: &Workspace,
    key: &str,
    command: SearchCommand,
) -> Result<String, String> {
    let emb = embed::configured_embedder().map(|e| e as &dyn crate::project_notes::embedder::Embedder);
    bot_command_async_with_embedder(&w.history, key, command, emb).await
}

pub(crate) async fn bot_command_async_with_embedder(
    history: &History,
    key: &str,
    command: SearchCommand,
    emb: Option<&dyn crate::project_notes::embedder::Embedder>,
) -> Result<String, String> {
    let started = std::time::Instant::now();
    let ts_ms = history::now();
    if !is_feature_enabled() {
        return Err(DISABLED_ERR.to_owned());
    }
    command.validate()?;

    let history_clone = history.clone();
    let key_owned = key.to_owned();
    let wanted = command.bot.clone();
    let (bot_id, role, reader_bot_id) = tokio::task::spawn_blocking(move || {
        history_clone.read_snapshot(|db| {
            // First of all the launch key: only a session of a registered bot, or its helper, may search at all.
            let (caller, role) = match resolve_caller_bot(db, &key_owned)? {
                Ok(b) => b,
                Err(msg) => return Ok(Err(msg)),
            };
            let Some(wanted) = wanted else {
                return Ok(if is_pilot_bot(&caller) { Ok((caller.id, role, None)) } else { Err(NOT_PILOT_ERR.to_owned()) });
            };
            Ok(named_bot(db, &wanted)?.and_then(|bot| {
                if is_pilot_bot(&bot) { Ok((bot.id, role, Some(caller.id))) } else { Err(TARGET_NOT_PILOT_ERR.to_owned()) }
            }))
        })
    })
    .await
    .map_err(|_| STORAGE_ERR.to_owned())?
    .map_err(|_| STORAGE_ERR.to_owned())??;

    let resolve_ms = started.elapsed().as_millis() as u64;
    let mut response = search::search_for_bot(history, &bot_id, &command, emb, ts_ms).await?;
    if reader_bot_id.is_some() {
        response.meta.read_only = Some(search::ReadOnly {
            server_elapsed_ms: started.elapsed().as_millis() as u64,
            embed_ms: response.meta.embed_latency_ms,
            warm: response.meta.warm,
        });
    }
    let (text, response_chars) = response.serialize_bounded(&command)?;
    let total_latency_ms = started.elapsed().as_millis() as u64;
    if total_latency_ms >= SLOW_SEARCH_MS {
        eprintln!("SwarmHub episodic memory: slow search total={total_latency_ms}ms resolve={resolve_ms}ms {}", response.meta.stages);
    }
    telemetry::record(
        history,
        key.to_owned(),
        telemetry::Event {
            ts_ms,
            bot_id,
            reader_bot_id,
            role,
            mcp: command.mcp_frame_chars.is_some(),
            total_latency_ms,
            embed_latency_ms: response.meta.embed_latency_ms,
            warm: response.meta.warm,
            hit_ids: response.hits.iter().map(|hit| hit.episode_id).collect(),
            response_chars,
            fallback_reason: response.meta.degraded.first().copied(),
        },
    );
    Ok(text)
}

/// Called when the delivery state of a task is known. Best effort: never fails the delivery.
pub(crate) fn task_delivered(db: &Connection, task: i64, detail: Option<&str>, state: &str) {
    if !is_feature_enabled() {
        return;
    }
    if detail == Some("steer") {
        let _ = steers::sync(db, task, state);
    }
    if state != "not_sent" && matches!(pilot_of_task(db, task), Ok(Some(_))) {
        embed::note_activity();
    }
}

/// A steer whose delivery a restart cut off. Whether it reached the bot is unknown, as with any unconfirmed one.
pub(crate) fn steer_recovered(db: &Connection, task: i64) {
    let _ = steers::sync(db, task, "unconfirmed");
}

/// The pilot bot a delivered task went to, for its own session or one of its helpers.
fn pilot_of_task(db: &Connection, task: i64) -> rusqlite::Result<Option<Bot>> {
    let (agent, key): (String, Option<String>) =
        db.query_row("SELECT agent, launch_key FROM journal WHERE id=?1", [task], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let bot = match key {
        Some(key) => resolve_caller_bot(db, &key)?.ok().map(|(bot, _)| bot),
        None => None,
    };
    Ok(match bot {
        Some(bot) => Some(bot),
        None => bots::of_agent(db, &agent)?,
    }.filter(is_pilot_bot))
}

/// Starts the background episodic memory backfill + async `bge-m3` embedding batcher + TTL prune loop.
pub(crate) fn start_serving(history: History) {
    if !is_feature_enabled() {
        return;
    }
    embed::start_background_worker(history);
}

fn resolve_cli_db_path(db_path: Option<PathBuf>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    match db_path {
        Some(p) => Ok(p),
        None => match std::env::var_os("SWARMHUB_JOURNAL") {
            Some(p) if !p.is_empty() => Ok(PathBuf::from(p)),
            _ => Ok(History::default_db_path()?),
        },
    }
}

fn parse_search_cli_args(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<SearchCommand, String> {
    let items: Vec<String> = args
        .by_ref()
        .map(|a| a.into_string().map_err(|_| "Arguments must be UTF-8.".to_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    if items.len() == 1 && items[0].trim_start().starts_with('{') {
        let fields: Value = serde_json::from_str(&items[0])
            .map_err(|_| "Invalid memory search arguments JSON.".to_owned())?;
        return SearchCommand::parse_mcp(&fields);
    }
    let mut query: Option<String> = None;
    let mut bot: Option<String> = None;
    let mut kind = EpisodeKindFilter::All;
    let mut since_days: Option<u32> = None;
    let mut limit: usize = default_limit();
    let mut max_chars: usize = default_max_chars();
    let mut i = 0;
    while i < items.len() {
        match items[i].as_str() {
            "--query" | "-q" => {
                i += 1;
                query = Some(
                    items
                        .get(i)
                        .ok_or("Provide a query string after --query.")?
                        .clone(),
                );
            }
            "--bot" => {
                i += 1;
                let named = items.get(i).map(|name| name.trim()).filter(|name| !name.is_empty() && !name.starts_with("--"));
                bot = Some(named.ok_or("Provide a bot name or ID after --bot.")?.to_owned());
            }
            "--kind" => {
                i += 1;
                let raw = items.get(i).ok_or("Provide a kind after --kind.")?;
                kind = EpisodeKindFilter::parse_str(raw)?;
            }
            "--since-days" => {
                i += 1;
                let raw = items.get(i).ok_or("Provide a number after --since-days.")?;
                since_days = Some(
                    raw.parse::<u32>()
                        .map_err(|_| "Argument `--since-days` must be an integer between 1 and 90.")?,
                );
            }
            "--limit" => {
                i += 1;
                let raw = items.get(i).ok_or("Provide a number after --limit.")?;
                limit = raw
                    .parse::<usize>()
                    .map_err(|_| "Argument `--limit` must be an integer between 1 and 12.")?;
            }
            "--max-chars" => {
                i += 1;
                let raw = items.get(i).ok_or("Provide a number after --max-chars.")?;
                max_chars = raw
                    .parse::<usize>()
                    .map_err(|_| "Argument `--max-chars` must be an integer of at least 500.")?;
            }
            other if !other.starts_with('-') && query.is_none() => {
                query = Some(other.to_owned());
            }
            other => {
                return Err(format!(
                    "Unknown memory search argument `{other}`. Usage: swarmhub-herdr {CLI_USAGE}"
                ));
            }
        }
        i += 1;
    }
    let cmd = SearchCommand {
        query: query.ok_or_else(|| format!("Missing query. Usage: swarmhub-herdr {CLI_USAGE}"))?,
        kind,
        since_days,
        limit,
        max_chars: max_chars.min(default_max_chars()),
        bot,
        mcp_frame_chars: None,
    };
    cmd.validate()?;
    Ok(cmd)
}

fn repair_cli(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let mut opts = repair::Options::default();
    let (mut undo, mut db_path, mut backup_path) = (false, None, None);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--dry-run") => opts.dry_run = true,
            Some("--undo") => undo = true,
            Some("--days") => {
                opts.days = args.next().and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok())
                    .filter(|d| (1..=90).contains(d)).ok_or("`--days` must be between 1 and 90.")?;
            }
            Some("--db") => db_path = Some(PathBuf::from(args.next().ok_or("Provide a SQLite path after --db.")?)),
            Some("--backup") => backup_path = Some(PathBuf::from(args.next().ok_or("Provide a path after --backup.")?)),
            _ => return Err(format!("Usage: swarmhub-herdr {CLI_USAGE}").into()),
        }
    }
    let path = resolve_cli_db_path(db_path)?;
    if opts.dry_run {
        if undo {
            return Err("Use --dry-run or --undo, not both.".into());
        }
        let report = repair::run(&mut repair::open_read_only(&path)?, None, history::now(), &opts)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let backup_path = backup_path.unwrap_or_else(|| path.with_file_name("bot-memory-repair-backup.sqlite3"));
    if undo && !backup_path.exists() {
        return Err(format!("There is no backup at {}.", backup_path.display()).into());
    }
    let mut backup = repair::open_backup(&backup_path)?;
    // The server writes to the same journal all the time: wait for a turn, do not give up after one refusal.
    let mut db = history::queued_writer(&path)?;
    if undo {
        let (restored, removed) = repair::undo(&mut db, &backup, &opts)?;
        println!("{}", json!({"restored": restored, "steers_removed": removed}));
        return Ok(());
    }
    eprintln!("Original rows are kept in {}", backup_path.display());
    let report = repair::run(&mut db, Some(&mut backup), history::now(), &opts)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// CLI entrypoint for `swarmhub-herdr memory ...`.
pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(2);
    let Some(sub) = args.next() else {
        return Err(format!("Usage: swarmhub-herdr {CLI_USAGE}").into());
    };
    match sub.to_str() {
        Some("search") => {
            use crate::{
                bots::cli::Ask,
                helpers::{Action, cli as road},
            };
            let command = parse_search_cli_args(args)?;
            let other = command.bot.is_some();
            let said = road::ask(Action::Bot(Ask::MemorySearch { command }), road::PATIENCE)?;
            // An older server does not know the field and searches the caller's own memory.
            let has_read_only = serde_json::from_str::<serde_json::Value>(&said.text)
                .ok()
                .and_then(|v| v.get("meta")?.get("read_only")?.as_object().map(|_| ()))
                .is_some();
            if other && !has_read_only {
                return Err("This server cannot search another bot's memory yet. Update it first.".into());
            }
            println!("{}", said.text);
            Ok(())
        }
        Some("backfill") => {
            let mut days: i64 = DEFAULT_BACKFILL_DAYS;
            let mut bot_filter: Option<String> = None;
            let mut include_all = false;
            let mut db_path: Option<PathBuf> = None;

            while let Some(flag) = args.next() {
                match flag.to_str() {
                    Some("--days") => {
                        let raw = args
                            .next()
                            .and_then(|v| v.into_string().ok())
                            .ok_or("Provide a positive integer after --days.")?;
                        days = raw
                            .parse::<i64>()
                            .ok()
                            .filter(|d| (1..=90).contains(d))
                            .ok_or("`--days` must be between 1 and 90.")?;
                    }
                    Some("--bot") => {
                        bot_filter = Some(
                            args.next()
                                .and_then(|v| v.into_string().ok())
                                .ok_or("Provide a bot name or ID after --bot.")?,
                        );
                    }
                    Some("--all") => include_all = true,
                    Some("--db") => {
                        db_path = Some(PathBuf::from(
                            args.next().ok_or("Provide a SQLite path after --db.")?,
                        ));
                    }
                    _ => return Err(format!("Usage: swarmhub-herdr {CLI_USAGE}").into()),
                }
            }
            let path = resolve_cli_db_path(db_path)?;
            let db = history::connection(&path)?;
            let report = ingest::backfill_recent_days(
                &db,
                history::now(),
                days,
                bot_filter.as_deref(),
                include_all,
                DEFAULT_MAX_BOT_STORAGE_BYTES,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Some("repair") => repair_cli(args),
        Some("status") => {
            let mut bot_filter: Option<String> = None;
            let mut db_path: Option<PathBuf> = None;
            while let Some(flag) = args.next() {
                match flag.to_str() {
                    Some("--bot") => {
                        bot_filter = Some(
                            args.next()
                                .and_then(|v| v.into_string().ok())
                                .ok_or("Provide a bot name or ID after --bot.")?,
                        );
                    }
                    Some("--db") => {
                        db_path = Some(PathBuf::from(
                            args.next().ok_or("Provide a SQLite path after --db.")?,
                        ));
                    }
                    _ => return Err(format!("Usage: swarmhub-herdr {CLI_USAGE}").into()),
                }
            }
            let path = resolve_cli_db_path(db_path)?;
            let db = history::connection(&path)?;
            let status = ingest::status_report(&db, bot_filter.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        _ => Err(format!("Unknown memory subcommand. Usage: swarmhub-herdr {CLI_USAGE}").into()),
    }
}

#[cfg(test)]
mod bench;
#[cfg(test)]
mod card_tests;
#[cfg(test)]
mod gate_tests;
#[cfg(test)]
mod recall_tests;
#[cfg(test)]
mod repair_tests;
#[cfg(test)]
mod tests;
