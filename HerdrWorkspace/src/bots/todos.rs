//! Per-bot moderated task queue (`bot_todos`): zero-token automatic helper lifecycle mirroring,
//! sticky failed items, bot CLI (`bot todo ...`), and operator HTTP moderation.

use super::{Bot, Who};
use crate::core::Terminal;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) const DONE_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;
pub(crate) const CLEANUP_INTERVAL_MS: i64 = 24 * 60 * 60 * 1_000;
pub(crate) const STALE_HELPER_IN_REVIEW_MS: i64 = 48 * 60 * 60 * 1_000;
pub(crate) const CLEANUP_CONCERNS_CUTOFF_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const STALE_HELPER_SWEEP_INTERVAL_MS: i64 = 5 * 60 * 1_000;
const STALE_HELPER_SWEEP_STATE_KEY: &str = "sweep:stale_helper_in_review_ms";
pub(crate) const ABSORBED_BY_PARENT_REASON: &str = "absorbed by parent";
pub(crate) const CLEANUP_HELPER_BATCH: &str = "cleanup_helper_in_review_v1";
const SWEEP_HELPER_BATCH: &str = "sweep_48h_helper_in_review";
/// A failed helper Todo nobody changed for this long is closed, except a failed review.
const FAILED_HELPER_KEEP_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const SWEEP_FAILED_HELPER_BATCH: &str = "sweep_7d_failed_helper";
const SWEEP_FINDINGS_BATCH: &str = "sweep_24h_review_findings";
const SWEEP_SHIPPED_BATCH: &str = "sweep_24h_review_shipped";
const ROLLUP_DETAIL_SUFFIX: &str =
    "; start with security, payments and production; reopen what is still broken";
const CLEANUP_SETTLE_MS: i64 = 60_000;
const CLEANUP_TODO_ID: i64 = 0;
/// An `in_progress` Todo without any change for this long is flagged in every list its bot reads.
pub(crate) const STALE_IN_PROGRESS_MS: i64 = 24 * 60 * 60 * 1_000;
/// Marks the release check in `bot_todo_nudges`, as `CLEANUP_TODO_ID` marks the daily cleanup.
const RELEASE_TODO_ID: i64 = -1;
const RELEASE_VERSION_KEY: &str = "todo_release_version";
const RELEASE_SHOWN: usize = 12;
const CLEANUP_LEAD: &str = "Daily Todo cleanup:";
/// So many wakes a bot gets about one version of a Todo. Then the next one in the queue has its turn.
const WAKES_PER_TODO: i64 = 3;
/// So many wakes in a row a bot gets while nothing comes of them (`wakes_spent`).
const WAKES_WITHOUT_PROGRESS: i64 = 6;
/// The time from a wake that led to nothing to one about another Todo.
const NO_PROGRESS_PAUSE_MS: i64 = 15 * 60_000;
/// An open card holds the wakes of its bot for this long: the person may be about to answer.
const CARD_HOLD_MS: i64 = 15 * 60_000;
/// A command in the background holds them for this long after the bot's last activity: most often it ends by then
/// and the bot goes on by itself.
const BACKGROUND_HOLD_MS: i64 = 30 * 60_000;
const BACKGROUND_LEAD: &str = "\nStill running in the background: ";
const BACKGROUND_SHOWN: usize = 3;
/// How long an unanswered helper without an open Todo holds the wakes of its bot. Some live helpers have no Todo, but
/// a launch that never got an answer must not hold them forever.
const HELPER_HOLD_MS: i64 = 24 * 60 * 60 * 1_000;
const CLEANUP_PROMPT: &str = "[From SwarmHub] Daily Todo cleanup: audit todo_list against verified reality (repo, commits, live state). Mark completed or shipped items todo_done, todo_dismiss superseded, duplicate, or obsolete items with a reason, todo_wait items that wait for a person, a date, another Todo or an event, resolve any legacy in_review items that waited on person approval (verify and todo_done, todo_start to rework, or todo_review naming another bot, Jarvis, or a review helper), and keep only genuinely active work.";
pub(crate) const DONE_PER_BOT_LIMIT: i64 = 50;
const FLEET_LIMIT: i64 = 1000;
const LIST_TEXT_LIMIT: i64 = 200;
const MAX_SORT_ORDER: i64 = 1_000_000_000;
const TITLE_MAX_CHARS: usize = 240;
const HELPER_TITLE_MAX_CHARS: usize = 120;
const HANDOFF_TITLE_MAX_CHARS: usize = 180;
const HANDOFF_SENDER_MAX_CHARS: usize = 40;
const ETA_MAX_CHARS: usize = 40;
const DETAIL_MAX_CHARS: usize = 500;
const EXTERNAL_REF_MAX_CHARS: usize = 200;
const SOURCE_URL_MAX_CHARS: usize = 1024;
const EXTERNAL_BATCH_MAX_ITEMS: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BotTodo {
    pub id: i64,
    pub bot_id: String,
    pub bot_name: String,
    pub title: String,
    pub status: String,
    pub source: String,
    pub helper_launch: Option<i64>,
    pub helper_name: Option<String>,
    pub eta: Option<String>,
    pub detail: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub completed_ms: Option<i64>,
    #[serde(default)]
    pub parent_id: Option<i64>,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default)]
    pub depends_on: Vec<i64>,
    #[serde(default)]
    pub blocked_by: Vec<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Set while the status is `waiting`, which the table stores as `queued` (`todo_waits`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<super::todo_waits::Wait>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismiss_reason: Option<String>,
    /// When the server closed it by a rule (`todo_questions`). An open status undoes that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_closed_ms: Option<i64>,
}

impl BotTodo {
    pub(super) fn is_open(&self) -> bool {
        !matches!(self.status.as_str(), "done" | "dismissed")
    }

    pub(crate) fn is_blocked(&self) -> bool {
        self.is_open() && !self.blocked_by.is_empty()
    }
}

pub(super) fn read_todo(row: &Row<'_>) -> rusqlite::Result<BotTodo> {
    Ok(BotTodo {
        id: row.get(0)?,
        bot_id: row.get(1)?,
        bot_name: row.get(2)?,
        title: row.get(3)?,
        status: row.get(4)?,
        source: row.get(5)?,
        helper_launch: row.get(6)?,
        helper_name: row.get(7)?,
        eta: row.get(8)?,
        detail: row.get(9)?,
        created_ms: row.get(10)?,
        updated_ms: row.get(11)?,
        completed_ms: row.get(12)?,
        parent_id: row.get(13)?,
        sort_order: row.get(14)?,
        depends_on: Vec::new(),
        blocked_by: Vec::new(),
        external_ref: row.get(15)?,
        source_url: row.get(16)?,
        waiting: None,
        dismiss_reason: None,
        auto_closed_ms: None,
    })
}

pub(crate) fn valid_status(status: &str) -> bool {
    matches!(
        status,
        "queued" | "in_progress" | "in_review" | "done" | "failed" | "dismissed"
    )
}

pub(super) fn collapse_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.trim().chars() {
        let normalized = if ch.is_control() || ch.is_whitespace() { ' ' } else { ch };
        if normalized == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(normalized);
        count += 1;
    }
    if truncated {
        let keep = max_chars.saturating_sub(1);
        let prefix: String = out.chars().take(keep).collect();
        format!("{}…", prefix.trim_end())
    } else {
        out.trim().to_owned()
    }
}

/// Extracts a concise single-line title (up to 120 chars) from a helper's task prompt.
pub(crate) fn extract_helper_title(task: &str) -> String {
    for raw_line in task.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Strip leading markdown headings / list bullets / blockquote markers.
        loop {
            let trimmed = line
                .trim_start_matches(['#', '>', '-', '*', '•'])
                .trim_start();
            if trimmed.len() == line.len() {
                break;
            }
            line = trimmed;
        }
        // Strip common leading "Task:" prefix if present.
        if line.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("task:")) {
            line = line[5..].trim_start();
        }
        let masked = crate::secret_mask::mask(line);
        let cleaned = collapse_line(&masked, HELPER_TITLE_MAX_CHARS);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    let masked_fallback = crate::secret_mask::mask(task);
    let fallback = collapse_line(&masked_fallback, HELPER_TITLE_MAX_CHARS);
    if fallback.is_empty() {
        "Helper task".to_owned()
    } else {
        fallback
    }
}

fn validate_title(raw: &str) -> Result<String, String> {
    let collapsed = collapse_line(raw, TITLE_MAX_CHARS + 1);
    if collapsed.is_empty() {
        return Err("Give the todo a non-empty title.".into());
    }
    if collapsed.chars().count() > TITLE_MAX_CHARS {
        return Err(format!("Keep the todo title to at most {TITLE_MAX_CHARS} characters."));
    }
    Ok(collapsed)
}

fn validate_eta(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let cleaned = collapse_line(raw, ETA_MAX_CHARS + 1);
    if cleaned.is_empty() {
        return Ok(None);
    }
    if cleaned.chars().count() > ETA_MAX_CHARS {
        return Err(format!("Keep the ETA to at most {ETA_MAX_CHARS} characters."));
    }
    Ok(Some(cleaned))
}

fn is_person_approval_target(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    matches!(
        lower.as_str(),
        "person"
            | "human"
            | "user"
            | "owner"
            | "person approval"
            | "human approval"
            | "user approval"
            | "the person"
            | "the user"
            | "the owner"
    ) || lower.contains("person approval")
        || lower.contains("human approval")
        || lower.contains("user approval")
        || lower.contains("awaiting person")
        || lower.contains("for person")
}

fn is_review_helper_label(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "review helper"
            | "review-helper"
            | "reviewer helper"
            | "reviewer-helper"
            | "review_helper"
    )
}

fn extract_explicit_reviewer(detail: &str) -> Option<&str> {
    let trimmed = detail.trim();
    // `get` and not an index: byte 9 can be inside a letter such as "ż".
    let prefix = "reviewer:".len();
    if !trimmed.get(..prefix)?.eq_ignore_ascii_case("reviewer:") {
        return None;
    }
    let rest = &trimmed[prefix..];
    let rest = rest.trim_start();
    let end = rest
        .find(['—', '\n', ',', ';'])
        .into_iter()
        .chain(rest.find(" - "))
        .min()
        .unwrap_or(rest.len());
    Some(rest[..end].trim())
}

fn resolve_reviewer_target(
    db: &Connection,
    caller_bot_id: Option<&str>,
    raw: &str,
) -> rusqlite::Result<Option<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_person_approval_target(trimmed) {
        return Ok(None);
    }
    if is_review_helper_label(trimmed) {
        return Ok(Some("review helper".to_owned()));
    }

    let mut stmt = db.prepare_cached("SELECT id, name FROM bots WHERE removed_ms IS NULL")?;
    let bots = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut caller_is_jarvis = caller_bot_id.is_some_and(|cid| cid.eq_ignore_ascii_case("jarvis"));
    for (id, name) in &bots {
        let is_caller = caller_bot_id.is_some_and(|cid| cid.eq_ignore_ascii_case(id));
        if is_caller && name.eq_ignore_ascii_case("jarvis") {
            caller_is_jarvis = true;
        }
        if name.eq_ignore_ascii_case(trimmed) || id.eq_ignore_ascii_case(trimmed) {
            return Ok((!is_caller).then(|| name.clone()));
        }
    }

    if trimmed.eq_ignore_ascii_case("jarvis") {
        return Ok((!caller_is_jarvis).then(|| "Jarvis".to_owned()));
    }

    let helper_name: Option<String> = db
        .prepare_cached(
            "SELECT name FROM helpers
             WHERE is_review = 1 AND lower(name) = lower(?1)
             ORDER BY launch DESC
             LIMIT 1",
        )?
        .query_row([trimmed], |r| r.get(0))
        .optional()?;
    Ok(helper_name)
}

fn resolve_reviewer_from_detail(
    db: &Connection,
    caller_bot_id: Option<&str>,
    detail: &str,
) -> rusqlite::Result<Option<String>> {
    let trimmed = detail.trim();
    if trimmed.is_empty() || is_person_approval_target(trimmed) {
        return Ok(None);
    }
    if let Some(target) = extract_explicit_reviewer(trimmed) {
        return resolve_reviewer_target(db, caller_bot_id, target);
    }
    if contains_delimited_phrase(trimmed, "review helper")
        || contains_delimited_phrase(trimmed, "review-helper")
        || contains_delimited_phrase(trimmed, "reviewer helper")
        || contains_delimited_phrase(trimmed, "reviewer-helper")
    {
        return Ok(Some("review helper".to_owned()));
    }
    let mut stmt = db.prepare_cached("SELECT id, name FROM bots WHERE removed_ms IS NULL")?;
    let bots = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut caller_is_jarvis = caller_bot_id.is_some_and(|cid| cid.eq_ignore_ascii_case("jarvis"));
    for (id, name) in &bots {
        let is_caller = caller_bot_id.is_some_and(|cid| cid.eq_ignore_ascii_case(id));
        if is_caller {
            if name.eq_ignore_ascii_case("jarvis") {
                caller_is_jarvis = true;
            }
            continue;
        }
        if contains_delimited_phrase(trimmed, name) {
            return Ok(Some(name.clone()));
        }
    }
    if !caller_is_jarvis && contains_delimited_phrase(trimmed, "jarvis") {
        return Ok(Some("Jarvis".to_owned()));
    }
    Ok(None)
}

fn has_named_agent_reviewer(
    db: &Connection,
    caller_bot_id: Option<&str>,
    detail: &str,
) -> rusqlite::Result<bool> {
    Ok(resolve_reviewer_from_detail(db, caller_bot_id, detail)?.is_some())
}

/// Validates and formats a `todo_review` request.
/// `in_review` is only for verification by another bot, Jarvis, or a review helper — never person approval.
pub(crate) fn format_review_request(
    db: &Connection,
    caller_bot_id: &str,
    reviewer: Option<&str>,
    detail: Option<&str>,
) -> rusqlite::Result<Result<(String, String), String>> {
    const REJECT_PERSON: &str = "in_review is only for verification by another bot, Jarvis, or a review helper — never person approval. Verify and close your own work with `todo_done`, or name a peer bot, Jarvis, or review helper via `reviewer`.";
    const REQUIRE_REVIEWER: &str = "todo_review must name a reviewer (another bot, Jarvis, or a review helper) via `reviewer` or `detail` — never person approval. Verify and close your own work with `todo_done`.";
    const UNKNOWN_REVIEWER: &str = "todo_review `reviewer` must be another active bot, Jarvis, or a review helper (not yourself, an unknown name, or the person). Verify and close your own work with `todo_done`.";

    let reviewer = reviewer
        .map(|s| collapse_line(s, 80))
        .filter(|s| !s.is_empty());
    let detail = detail
        .map(|s| collapse_line(s, DETAIL_MAX_CHARS))
        .filter(|s| !s.is_empty());

    if let Some(rev) = reviewer {
        if is_person_approval_target(&rev) {
            return Ok(Err(REJECT_PERSON.into()));
        }
        if detail
            .as_deref()
            .is_some_and(is_person_approval_target)
        {
            return Ok(Err(REJECT_PERSON.into()));
        }
        let Some(canonical) = resolve_reviewer_target(db, Some(caller_bot_id), &rev)? else {
            return Ok(Err(UNKNOWN_REVIEWER.into()));
        };
        let formatted = match detail {
            Some(det) => collapse_line(&format!("Reviewer: {canonical} — {det}"), DETAIL_MAX_CHARS),
            None => collapse_line(&format!("Reviewer: {canonical}"), DETAIL_MAX_CHARS),
        };
        return Ok(Ok((canonical, formatted)));
    }

    let Some(det) = detail else {
        return Ok(Err(REQUIRE_REVIEWER.into()));
    };
    if is_person_approval_target(&det) {
        return Ok(Err(REJECT_PERSON.into()));
    }
    let Some(label) = resolve_reviewer_from_detail(db, Some(caller_bot_id), &det)? else {
        return Ok(Err(REQUIRE_REVIEWER.into()));
    };
    Ok(Ok((label, det)))
}

fn validate_detail(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let cleaned = collapse_line(raw, DETAIL_MAX_CHARS);
    if cleaned.is_empty() {
        return Ok(None);
    }
    Ok(Some(cleaned))
}

/// Concise failure detail for a helper timed out without answering.
pub(crate) fn timeout_failure_detail(seconds: u64) -> String {
    let minutes = seconds.div_ceil(60).max(1);
    format!("Timed out after {minutes}m without answering")
}

/// Concise failure detail for a helper whose terminal closed without answering.
pub(crate) fn closed_failure_detail(reason: Option<&str>, exit_code: Option<i32>) -> String {
    let reason = reason.map(str::trim).filter(|r| !r.is_empty());
    if reason == Some("killed") && exit_code.is_none() {
        return "Stopped before answering".to_owned();
    }
    match (reason, exit_code) {
        (Some(r), Some(c)) => collapse_line(&format!("Closed before answering ({r}, exit {c})"), DETAIL_MAX_CHARS),
        (Some(r), None) => collapse_line(&format!("Closed before answering ({r})"), DETAIL_MAX_CHARS),
        (None, Some(c)) => format!("Exited before answering (exit {c})"),
        (None, None) => "Closed before answering".to_owned(),
    }
}

fn hydrate_many(db: &Connection, todos: &mut [BotTodo]) -> rusqlite::Result<()> {
    for chunk in todos.chunks_mut(200) {
        let indices: HashMap<_, _> = chunk.iter().enumerate()
            .map(|(index, todo)| (todo.id, index))
            .collect();
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let mut statement = db.prepare_cached(&format!(
            "SELECT d.todo_id, p.id, p.status NOT IN ('done', 'dismissed')
             FROM bot_todo_deps d JOIN bot_todos p ON p.id = d.depends_on_id
             WHERE d.todo_id IN ({placeholders}) ORDER BY d.todo_id, p.id",
        ))?;
        let rows = statement.query_map(rusqlite::params_from_iter(indices.keys()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, bool>(2)?))
        })?;
        for row in rows {
            let (todo_id, prerequisite, open) = row?;
            let todo = &mut chunk[indices[&todo_id]];
            todo.depends_on.push(prerequisite);
            if open {
                todo.blocked_by.push(prerequisite);
            }
        }
    }
    super::todo_waits::attach(db, todos)
}

pub(crate) fn one(db: &Connection, bot_id: &str, id: i64) -> rusqlite::Result<Option<BotTodo>> {
    let mut todo = db
        .prepare_cached(
            "SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                t.helper_launch, t.helper_name, t.eta, t.detail,
                t.created_ms, t.updated_ms, t.completed_ms, t.parent_id, t.sort_order,
                t.external_ref, t.source_url
         FROM bot_todos t
         JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
         WHERE t.id = ?1 AND t.bot = ?2",
        )?
        .query_row(params![id, bot_id], read_todo)
        .optional()?;
    hydrate_many(db, todo.as_mut_slice())?;
    Ok(todo)
}

pub(super) type Checked<T> = rusqlite::Result<Result<T, String>>;

pub(super) fn atomic<T>(db: &Connection, write: impl FnOnce() -> Checked<T>) -> Checked<T> {
    db.execute_batch("SAVEPOINT bot_todo_write")?;
    let result = write();
    if !matches!(result, Ok(Ok(_))) {
        db.execute_batch("ROLLBACK TO bot_todo_write; RELEASE bot_todo_write")?;
    } else if let Err(error) = db.execute_batch("RELEASE bot_todo_write") {
        db.execute_batch("ROLLBACK TO bot_todo_write; RELEASE bot_todo_write")?;
        return Err(error);
    }
    result
}

macro_rules! checked {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(why) => return Ok(Err(why)),
        }
    };
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum KeyOrId {
    Key(String),
    Id(i64),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlanItem {
    pub key: Option<String>,
    pub title: String,
    pub parent: Option<KeyOrId>,
    #[serde(default)]
    pub depends_on: Vec<KeyOrId>,
    pub status: Option<String>,
    #[serde(default)]
    pub active: bool,
    pub eta: Option<String>,
    pub detail: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    pub items: Vec<PlanItem>,
}

#[derive(Serialize)]
pub(crate) struct CreatedPlan {
    pub todos: Vec<BotTodo>,
    pub keys: BTreeMap<String, i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Placement {
    pub parent_id: Option<i64>,
    #[serde(default)]
    pub depends_on: Vec<i64>,
    pub detail: Option<String>,
}

impl Placement {
    pub(crate) fn into_item(
        self,
        title: String,
        status: Option<String>,
        eta: Option<String>,
    ) -> PlanItem {
        PlanItem {
            title,
            status,
            eta,
            parent: self.parent_id.map(KeyOrId::Id),
            depends_on: self.depends_on.into_iter().map(KeyOrId::Id).collect(),
            detail: self.detail,
            ..PlanItem::default()
        }
    }
}

fn require_reference(db: &Connection, bot: &str, id: i64) -> Checked<()> {
    let valid: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_todos WHERE id = ?1 AND bot = ?2 AND source IN ('user', 'bot'))",
        params![id, bot], |row| row.get(0),
    )?;
    Ok(if valid {
        Ok(())
    } else {
        Err(format!("Unknown user or bot todo #todo-{id} for this bot."))
    })
}

fn check_graph(db: &Connection, id: i64, check_parent: bool, check_deps: bool) -> Checked<()> {
    if check_parent {
        let (cycle, max_depth): (bool, i64) = db.query_row(
            "WITH RECURSIVE
             parents(id) AS (
                 SELECT parent_id FROM bot_todos WHERE id = ?1 AND parent_id IS NOT NULL
                 UNION
                 SELECT t.parent_id FROM parents p JOIN bot_todos t ON t.id = p.id WHERE t.parent_id IS NOT NULL
             ),
             ancestors(id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT t.parent_id, a.depth + 1 FROM ancestors a JOIN bot_todos t ON t.id = a.id
                 WHERE t.parent_id IS NOT NULL AND a.depth < 4
             ),
             descendants(id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT t.id, d.depth + 1 FROM descendants d JOIN bot_todos t ON t.parent_id = d.id
                 WHERE d.depth < 4 AND t.bot = (SELECT bot FROM bot_todos WHERE id = ?1)
             )
             SELECT EXISTS(SELECT 1 FROM parents WHERE id = ?1),
                    (SELECT max(depth) FROM ancestors) + (SELECT max(depth) FROM descendants)",
            [id], |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if cycle {
            return Ok(Err(format!("Parent cycle at #todo-{id}.")));
        }
        // Depth counts levels, including the root.
        if max_depth >= 4 {
            return Ok(Err("Todo nesting is limited to 4 levels.".into()));
        }
    }
    if check_deps {
        let cycle: bool = db.query_row(
            "WITH RECURSIVE reachable(id) AS (
                 SELECT depends_on_id FROM bot_todo_deps WHERE todo_id = ?1
                 UNION
                 SELECT d.depends_on_id FROM bot_todo_deps d JOIN reachable r ON d.todo_id = r.id
             ) SELECT EXISTS(SELECT 1 FROM reachable WHERE id = ?1)",
            [id],
            |r| r.get(0),
        )?;
        if cycle {
            return Ok(Err(format!("Dependency cycle at #todo-{id}.")));
        }
    }
    Ok(Ok(()))
}

fn add_dependencies(db: &Connection, bot: &str, id: i64, deps: &[i64]) -> Checked<()> {
    for &dep in deps {
        if dep == id {
            return Ok(Err(format!("#todo-{id} cannot depend on itself.")));
        }
        checked!(require_reference(db, bot, dep)?);
        db.execute(
            "INSERT INTO bot_todo_deps (todo_id, depends_on_id) VALUES (?1, ?2)
             ON CONFLICT(todo_id, depends_on_id) DO NOTHING",
            params![id, dep],
        )?;
    }
    Ok(Ok(()))
}

fn blocked_error(db: &Connection, todo: &BotTodo) -> rusqlite::Result<String> {
    let mut prerequisites = Vec::new();
    let mut statement = db.prepare_cached("SELECT title FROM bot_todos WHERE id = ?1")?;
    for id in &todo.blocked_by {
        let title: String = statement.query_row([id], |r| r.get(0))?;
        prerequisites.push(format!("#todo-{id} ({title})"));
    }
    Ok(format!(
        "Cannot start #todo-{}: blocked by {}. Use force=true to override.",
        todo.id,
        prerequisites.join(", ")
    ))
}

pub(crate) fn create_plan(
    db: &Connection,
    bot: &str,
    items: Vec<PlanItem>,
    source: &str,
    now: i64,
) -> Checked<CreatedPlan> {
    insert_plan(db, bot, items, source, now, None)
}

pub(crate) fn create_one(
    db: &Connection,
    bot: &str,
    item: PlanItem,
    source: &str,
    now: i64,
    sort_order: Option<i64>,
) -> Checked<BotTodo> {
    Ok(insert_plan(db, bot, vec![item], source, now, sort_order)?
        .map(|mut plan| plan.todos.remove(0)))
}

pub(super) fn validate_sort_order(sort_order: Option<i64>) -> Result<(), String> {
    if sort_order.is_some_and(|order| !(0..=MAX_SORT_ORDER).contains(&order)) {
        return Err(format!("sort_order must be between 0 and {MAX_SORT_ORDER}."));
    }
    Ok(())
}

fn insert_plan(
    db: &Connection,
    bot: &str,
    items: Vec<PlanItem>,
    source: &str,
    now: i64,
    sort_order: Option<i64>,
) -> Checked<CreatedPlan> {
    checked!(validate_sort_order(sort_order));
    if items.is_empty() || items.len() > 100 {
        return Ok(Err("A todo plan needs between 1 and 100 items.".into()));
    }
    if !matches!(source, "helper" | "bot" | "user") {
        return Ok(Err("Invalid todo source.".into()));
    }
    atomic(db, || {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bots WHERE id = ?1 AND removed_ms IS NULL)",
            [bot],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(Err("This bot is no longer registered.".into()));
        }
        let mut keys = BTreeMap::new();
        let mut ids = Vec::with_capacity(items.len());
        // Capture the last ID before inserting so numeric references can only target existing todos.
        let previous_max: i64 =
            db.query_row("SELECT coalesce(max(id), 0) FROM bot_todos", [], |r| {
                r.get(0)
            })?;
        for item in &items {
            let title = checked!(validate_title(&item.title));
            let eta = checked!(validate_eta(item.eta.as_deref()));
            let detail = checked!(validate_detail(item.detail.as_deref()));
            let status = item.status.as_deref().unwrap_or(if item.active {
                "in_progress"
            } else {
                "queued"
            });
            if !matches!(status, "queued" | "in_progress")
                || (item.active && status != "in_progress")
            {
                return Ok(Err("New todos must start as queued or in_progress.".into()));
            }
            let id: i64 = db.query_row(
                "INSERT INTO bot_todos (bot, title, status, source, eta, detail, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7) RETURNING id",
                params![bot, title, status, source, eta, detail, now], |r| r.get(0),
            )?;
            if let Some(key) = &item.key {
                if key.trim().is_empty() || keys.insert(key.clone(), id).is_some() {
                    return Ok(Err("Todo plan keys must be non-empty and unique.".into()));
                }
            }
            ids.push(id);
        }
        let resolve = |reference: &KeyOrId| match reference {
            KeyOrId::Key(key) => keys
                .get(key)
                .copied()
                .ok_or_else(|| format!("Unknown todo plan key {key:?}.")),
            KeyOrId::Id(id) if *id <= previous_max && !ids.contains(id) => Ok(*id),
            KeyOrId::Id(id) => Err(format!(
                "#todo-{id} must be an existing todo. Use a key for items in the plan."
            )),
        };
        for (&id, item) in ids.iter().zip(&items) {
            let parent = checked!(item.parent.as_ref().map(resolve).transpose());
            if let Some(parent) = parent {
                checked!(require_reference(db, bot, parent)?);
            }
            let deps = checked!(
                item.depends_on
                    .iter()
                    .map(resolve)
                    .collect::<Result<Vec<_>, _>>()
            );
            checked!(add_dependencies(db, bot, id, &deps)?);
            // Unplaced rows from this batch still have their default sort_order of zero.
            let order = match sort_order {
                Some(order) => order,
                None => next_order(db, bot, parent, Some(previous_max), Some(id))?,
            };
            db.execute(
                "UPDATE bot_todos SET parent_id = ?2, sort_order = ?3 WHERE id = ?1",
                params![id, parent, order],
            )?;
        }
        let mut todos = Vec::with_capacity(ids.len());
        for id in ids {
            let todo = one(db, bot, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            checked!(check_graph(
                db,
                id,
                todo.parent_id.is_some(),
                !todo.depends_on.is_empty()
            )?);
            if todo.status == "in_progress" && todo.is_blocked() {
                return Ok(Err(blocked_error(db, &todo)?));
            }
            todos.push(todo);
        }
        if todos.iter().any(actionable) {
            let _ = super::missions::reset_backoff(db, bot, now);
        }
        Ok(Ok(CreatedPlan { todos, keys }))
    })
}

fn next_order(
    db: &Connection,
    bot: &str,
    parent: Option<i64>,
    previous_max: Option<i64>,
    id: Option<i64>,
) -> rusqlite::Result<i64> {
    let max: i64 = db.query_row(
        "SELECT coalesce(max(sort_order), 0) FROM bot_todos
         WHERE bot = ?1 AND parent_id IS ?2 AND (?3 IS NULL OR id <= ?3 OR id < ?4)",
        params![bot, parent, previous_max, id],
        |r| r.get(0),
    )?;
    Ok(max.saturating_add(1))
}

#[cfg(test)]
pub(crate) fn create(
    db: &Connection,
    bot: &str,
    title: &str,
    status: &str,
    source: &str,
    eta: Option<&str>,
    now: i64,
) -> Checked<BotTodo> {
    let item =
        Placement::default().into_item(title.into(), Some(status.into()), eta.map(str::to_owned));
    create_one(db, bot, item, source, now, None)
}

#[derive(Default)]
pub(crate) struct TodoPatch {
    pub status: Option<String>,
    pub title: Option<String>,
    pub detail: Option<String>,
    pub eta: Option<String>,
    pub force: bool,
    pub parent_id: Option<Option<i64>>,
    pub depends_on: Option<Vec<i64>>,
}

#[derive(Serialize)]
pub(crate) struct ChangedTodo {
    pub todo: BotTodo,
    pub unblocked: Vec<BotTodo>,
    pub parent_complete: Option<BotTodo>,
}

impl ChangedTodo {
    pub(crate) fn append_completion(&self, mut message: String) -> String {
        for todo in &self.unblocked {
            message.push_str(&format!(
                "\nNewly unblocked: #todo-{} {}",
                todo.id, todo.title
            ));
        }
        if let Some(parent) = &self.parent_complete {
            message.push_str(&format!(
                "\nAll children of #todo-{} ({}) are done or dismissed.",
                parent.id, parent.title
            ));
        }
        message
    }
}

pub(crate) fn patch(
    db: &Connection,
    bot: &str,
    id: i64,
    changes: TodoPatch,
    now: i64,
) -> Checked<Option<ChangedTodo>> {
    atomic(db, || {
        let Some(before) = one(db, bot, id)? else {
            return Ok(Ok(None));
        };
        if before.source == "external" {
            return Ok(Err(
                "External mirrored todos are read-only and managed via external sync.".into(),
            ));
        }
        if before.source == "helper"
            && (changes.title.is_some() || changes.parent_id.is_some() || changes.depends_on.is_some())
        {
            return Ok(Err("Only user and bot todos can be renamed, grouped, or linked.".into()));
        }
        if let Some(parent) = changes.parent_id {
            if let Some(parent) = parent {
                checked!(require_reference(db, bot, parent)?);
            }
            if parent != before.parent_id {
                let order = next_order(db, bot, parent, None, None)?;
                db.execute(
                    "UPDATE bot_todos SET parent_id = ?2, sort_order = ?3, updated_ms = ?4 WHERE id = ?1",
                    params![id, parent, order, now],
                )?;
            }
        }
        if let Some(deps) = &changes.depends_on {
            db.execute("DELETE FROM bot_todo_deps WHERE todo_id = ?1", [id])?;
            checked!(add_dependencies(db, bot, id, deps)?);
            db.execute(
                "UPDATE bot_todos SET updated_ms = ?2 WHERE id = ?1",
                params![id, now],
            )?;
        }
        checked!(check_graph(
            db,
            id,
            changes.parent_id.is_some(),
            changes.depends_on.is_some()
        )?);
        if let Some(title) = &changes.title {
            let title = checked!(validate_title(title));
            db.execute(
                "UPDATE bot_todos SET title = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, title, now],
            )?;
        }
        if let Some(status) = &changes.status {
            if status == "in_progress" && !changes.force {
                let effective = one(db, bot, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                if !effective.blocked_by.is_empty() {
                    return Ok(Err(blocked_error(db, &effective)?));
                }
            }
            checked!(transition(
                db,
                bot,
                id,
                status,
                changes.detail.as_deref(),
                changes.eta.as_deref(),
                now
            )?);
        } else if changes.detail.is_some() || changes.eta.is_some() {
            let detail = checked!(validate_detail(changes.detail.as_deref()));
            let detail = if changes.detail.is_some() {
                preserve_handoff_markers(before.detail.as_deref(), changes.detail.as_deref(), detail)
            } else {
                detail
            };
            let eta = checked!(validate_eta(changes.eta.as_deref()));
            db.execute(
                "UPDATE bot_todos SET detail = CASE WHEN ?2 THEN ?3 ELSE detail END,
                     eta = CASE WHEN ?4 THEN ?5 ELSE eta END, updated_ms = ?6 WHERE id = ?1",
                params![
                    id,
                    changes.detail.is_some(),
                    detail,
                    changes.eta.is_some(),
                    eta,
                    now
                ],
            )?;
        }
        let todo = one(db, bot, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let mut unblocked = Vec::new();
        let mut parent_complete = None;
        if before.is_open() && !todo.is_open() {
            let mut statement = db.prepare_cached(
                "SELECT t.id FROM bot_todo_deps d JOIN bot_todos t ON t.id = d.todo_id
                 WHERE d.depends_on_id = ?1 AND t.bot = ?2 AND t.status = 'queued'
                 ORDER BY t.sort_order, t.id",
            )?;
            for row in statement.query_map(params![id, bot], |r| r.get(0))? {
                if let Some(child) = one(db, bot, row?)?.filter(|t| !t.is_blocked() && t.waiting.is_none()) {
                    unblocked.push(child);
                }
            }
        }
        if before.is_open() && !todo.is_open() {
            if let Some(parent_id) = todo.parent_id {
                let open_child: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM bot_todos WHERE bot = ?1 AND parent_id = ?2
                     AND status NOT IN ('done', 'dismissed'))",
                    params![bot, parent_id],
                    |r| r.get(0),
                )?;
                if !open_child {
                    parent_complete = one(db, bot, parent_id)?.filter(BotTodo::is_open);
                }
            }
        }
        if !unblocked.is_empty()
            || parent_complete.as_ref().is_some_and(actionable)
            || (actionable(&todo) && !actionable(&before))
        {
            let _ = super::missions::reset_backoff(db, bot, now);
        }
        Ok(Ok(Some(ChangedTodo {
            todo,
            unblocked,
            parent_complete,
        })))
    })
}

pub(crate) fn transition(
    db: &Connection,
    bot_id: &str,
    id: i64,
    status: &str,
    detail: Option<&str>,
    eta: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<Result<Option<BotTodo>, String>> {
    if !valid_status(status) {
        return Ok(Err(
            "Status must be one of: queued, in_progress, in_review, done, failed, dismissed.".into(),
        ));
    }
    let raw_detail = detail;
    let validated_detail = match validate_detail(raw_detail) {
        Ok(detail) => detail,
        Err(why) => return Ok(Err(why)),
    };
    let eta = match validate_eta(eta) {
        Ok(eta) => eta,
        Err(why) => return Ok(Err(why)),
    };
    let prior_detail: Option<Option<String>> = db
        .query_row(
            "SELECT detail FROM bot_todos WHERE id = ?1 AND bot = ?2",
            params![id, bot_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(prior_detail) = prior_detail else {
        return Ok(Ok(None));
    };
    let detail = if raw_detail.is_some() || matches!(status, "queued" | "in_progress") {
        preserve_handoff_markers(prior_detail.as_deref(), raw_detail, validated_detail)
    } else {
        validated_detail
    };
    let completed_ms: Option<i64> = if status == "done" { Some(now_ms) } else { None };
    let changed = db.execute(
        "UPDATE bot_todos
         SET status = ?3,
             detail = CASE
                 WHEN ?4 IS NOT NULL THEN ?4
                 -- A collected Todo names the file or helpers its bot has to read while working.
                 -- So does one that waited: the bot goes on with it later, with nothing else to go by.
                 WHEN ?3 IN ('queued', 'in_progress')
                      AND (EXISTS (SELECT 1 FROM bot_todo_cleanup_added a WHERE a.todo_id = ?1)
                           OR EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = ?1)
                           OR EXISTS (SELECT 1 FROM bot_todo_returns r WHERE r.todo_id = ?1)) THEN detail
                 WHEN ?3 IN ('queued', 'in_progress', 'done', 'dismissed') THEN NULL
                 ELSE detail
             END,
             eta = CASE WHEN ?5 IS NOT NULL THEN ?5 ELSE eta END,
             updated_ms = ?6,
             completed_ms = CASE
                 WHEN ?3 = 'done' THEN ?7
                 WHEN ?3 IN ('queued', 'in_progress', 'in_review', 'failed') THEN NULL
                 ELSE completed_ms
             END
         WHERE id = ?1 AND bot = ?2",
        params![id, bot_id, status, detail, eta, now_ms, completed_ms],
    )?;
    if changed == 0 {
        return Ok(Ok(None));
    }
    super::todo_waits::status_changed(db, id, status)?;
    Ok(Ok(one(db, bot_id, id)?))
}

/// Includes internal helper records when testing lifecycle transitions.
#[cfg(test)]
pub(crate) fn open_for_bot(db: &Connection, bot_id: &str) -> rusqlite::Result<Vec<BotTodo>> {
    open(db, bot_id, true, 200)
}

/// Public queues exclude helper bookkeeping before applying their row limit, including legacy rows.
/// Passive external mirrored todos are included so UI / bot todo views can display them.
pub(super) fn open(
    db: &Connection, bot_id: &str, include_helpers: bool, limit: i64,
) -> rusqlite::Result<Vec<BotTodo>> {
    open_filtered(db, bot_id, include_helpers, true, limit)
}

/// Strictly local (`user` and `bot`) open todos for Turn-1 dynamic prompt context and bot memory,
/// ensuring passive external mirrors never flood a bot's prompt budget.
pub(super) fn open_local(
    db: &Connection, bot_id: &str, limit: i64,
) -> rusqlite::Result<Vec<BotTodo>> {
    open_filtered(db, bot_id, false, false, limit)
}

fn open_filtered(
    db: &Connection,
    bot_id: &str,
    include_helpers: bool,
    include_external: bool,
    limit: i64,
) -> rusqlite::Result<Vec<BotTodo>> {
    let mut statement = db.prepare_cached(
        "SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                t.helper_launch, t.helper_name, t.eta, t.detail,
                t.created_ms, t.updated_ms, t.completed_ms, t.parent_id, t.sort_order,
                t.external_ref, t.source_url
         FROM bot_todos t
         JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
         WHERE t.bot = ?1
           AND (
               ?2
               OR t.source IN ('user', 'bot')
               OR (?3 AND t.source = 'external')
               OR (
                   t.source = 'helper'
                   AND t.status = 'in_progress'
                   AND EXISTS (
                       SELECT 1 FROM bot_todo_status_cleanups c
                       WHERE c.todo_id = t.id
                         AND c.new_status = 'in_progress'
                         AND c.batch != 'sweep_48h_helper_in_review'
                   )
               )
           )
           AND t.status IN ('failed', 'in_review', 'in_progress', 'queued')
         ORDER BY
           -- What the person asked for stays inside the row limit of the bot's own lists.
           CASE WHEN NOT ?3 AND t.source = 'bot' AND t.external_ref LIKE 'journal:%' THEN 0 ELSE 1 END,
           CASE t.status
             WHEN 'failed' THEN 0
             WHEN 'in_review' THEN 1
             WHEN 'in_progress' THEN 2
             WHEN 'queued' THEN 3
           END,
           CASE WHEN t.status = 'queued' THEN t.created_ms ELSE -t.updated_ms END,
           t.id
         LIMIT ?4",
    )?;
    let rows = statement.query_map(
        params![bot_id, include_helpers, include_external, limit],
        read_todo,
    )?;
    let mut todos = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    hydrate_many(db, &mut todos)?;
    todos.sort_by_key(|todo| todo.waiting.is_some());
    Ok(todos)
}

/// How a request of the person stands that its bot must see before its other work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PersonRequest {
    /// A reply is recorded for exactly this message. A later reply that only may cover it does not count.
    pub answered: bool,
    /// The message is known to have reached the bot.
    pub delivered: bool,
}

/// The open Todos made from the person's own messages (`journal:<task>`) that have no recorded answer or
/// changed in the last day, and those another message of the person was added to in the last day.
pub(super) fn person_requests(
    db: &Connection,
    bot: &str,
    now_ms: i64,
) -> rusqlite::Result<HashMap<i64, PersonRequest>> {
    let recent = now_ms.saturating_sub(STALE_IN_PROGRESS_MS);
    db.prepare_cached(
        "WITH own AS (
             SELECT t.id, t.updated_ms, CAST(substr(t.external_ref, 9) AS INTEGER) AS task
             FROM bot_todos t
             WHERE t.bot = ?1 AND t.source = 'bot' AND t.external_ref LIKE 'journal:%'
               AND t.status NOT IN ('done', 'dismissed')
         ), asked AS (
             SELECT own.id, own.updated_ms,
                    EXISTS (SELECT 1 FROM journal_reply_links l WHERE l.task_id = own.task)
                    OR EXISTS (SELECT 1 FROM task_reply_receipts r WHERE r.task = own.task)
                    OR EXISTS (SELECT 1 FROM journal a WHERE a.answers_task = own.task
                                 AND a.kind = 'reply' AND a.state = 'received') AS answered,
                    coalesce((SELECT j.state = 'sent' FROM journal j WHERE j.id = own.task), 0) AS delivered
             FROM own
         )
         SELECT id, answered, delivered FROM asked WHERE NOT answered OR updated_ms > ?2
         UNION ALL
         SELECT t.id, 1, 1 FROM bot_todos t
         WHERE t.bot = ?1 AND t.source IN ('user', 'bot') AND t.status NOT IN ('done', 'dismissed')
           AND t.updated_ms > ?2 AND instr(coalesce(t.detail, ''), 'Follow-up [journal:') > 0
           AND t.id NOT IN (SELECT id FROM own)",
    )?
    .query_map(params![bot, recent], |r| {
        Ok((r.get(0)?, PersonRequest { answered: r.get(1)?, delivered: r.get(2)? }))
    })?
    .collect()
}

/// Why an `in_progress` Todo is flagged: nobody changed it for `STALE_IN_PROGRESS_MS`.
pub(super) fn stale_note(todo: &BotTodo, now_ms: i64) -> Option<String> {
    (todo.status == "in_progress" && now_ms.saturating_sub(todo.updated_ms) >= STALE_IN_PROGRESS_MS).then(|| {
        format!("[untouched {}]", super::todo_autotrack::format_age(now_ms, todo.updated_ms))
    })
}

/// Includes open todos, their visible plan context, and recent completions up to the fleet limit.
pub(crate) fn collect_fleet(db: &Connection, now_ms: i64) -> rusqlite::Result<Vec<BotTodo>> {
    let cutoff = now_ms.saturating_sub(DONE_WINDOW_MS);
    grouped_todos(db, None, Some(cutoff), FLEET_LIMIT)
}

fn grouped_todos(
    db: &Connection,
    bot: Option<&str>,
    cutoff: Option<i64>,
    limit: i64,
) -> rusqlite::Result<Vec<BotTodo>> {
    let mut statement = db.prepare_cached(
        "WITH RECURSIVE open_todos AS (
             SELECT t.id FROM bot_todos t
             JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
             WHERE (?3 IS NULL OR t.bot = ?3)
               AND (
                   t.source IN ('user', 'bot', 'external')
                   OR (
                       t.source = 'helper'
                       AND t.status = 'in_progress'
                       AND EXISTS (
                           SELECT 1 FROM bot_todo_status_cleanups c
                           WHERE c.todo_id = t.id
                             AND c.new_status = 'in_progress'
                             AND c.batch != 'sweep_48h_helper_in_review'
                       )
                   )
               )
               AND t.status NOT IN ('done', 'dismissed')
         ),
         visible(id) AS (
             SELECT id FROM open_todos
             UNION
             SELECT t.id FROM visible v JOIN bot_todos child ON child.id = v.id
             JOIN bot_todos t ON t.id = child.parent_id AND t.bot = child.bot
             WHERE t.status != 'dismissed' AND t.source IN ('user', 'bot', 'external')
         ),
         descendants(id, bot, depth) AS (
             SELECT t.id, t.bot, 0 FROM visible v JOIN bot_todos t ON t.id = v.id
             UNION
             SELECT t.id, t.bot, d.depth + 1
             FROM descendants d JOIN bot_todos t ON t.parent_id = d.id AND t.bot = d.bot
             WHERE d.depth < 5 AND t.source IN ('user', 'bot', 'external') AND t.status = 'done'
         ),
         plan_rows AS (
             SELECT DISTINCT id FROM descendants
         ),
         recent_done AS (
             SELECT t.id, ROW_NUMBER() OVER (
                 PARTITION BY t.bot ORDER BY coalesce(t.completed_ms, t.updated_ms) DESC, t.id DESC
             ) AS rn
             FROM bot_todos t
             WHERE (?3 IS NULL OR t.bot = ?3)
               AND t.source IN ('user', 'bot', 'external') AND t.status = 'done'
               AND coalesce(t.completed_ms, t.updated_ms) >= ?1
               AND t.id NOT IN (SELECT id FROM plan_rows)
         ),
         included AS (
             SELECT id FROM plan_rows
             UNION ALL SELECT id FROM recent_done WHERE rn <= ?2
         )
         SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                t.helper_launch, t.helper_name, t.eta, t.detail,
                t.created_ms, t.updated_ms, t.completed_ms, t.parent_id, t.sort_order,
                t.external_ref, t.source_url
         FROM included i JOIN bot_todos t ON t.id = i.id
         JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
         ORDER BY
           CASE t.status
             WHEN 'failed' THEN 0
             WHEN 'in_review' THEN 1
             WHEN 'in_progress' THEN 2
             WHEN 'queued' THEN 3
             WHEN 'done' THEN 4
             ELSE 5
           END,
           CASE WHEN t.status = 'queued' THEN t.created_ms ELSE -t.updated_ms END,
           t.id DESC
         LIMIT ?4",
    )?;
    let rows = statement.query_map(params![cutoff, DONE_PER_BOT_LIMIT, bot, limit], read_todo)?;
    let mut todos = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    hydrate_many(db, &mut todos)?;
    // Waiting ones are their own group between the open and the finished ones.
    todos.sort_by_key(|todo| (!todo.is_open(), todo.waiting.is_some()));
    Ok(todos)
}

/// Formats open user, bot, and passive external mirrored tasks for the CLI and MCP.
pub(crate) fn list_text(db: &Connection, bot: &Bot) -> rusqlite::Result<String> {
    let now_ms = crate::history::now();
    let mut items = grouped_todos(db, Some(&bot.id), None, LIST_TEXT_LIMIT + 1)?;
    let truncated = items.len() > LIST_TEXT_LIMIT as usize;
    items.truncate(LIST_TEXT_LIMIT as usize);
    let (waiting, mut items): (Vec<_>, Vec<_>) = items.into_iter().partition(|t| t.waiting.is_some());
    let mut after = Vec::new();
    if !waiting.is_empty() {
        after.push(format!("Waiting ({}), not open work:", waiting.len()));
        after.extend(waiting.iter().map(|todo| format!("  {}", super::todo_waits::line(todo, &todo.title))));
    }
    after.extend(super::todo_questions::over_limit(db, &bot.id)?);
    let dismissed = super::todo_waits::dismissed_lines(db, &bot.id, now_ms)?;
    if !dismissed.is_empty() {
        after.push("Dismissed in the last 24 h:".into());
        after.extend(dismissed);
    }
    if items.is_empty() {
        after.insert(0, "No open todos.".into());
        return Ok(after.join("\n"));
    }
    items.sort_by_key(|t| (t.sort_order, t.id));
    let ids: HashSet<_> = items.iter().map(|t| t.id).collect();
    let mut children = BTreeMap::<Option<i64>, Vec<&BotTodo>>::new();
    for todo in &items {
        children
            .entry(todo.parent_id.filter(|id| ids.contains(id)))
            .or_default()
            .push(todo);
    }
    let mut statement = db.prepare_cached(
        "SELECT parent_id, count(*) FILTER (WHERE status IN ('done', 'dismissed')), count(*)
         FROM bot_todos WHERE bot = ?1 AND parent_id IS NOT NULL
         AND source IN ('user', 'bot', 'external') GROUP BY parent_id",
    )?;
    let progress = statement
        .query_map([&bot.id], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
        .collect::<rusqlite::Result<BTreeMap<i64, (usize, usize)>>>()?;
    let mut lines = Vec::with_capacity(items.len());
    fn render(
        todo: &BotTodo,
        depth: usize,
        children: &BTreeMap<Option<i64>, Vec<&BotTodo>>,
        progress: &BTreeMap<i64, (usize, usize)>,
        legacy_review_ids: &HashSet<i64>,
        now_ms: i64,
        lines: &mut Vec<String>,
    ) {
        let status = match todo.status.as_str() {
            status if todo.source == "external" => format!("external/{status}"),
            "queued" if todo.is_blocked() => format!(
                "blocked by {}",
                todo.blocked_by
                    .iter()
                    .map(|id| format!("#todo-{id}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            "queued" => "ready".into(),
            status => status.to_owned(),
        };
        let mut line = format!(
            "{}#todo-{} [{status}] {}",
            "  ".repeat(depth),
            todo.id,
            todo.title
        );
        if todo.source == "external"
            && let Some(ext_ref) = &todo.external_ref
        {
            line.push_str(&format!(" [ref {ext_ref}]"));
        }
        let nested = children
            .get(&Some(todo.id))
            .map(Vec::as_slice)
            .unwrap_or_default();
        if let Some((done, total)) = progress.get(&todo.id) {
            line.push_str(&format!(" [{done}/{total} done]"));
        }
        if let Some(eta) = &todo.eta {
            line.push_str(&format!(" [ETA {eta}]"));
        }
        if let Some(detail) = &todo.detail {
            line.push_str(&format!(" — {detail}"));
        }
        if todo.status == "in_review" && legacy_review_ids.contains(&todo.id) {
            line.push_str(" [legacy in_review: no person Approve button — verify & todo_done, todo_start, or todo_review --reviewer NAME]");
        }
        if todo.source == "external"
            && let Some(url) = &todo.source_url
        {
            line.push_str(&format!(" ({url})"));
        }
        if todo.source != "external"
            && let Some(note) = stale_note(todo, now_ms)
        {
            line.push_str(&format!(" {note}"));
        }
        lines.push(line);
        for child in nested {
            render(child, depth + 1, children, progress, legacy_review_ids, now_ms, lines);
        }
    }
    let mut legacy_review_ids = HashSet::new();
    for todo in &items {
        if todo.status == "in_review" && matches!(todo.source.as_str(), "bot" | "user") {
            let named = todo
                .detail
                .as_deref()
                .map(|d| has_named_agent_reviewer(db, Some(&bot.id), d))
                .transpose()?
                .unwrap_or(false);
            if !named {
                legacy_review_ids.insert(todo.id);
            }
        }
    }
    for todo in children.get(&None).into_iter().flatten() {
        render(todo, 0, &children, &progress, &legacy_review_ids, now_ms, &mut lines);
    }
    let stale = items
        .iter()
        .filter(|todo| todo.source != "external" && stale_note(todo, now_ms).is_some())
        .count();
    if stale > 0 {
        lines.push(format!(
            "{stale} in_progress for over 24 h without a change (marked [untouched]): check each against the real state, then todo_done, todo_wait, todo_dismiss or continue it."
        ));
    }
    lines.extend(after);
    if truncated {
        lines.push(format!("Todo list truncated to {LIST_TEXT_LIMIT} items."));
    }
    Ok(lines.join("\n"))
}

// ---- Passive External Mirrored Todos ----

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExternalTodoItem {
    pub external_ref: String,
    pub title: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub eta: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default, alias = "priority")]
    pub sort_order: Option<i64>,
    #[serde(default)]
    pub parent_external_ref: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExternalTodoUpsertRequest {
    pub items: Vec<ExternalTodoItem>,
    #[serde(default)]
    pub prune_missing: bool,
    #[serde(default)]
    pub source_prefix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExternalTodosUpsertResult {
    pub bot_id: String,
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub pruned: usize,
    pub pruned_ids: Vec<i64>,
    pub items: Vec<BotTodo>,
}

fn validate_external_ref(raw: &str, field: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("Give each external todo a non-empty {field}."));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters."));
    }
    if trimmed.chars().count() > EXTERNAL_REF_MAX_CHARS {
        return Err(format!(
            "Keep {field} to at most {EXTERNAL_REF_MAX_CHARS} characters."
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_optional_external_ref(raw: Option<&str>, field: &str) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    validate_external_ref(trimmed, field).map(Some)
}

fn validate_source_prefix(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("source_prefix must be non-empty when provided.".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("source_prefix must not contain control characters.".into());
    }
    if trimmed.chars().count() > EXTERNAL_REF_MAX_CHARS {
        return Err(format!(
            "Keep source_prefix to at most {EXTERNAL_REF_MAX_CHARS} characters."
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_source_url(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > SOURCE_URL_MAX_CHARS {
        return Err(format!(
            "Keep source_url to at most {SOURCE_URL_MAX_CHARS} characters."
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("source_url must not contain whitespace or control characters.".into());
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err("source_url must start with http:// or https://.".into());
    }
    Ok(Some(trimmed.to_owned()))
}

fn normalize_external_status(raw: Option<&str>) -> Result<&'static str, String> {
    match raw.map(str::trim) {
        None | Some("") | Some("queued") => Ok("queued"),
        Some("in_progress") => Ok("in_progress"),
        Some("in_review") | Some("review") => Ok("in_review"),
        Some("done") => Ok("done"),
        Some("failed") => Ok("failed"),
        Some("dismissed") => Ok("dismissed"),
        Some(other) => Err(format!(
            "Invalid external todo status {other:?}. Must be one of: queued, in_progress, in_review (or review), done, failed, dismissed."
        )),
    }
}

struct ValidatedExternalItem {
    external_ref: String,
    title: String,
    detail: Option<String>,
    status: &'static str,
    eta: Option<String>,
    source_url: Option<String>,
    sort_order: Option<i64>,
    parent_external_ref: Option<String>,
}

/// Idempotently upserts passive external mirrored todos (`source = 'external'`) for `bot`.
///
/// Guarantees zero bot wakes, zero backoff resets, and zero auto-dispatch side effects.
pub(crate) fn upsert_external(
    db: &Connection,
    bot: &str,
    request: ExternalTodoUpsertRequest,
    now: i64,
) -> Checked<ExternalTodosUpsertResult> {
    if request.items.len() > EXTERNAL_BATCH_MAX_ITEMS {
        return Ok(Err(format!(
            "An external todo sync batch takes at most {EXTERNAL_BATCH_MAX_ITEMS} items."
        )));
    }
    let source_prefix = checked!(validate_source_prefix(request.source_prefix.as_deref()));

    let mut validated = Vec::with_capacity(request.items.len());
    let mut seen_refs = HashSet::with_capacity(request.items.len());
    for item in &request.items {
        let external_ref = checked!(validate_external_ref(&item.external_ref, "external_ref"));
        if let Some(prefix) = &source_prefix
            && !external_ref.starts_with(prefix)
        {
            return Ok(Err(format!(
                "external_ref {external_ref:?} does not match source_prefix {prefix:?}."
            )));
        }
        if !seen_refs.insert(external_ref.clone()) {
            return Ok(Err(format!(
                "Duplicate external_ref {external_ref:?} in batch."
            )));
        }
        let title = checked!(validate_title(&item.title));
        let detail = checked!(validate_detail(item.detail.as_deref()));
        let status = checked!(normalize_external_status(item.status.as_deref()));
        let eta = checked!(validate_eta(item.eta.as_deref()));
        let source_url = checked!(validate_source_url(item.source_url.as_deref()));
        checked!(validate_sort_order(item.sort_order));
        let parent_external_ref = checked!(validate_optional_external_ref(
            item.parent_external_ref.as_deref(),
            "parent_external_ref",
        ));
        if parent_external_ref.as_deref() == Some(external_ref.as_str()) {
            return Ok(Err(format!(
                "External todo {external_ref:?} cannot be its own parent."
            )));
        }
        validated.push(ValidatedExternalItem {
            external_ref,
            title,
            detail,
            status,
            eta,
            source_url,
            sort_order: item.sort_order,
            parent_external_ref,
        });
    }

    atomic(db, || {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bots WHERE id = ?1 AND removed_ms IS NULL)",
            [bot],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(Err("This bot is no longer registered.".into()));
        }

        let mut existing_stmt = db.prepare_cached(
            "SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                    t.helper_launch, t.helper_name, t.eta, t.detail,
                    t.created_ms, t.updated_ms, t.completed_ms, t.parent_id, t.sort_order,
                    t.external_ref, t.source_url
             FROM bot_todos t
             JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
             WHERE t.bot = ?1 AND t.source = 'external' AND t.external_ref IS NOT NULL
             ORDER BY t.id ASC",
        )?;
        let existing_rows = existing_stmt
            .query_map([bot], read_todo)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(existing_stmt);

        let mut existing_by_ref: HashMap<String, BotTodo> = HashMap::with_capacity(existing_rows.len());
        let mut ref_to_id: HashMap<String, i64> = HashMap::with_capacity(existing_rows.len() + validated.len());
        for row in existing_rows {
            if let Some(ext_ref) = row.external_ref.clone() {
                ref_to_id.insert(ext_ref.clone(), row.id);
                existing_by_ref.insert(ext_ref, row);
            }
        }

        let previous_max: i64 =
            db.query_row("SELECT coalesce(max(id), 0) FROM bot_todos", [], |r| r.get(0))?;

        // Pass 1: insert new external todos so every external_ref in the batch has a row id.
        let mut batch_ids: Vec<(i64, bool)> = Vec::with_capacity(validated.len());
        for item in &validated {
            if let Some(existing) = existing_by_ref.get(&item.external_ref) {
                batch_ids.push((existing.id, false));
            } else {
                let completed_ms = (item.status == "done").then_some(now);
                let id: i64 = db.query_row(
                    "INSERT INTO bot_todos (
                        bot, title, status, source, eta, detail,
                        created_ms, updated_ms, completed_ms, sort_order,
                        external_ref, source_url
                     )
                     VALUES (?1, ?2, ?3, 'external', ?4, ?5, ?6, ?6, ?7, 0, ?8, ?9)
                     RETURNING id",
                    params![
                        bot,
                        item.title,
                        item.status,
                        item.eta,
                        item.detail,
                        now,
                        completed_ms,
                        item.external_ref,
                        item.source_url,
                    ],
                    |r| r.get(0),
                )?;
                ref_to_id.insert(item.external_ref.clone(), id);
                batch_ids.push((id, true));
            }
        }

        // Pass 2: resolve parent_external_ref and apply changes idempotently.
        let mut created = 0usize;
        let mut updated = 0usize;
        let mut unchanged = 0usize;
        let mut parent_check_ids = Vec::new();

        for (&(id, is_new), item) in batch_ids.iter().zip(&validated) {
            let desired_parent_id = match &item.parent_external_ref {
                Some(parent_ref) => match ref_to_id.get(parent_ref).copied() {
                    Some(parent_id) => Some(parent_id),
                    None => {
                        return Ok(Err(format!(
                            "Unknown parent_external_ref {parent_ref:?} for this bot."
                        )));
                    }
                },
                None => None,
            };
            if desired_parent_id.is_some() {
                parent_check_ids.push(id);
            }

            if is_new {
                let order = match item.sort_order {
                    Some(order) => order,
                    None => next_order(db, bot, desired_parent_id, Some(previous_max), Some(id))?,
                };
                db.execute(
                    "UPDATE bot_todos SET parent_id = ?2, sort_order = ?3 WHERE id = ?1",
                    params![id, desired_parent_id, order],
                )?;
                created += 1;
            } else {
                let existing = &existing_by_ref[&item.external_ref];
                let desired_sort_order = match item.sort_order {
                    Some(order) => order,
                    None if desired_parent_id != existing.parent_id => {
                        next_order(db, bot, desired_parent_id, None, None)?
                    }
                    None => existing.sort_order,
                };
                let changed = existing.title != item.title
                    || existing.status != item.status
                    || existing.detail != item.detail
                    || existing.eta != item.eta
                    || existing.source_url != item.source_url
                    || existing.parent_id != desired_parent_id
                    || existing.sort_order != desired_sort_order;
                if changed {
                    let completed_ms = match item.status {
                        "done" => existing.completed_ms.or(Some(now)),
                        "dismissed" => existing.completed_ms,
                        _ => None,
                    };
                    db.execute(
                        "UPDATE bot_todos
                         SET title = ?2,
                             status = ?3,
                             detail = ?4,
                             eta = ?5,
                             source_url = ?6,
                             parent_id = ?7,
                             sort_order = ?8,
                             updated_ms = ?9,
                             completed_ms = ?10
                         WHERE id = ?1 AND bot = ?11 AND source = 'external'",
                        params![
                            id,
                            item.title,
                            item.status,
                            item.detail,
                            item.eta,
                            item.source_url,
                            desired_parent_id,
                            desired_sort_order,
                            now,
                            completed_ms,
                            bot,
                        ],
                    )?;
                    updated += 1;
                } else {
                    unchanged += 1;
                }
            }
        }

        for id in parent_check_ids {
            checked!(check_graph(db, id, true, false)?);
        }

        // Optional reconciliation: dismiss open external todos missing from this batch
        // (scoped to source_prefix when provided).
        let mut pruned_ids = Vec::new();
        if request.prune_missing {
            let mut candidates: Vec<&BotTodo> = existing_by_ref
                .values()
                .filter(|todo| todo.is_open())
                .filter(|todo| {
                    let Some(ext_ref) = todo.external_ref.as_deref() else {
                        return false;
                    };
                    if seen_refs.contains(ext_ref) {
                        return false;
                    }
                    source_prefix
                        .as_deref()
                        .is_none_or(|prefix| ext_ref.starts_with(prefix))
                })
                .collect();
            candidates.sort_by_key(|todo| todo.id);
            for todo in candidates {
                db.execute(
                    "UPDATE bot_todos SET status = 'dismissed', updated_ms = ?2
                     WHERE id = ?1 AND bot = ?3 AND source = 'external'
                       AND status NOT IN ('done', 'dismissed')",
                    params![todo.id, now, bot],
                )?;
                pruned_ids.push(todo.id);
            }
        }

        let mut items = Vec::with_capacity(batch_ids.len());
        for (id, _) in batch_ids {
            let todo = one(db, bot, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            items.push(todo);
        }

        Ok(Ok(ExternalTodosUpsertResult {
            bot_id: bot.to_owned(),
            created,
            updated,
            unchanged,
            pruned: pruned_ids.len(),
            pruned_ids,
            items,
        }))
    })
}

// ---- Zero-Token Helper Lifecycle Sync ----

/// Automatically inserts an `in_progress` todo row when a registered bot starts a non-review helper.
/// Uses `INSERT OR IGNORE` on the unique `helper_launch` index so retries are idempotent.
pub(crate) fn on_helper_started(
    db: &Connection,
    parent_key: &str,
    helper_launch: i64,
    helper_name: &str,
    task: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<i64>> {
    let Who::Bot(bot) = super::of_launch(db, parent_key)? else {
        return Ok(None);
    };
    let title = extract_helper_title(task);
    db.execute(
        "INSERT OR IGNORE INTO bot_todos
            (bot, title, status, source, helper_launch, helper_name, created_ms, updated_ms)
         VALUES (?1, ?2, 'in_progress', 'helper', ?3, ?4, ?5, ?5)",
        params![bot.id, title, helper_launch, helper_name, now_ms],
    )?;
    db.query_row(
        "SELECT id FROM bot_todos WHERE helper_launch = ?1",
        [helper_launch],
        |row| row.get(0),
    )
    .optional()
}

const REVIEW_AWAITING_DETAIL: &str = "Awaiting review";
const REVIEW_PASS_DETAIL: &str = "Verified by review (PASS)";
const REVIEW_CONCERNS_DETAIL: &str = "Review CONCERNS — fix & verify";
const REVIEW_FAIL_DETAIL: &str = "Review FAIL — needs fixes";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewVerdict {
    Pass,
    Concerns,
    Fail,
}

/// Parses the leading `PASS`, `CONCERNS`, or `FAIL` verdict word from a `--review` helper reply.
pub(crate) fn parse_review_verdict(reply: &str) -> Option<ReviewVerdict> {
    let first_line = reply.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut rest = first_line
        .trim_start_matches(|c: char| matches!(c, '#' | '*' | '_' | '`' | '>' | '-' | '•') || c.is_whitespace());
    if rest.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("verdict:")) {
        rest = rest[8..].trim_start_matches(|c: char| {
            matches!(c, '*' | '_' | '`') || c.is_whitespace()
        });
    }
    let word: String = rest.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    if word.eq_ignore_ascii_case("PASS") {
        Some(ReviewVerdict::Pass)
    } else if word.eq_ignore_ascii_case("CONCERNS") {
        Some(ReviewVerdict::Concerns)
    } else if word.eq_ignore_ascii_case("FAIL") {
        Some(ReviewVerdict::Fail)
    } else {
        None
    }
}

fn fingerprint_branch(fingerprint: &str) -> Option<&str> {
    for token in fingerprint.split_whitespace() {
        if let Some(rest) = token.strip_prefix("ref=") {
            let branch = rest.strip_prefix("refs/heads/").unwrap_or(rest).trim();
            if !branch.is_empty() {
                return Some(branch);
            }
        }
    }
    None
}

fn normalize_path(raw: &str) -> std::path::PathBuf {
    let trimmed = raw.trim().trim_end_matches('/');
    let stripped = trimmed
        .strip_prefix("/private")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(trimmed);
    std::path::PathBuf::from(if stripped.is_empty() { "/" } else { stripped })
}

fn apply_review_verdict(
    db: &Connection,
    review_key: &str,
    reply_text: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let Some(verdict) = parse_review_verdict(reply_text) else {
        return Ok(false);
    };
    // A chained verdict must pass the author's CLI checkout check. Never let
    // its unverified text sign off a todo via the explicit review path heuristic.
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM helper_review_chains c JOIN journal j
         ON j.id=c.review_launch WHERE j.launch_key=?1)",
        [review_key],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(false);
    }
    let Ok(Some((fingerprint, folder))) = crate::helpers::review_check(db, review_key) else {
        return Ok(false);
    };
    let parent_key: Option<String> = db
        .query_row(
            "SELECT h.parent_key
             FROM helpers h
             JOIN journal j ON j.id = h.launch
             WHERE j.launch_key = ?1",
            [review_key],
            |row| row.get(0),
        )
        .optional()?;
    let Some(parent_key) = parent_key else {
        return Ok(false);
    };
    let Who::Bot(bot) = super::of_launch(db, &parent_key)? else {
        return Ok(false);
    };

    let review_path = normalize_path(&folder);
    let review_branch = fingerprint_branch(&fingerprint);

    let mut stmt = db.prepare_cached(
        "SELECT t.id, w.repo, w.dir, w.branch
         FROM bot_todos t
         JOIN helper_worktrees w ON w.launch = t.helper_launch
         WHERE t.bot = ?1
           AND t.source = 'helper'
           AND (t.status IN ('in_review', 'in_progress')
                OR (t.status = 'failed' AND t.detail = ?2))
         ORDER BY
           CASE t.status WHEN 'in_review' THEN 0 WHEN 'in_progress' THEN 1 ELSE 2 END ASC,
           t.updated_ms DESC,
           t.id DESC",
    )?;
    let candidates: Vec<(i64, String, String, String)> = stmt
        .query_map(params![&bot.id, REVIEW_FAIL_DETAIL], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let mut best: Option<(u8, i64)> = None;
    for (todo_id, repo, dir, branch) in candidates {
        let repo_path = normalize_path(&repo);
        let wt_path = repo_path.join(crate::helpers::worktree::FOLDER).join(&dir);
        let tier = if review_path == wt_path || review_path.starts_with(&wt_path) {
            Some(0)
        } else if review_branch == Some(branch.as_str())
            && (review_path == repo_path || review_path.starts_with(&repo_path))
        {
            Some(1)
        } else if review_branch == Some(branch.as_str())
            && !matches!(branch.as_str(), "main" | "master")
            && (repo.trim().is_empty()
                || review_path == repo_path
                || review_path.starts_with(&repo_path))
        {
            Some(2)
        } else {
            None
        };
        if let Some(tier) = tier
            && best.is_none_or(|(best_tier, _)| tier < best_tier)
        {
            best = Some((tier, todo_id));
            if tier == 0 {
                break;
            }
        }
    }

    let Some((_, todo_id)) = best else {
        return Ok(false);
    };

    let (status, detail, completed_ms) = match verdict {
        ReviewVerdict::Pass => ("done", REVIEW_PASS_DETAIL, Some(now_ms)),
        ReviewVerdict::Concerns => ("in_progress", REVIEW_CONCERNS_DETAIL, None),
        ReviewVerdict::Fail => ("failed", REVIEW_FAIL_DETAIL, None),
    };
    let changed = db.execute(
        "UPDATE bot_todos
         SET status = ?2, detail = ?3, updated_ms = ?4, completed_ms = ?5
         WHERE id = ?1
           AND (status IN ('in_review', 'in_progress')
                OR (status = 'failed' AND detail = ?6))",
        params![todo_id, status, detail, now_ms, completed_ms, REVIEW_FAIL_DETAIL],
    )?;
    Ok(changed > 0)
}

/// Handles a clean final helper reply at zero extra LLM tokens:
/// - For a `--review` helper, parses `PASS`/`CONCERNS`/`FAIL` and updates the linked parent bot's worktree todo.
/// - For a `--worktree` helper, transitions its todo to `in_review` (`"Awaiting review"`) rather than `done`.
/// - For a non-worktree helper, transitions its todo to `done`.
/// Never overwrites `failed` or `dismissed` items.
pub(crate) fn on_helper_replied(
    db: &Connection,
    launch_key: &str,
    reply_text: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    if crate::helpers::is_review(db, launch_key) {
        return apply_review_verdict(db, launch_key, reply_text, now_ms);
    }
    let has_worktree: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM helper_worktrees
            WHERE launch = (SELECT id FROM journal WHERE launch_key = ?1)
        )",
        [launch_key],
        |row| row.get(0),
    )?;
    let changed = if has_worktree {
        db.execute(
            "UPDATE bot_todos
             SET status = 'in_review', detail = ?3, updated_ms = ?2, completed_ms = NULL
             WHERE helper_launch = (SELECT id FROM journal WHERE launch_key = ?1)
               AND status IN ('in_progress', 'queued')",
            params![launch_key, now_ms, REVIEW_AWAITING_DETAIL],
        )?
    } else {
        db.execute(
            "UPDATE bot_todos
             SET status = 'done', updated_ms = ?2, completed_ms = ?2
             WHERE helper_launch = (SELECT id FROM journal WHERE launch_key = ?1)
               AND status IN ('in_progress', 'queued')",
            params![launch_key, now_ms],
        )?
    };
    Ok(changed > 0)
}

/// Returns the stored review verdict for a helper todo, consulting both the latest chained
/// review helper's reply in `helper_replies` (parsed via `parse_review_verdict`) and the todo's
/// `detail` text. A `CONCERNS` or `FAIL` verdict from either source is returned conservatively.
fn stored_helper_review_verdict(
    db: &Connection,
    helper_launch: i64,
    detail: Option<&str>,
) -> rusqlite::Result<Option<ReviewVerdict>> {
    let chain_reply: Option<String> = db
        .prepare_cached(
            "SELECT r.text
             FROM helper_review_chains c
             JOIN journal j ON j.id = c.review_launch
             JOIN helper_replies r ON r.reply_for = j.launch_key
             WHERE c.source_launch = ?1
               AND c.review_launch IS NOT NULL
             ORDER BY r.id DESC
             LIMIT 1",
        )?
        .query_row([helper_launch], |r| r.get(0))
        .optional()?;
    let chain_verdict = chain_reply.as_deref().and_then(parse_review_verdict);
    let detail_lower = detail.unwrap_or("").to_ascii_lowercase();
    let detail_fail = detail_lower.contains("review fail");
    let detail_concerns = detail_lower.contains("review concerns");

    if matches!(chain_verdict, Some(ReviewVerdict::Fail)) || detail_fail {
        Ok(Some(ReviewVerdict::Fail))
    } else if matches!(chain_verdict, Some(ReviewVerdict::Concerns)) || detail_concerns {
        Ok(Some(ReviewVerdict::Concerns))
    } else {
        Ok(chain_verdict)
    }
}

fn reopen_detail_for_verdict(verdict: ReviewVerdict, current: Option<&str>) -> String {
    let trimmed = current.map(str::trim).unwrap_or("");
    if trimmed.is_empty() || trimmed == REVIEW_AWAITING_DETAIL {
        match verdict {
            ReviewVerdict::Fail => REVIEW_FAIL_DETAIL.to_owned(),
            ReviewVerdict::Concerns => REVIEW_CONCERNS_DETAIL.to_owned(),
            ReviewVerdict::Pass => trimmed.to_owned(),
        }
    } else {
        trimmed.to_owned()
    }
}

fn notify_dismissal_unblocks(
    db: &Connection,
    bot_id: &str,
    todo_id: i64,
    parent_id: Option<i64>,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let unblocks_dependent: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM bot_todo_deps d
             JOIN bot_todos t ON t.id = d.todo_id
             WHERE d.depends_on_id = ?1 AND t.bot = ?2 AND t.status = 'queued'
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todo_deps d2
                   JOIN bot_todos p ON p.id = d2.depends_on_id
                   WHERE d2.todo_id = t.id AND p.status NOT IN ('done', 'dismissed')
               )
         )",
        params![todo_id, bot_id],
        |r| r.get(0),
    )?;
    let unblocks_parent = if let Some(pid) = parent_id {
        let open_child: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_todos WHERE bot = ?1 AND parent_id = ?2
             AND status NOT IN ('done', 'dismissed'))",
            params![bot_id, pid],
            |r| r.get(0),
        )?;
        !open_child && one(db, bot_id, pid)?.is_some_and(|p| actionable(&p))
    } else {
        false
    };
    if unblocks_dependent || unblocks_parent {
        let _ = super::missions::reset_backoff(db, bot_id, now_ms);
    }
    Ok(())
}

/// Handles a helper's `in_review` todo when the parent bot has processed the helper's answer
/// (`bot_outbox.state = 'typed' AND outcome = 'replied'`), unless the parent reopened or flagged
/// the todo during that turn or a newer followup/review chain is still open:
/// - If the review verdict is `CONCERNS` or `FAIL` (from stored review reply or detail), the todo
///   is NEVER closed; it moves `in_review` -> `in_progress` back to the owning bot.
/// - Otherwise it closes as `dismissed` with detail `"absorbed by parent"` (not `done`).
pub(crate) fn on_helper_followup_replied(
    db: &Connection,
    outbox_id: i64,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let turn_start_ms: Option<i64> = db
        .prepare_cached(
            "SELECT coalesce(typed_ms, created_ms) FROM bot_outbox
             WHERE id = ?1 AND state = 'typed' AND outcome = 'replied'",
        )?
        .query_row([outbox_id], |r| r.get(0))
        .optional()?;
    let Some(turn_start_ms) = turn_start_ms else {
        return Ok(0);
    };
    let mut stmt = db.prepare_cached(
        "SELECT id, bot, helper_launch, detail, parent_id
         FROM bot_todos
         WHERE source = 'helper'
           AND status = 'in_review'
           AND helper_launch IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM helper_review_chains c
               WHERE c.source_launch = bot_todos.helper_launch
                 AND c.state IN ('pending', 'running')
           )
           AND (
               EXISTS (
                   SELECT 1 FROM helper_followups f
                   WHERE f.launch = bot_todos.helper_launch
                     AND f.cancelled = 0
                     AND f.outbox = ?1
                     AND NOT EXISTS (
                         SELECT 1 FROM helper_followups f2
                         WHERE f2.launch = bot_todos.helper_launch
                           AND f2.cancelled = 0
                           AND f2.task > f.task
                     )
               )
               OR EXISTS (
                   SELECT 1 FROM helper_review_chains c
                   JOIN helper_followups f ON f.launch = c.review_launch
                   WHERE c.source_launch = bot_todos.helper_launch
                     AND c.state = 'completed'
                     AND f.cancelled = 0
                     AND f.outbox = ?1
                     AND NOT EXISTS (
                         SELECT 1 FROM helper_followups f2
                         WHERE f2.launch = c.review_launch
                           AND f2.cancelled = 0
                           AND f2.task > f.task
                     )
                     AND NOT EXISTS (
                         SELECT 1 FROM helper_followups fd
                         LEFT JOIN bot_outbox od ON od.id = fd.outbox
                         WHERE fd.launch = bot_todos.helper_launch
                           AND fd.cancelled = 0
                           AND (fd.outbox IS NULL OR od.state != 'typed' OR coalesce(od.outcome, '') != 'replied')
                     )
               )
           )
           AND (
               updated_ms < ?2
               OR (updated_ms = ?2 AND coalesce(detail, '') IN ('', ?3, ?4, ?5))
           )",
    )?;
    let rows = stmt
        .query_map(
            params![
                outbox_id,
                turn_start_ms,
                REVIEW_AWAITING_DETAIL,
                REVIEW_CONCERNS_DETAIL,
                REVIEW_FAIL_DETAIL
            ],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut changed = 0;
    for (id, bot_id, helper_launch, detail, parent_id) in rows {
        let verdict = stored_helper_review_verdict(db, helper_launch, detail.as_deref())?;
        if let Some(v @ (ReviewVerdict::Concerns | ReviewVerdict::Fail)) = verdict {
            let next_detail = reopen_detail_for_verdict(v, detail.as_deref());
            changed += db.execute(
                "UPDATE bot_todos
                 SET status = 'in_progress', detail = ?2, updated_ms = ?3, completed_ms = NULL
                 WHERE id = ?1 AND status = 'in_review'",
                params![id, next_detail, now_ms],
            )?;
        } else {
            let updated = db.execute(
                "UPDATE bot_todos
                 SET status = 'dismissed', detail = ?2, updated_ms = ?3
                 WHERE id = ?1 AND status = 'in_review'",
                params![id, ABSORBED_BY_PARENT_REASON, now_ms],
            )?;
            if updated > 0 {
                changed += updated;
                notify_dismissal_unblocks(db, &bot_id, id, parent_id, now_ms)?;
            }
        }
    }
    Ok(changed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HelperInReviewOutcome {
    DismissAbsorbedByParent {
        reason: &'static str,
    },
    DismissByAge {
        reason: &'static str,
        detail: String,
    },
    ReopenReviewToBot {
        verdict: ReviewVerdict,
        next_detail: String,
        reason: &'static str,
    },
    LeaveOpen {
        reason: &'static str,
    },
}

#[derive(Clone, Copy, Debug)]
enum HelperCleanupMode {
    Sweep48h { window_cutoff_ms: i64 },
    OneTime { concerns_cutoff_ms: i64, run_ms: i64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HelperInReviewRow {
    id: i64,
    bot: String,
    status: String,
    detail: Option<String>,
    updated_ms: i64,
    completed_ms: Option<i64>,
    parent_id: Option<i64>,
    /// When the newest delivery to the owning bot was typed, or queued if it never was.
    delivered_ms: Option<i64>,
    verdict: Option<ReviewVerdict>,
    outcome: HelperInReviewOutcome,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HelperCleanupReport {
    pub cutoff_ms: i64,
    pub total_helper_in_review: usize,
    pub outcomes: BTreeMap<String, Vec<i64>>,
    pub counts: BTreeMap<String, usize>,
    pub row_updated_ms: BTreeMap<i64, i64>,
}

#[derive(Clone, Debug, Deserialize)]
struct HelperCleanupExpect {
    cutoff_ms: i64,
    row_updated_ms: BTreeMap<i64, i64>,
    #[serde(default)]
    outcomes: BTreeMap<String, Vec<i64>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CleanupAddedTodo {
    pub bot: String,
    pub todo_id: i64,
    pub title: String,
    pub count: usize,
    pub dismissed_ids: Vec<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HelperCleanupUndoResult {
    pub restored: usize,
    pub removed_added: usize,
    pub kept_added: usize,
}

fn format_utc_date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string()
}

fn dismiss_by_age_detail(run_ms: i64) -> String {
    format!(
        "review CONCERNS, closed by age {}, fix not verified",
        format_utc_date(run_ms)
    )
}

fn rollup_todo_title(count: usize) -> String {
    format!("Check {count} old review findings")
}

fn format_rollup_todo_detail(ids: &[i64], ids_out_path: &std::path::Path) -> String {
    let tokens: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    let full = format!("ids {}{ROLLUP_DETAIL_SUFFIX}", tokens.join(", "));
    if full.chars().count() <= DETAIL_MAX_CHARS {
        return full;
    }

    let full_label = ids_out_path.display().to_string();
    let short_label = ids_out_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| full_label.clone());

    for label in [full_label.as_str(), short_label.as_str()] {
        let mut shown = Vec::new();
        for (idx, tok) in tokens.iter().enumerate() {
            shown.push(tok.as_str());
            let rest = tokens.len() - (idx + 1);
            let candidate = if rest == 0 {
                format!("ids {}{ROLLUP_DETAIL_SUFFIX}", shown.join(", "))
            } else {
                format!(
                    "ids {}, +{rest} more in {label}{ROLLUP_DETAIL_SUFFIX}",
                    shown.join(", ")
                )
            };
            if candidate.chars().count() > DETAIL_MAX_CHARS {
                shown.pop();
                break;
            }
        }
        if !shown.is_empty() {
            let rest = tokens.len() - shown.len();
            return format!(
                "ids {}, +{rest} more in {label}{ROLLUP_DETAIL_SUFFIX}",
                shown.join(", ")
            );
        }
    }

    let fallback = format!(
        "ids: all {} in {short_label}{ROLLUP_DETAIL_SUFFIX}",
        tokens.len()
    );
    if fallback.chars().count() <= DETAIL_MAX_CHARS {
        fallback
    } else {
        collapse_line(&fallback, DETAIL_MAX_CHARS)
    }
}

fn outcome_key(outcome: &HelperInReviewOutcome) -> String {
    match outcome {
        HelperInReviewOutcome::DismissAbsorbedByParent { reason } => {
            format!("dismiss_absorbed_by_parent:{reason}")
        }
        HelperInReviewOutcome::DismissByAge { reason, .. } => {
            format!("dismiss_by_age:{reason}")
        }
        HelperInReviewOutcome::ReopenReviewToBot { reason, .. } => {
            format!("reopen_to_bot:{reason}")
        }
        HelperInReviewOutcome::LeaveOpen { reason } => format!("leave_open:{reason}"),
    }
}

fn classify_helper_in_review_rows(
    db: &Connection,
    mode: HelperCleanupMode,
) -> rusqlite::Result<Vec<HelperInReviewRow>> {
    let mut stmt = db.prepare_cached(
        "WITH candidate AS (
             SELECT
                 t.id,
                 t.bot,
                 t.status,
                 t.helper_launch,
                 t.detail,
                 t.updated_ms,
                 t.completed_ms,
                 t.parent_id,
                 EXISTS (
                     SELECT 1 FROM helper_review_chains c
                     WHERE c.source_launch = t.helper_launch
                       AND c.state IN ('pending', 'running')
                 ) AS chain_in_flight,
                 (
                     SELECT f.task FROM helper_followups f
                     WHERE f.launch = t.helper_launch AND f.cancelled = 0
                     ORDER BY f.task DESC LIMIT 1
                 ) AS latest_direct_task,
                 (
                     SELECT f.task FROM helper_review_chains c
                     JOIN helper_followups f ON f.launch = c.review_launch AND f.cancelled = 0
                     WHERE c.source_launch = t.helper_launch AND c.state = 'completed'
                     ORDER BY f.task DESC LIMIT 1
                 ) AS latest_chain_task,
                 EXISTS (
                     SELECT 1 FROM helper_review_chains c
                     WHERE c.source_launch = t.helper_launch AND c.state = 'completed'
                 ) AS has_completed_chain
             FROM bot_todos t
             WHERE t.source = 'helper'
               AND t.status = 'in_review'
         )
         SELECT
             c.id,
             c.bot,
             c.status,
             c.helper_launch,
             c.detail,
             c.updated_ms,
             c.completed_ms,
             c.parent_id,
             c.chain_in_flight,
             c.latest_direct_task,
             c.latest_chain_task,
             c.has_completed_chain,
             od.state,
             od.outcome,
             coalesce(od.typed_ms, od.created_ms),
             oc.state,
             oc.outcome,
             coalesce(oc.typed_ms, oc.created_ms)
         FROM candidate c
         LEFT JOIN helper_followups fd ON fd.task = c.latest_direct_task
         LEFT JOIN bot_outbox od ON od.id = fd.outbox
         LEFT JOIN helper_followups fc ON fc.task = c.latest_chain_task
         LEFT JOIN bot_outbox oc ON oc.id = fc.outbox
         ORDER BY c.id",
    )?;
    let raw_rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, bool>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<i64>>(10)?,
                r.get::<_, bool>(11)?,
                r.get::<_, Option<String>>(12)?,
                r.get::<_, Option<String>>(13)?,
                r.get::<_, Option<i64>>(14)?,
                r.get::<_, Option<String>>(15)?,
                r.get::<_, Option<String>>(16)?,
                r.get::<_, Option<i64>>(17)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut out = Vec::with_capacity(raw_rows.len());
    for (
        id,
        bot,
        status,
        helper_launch,
        detail,
        updated_ms,
        completed_ms,
        parent_id,
        chain_in_flight,
        latest_direct_task,
        latest_chain_task,
        has_completed_chain,
        direct_state,
        direct_outcome,
        direct_ts,
        chain_state,
        chain_outcome,
        chain_ts,
    ) in raw_rows
    {
        let delivered_ms = direct_ts.max(chain_ts);
        let verdict = match helper_launch {
            Some(launch) => stored_helper_review_verdict(db, launch, detail.as_deref())?,
            None => None,
        };
        let outcome = 'classify: {
            if helper_launch.is_none() {
                break 'classify HelperInReviewOutcome::LeaveOpen {
                    reason: "no_helper_launch",
                };
            }
            if chain_in_flight {
                break 'classify HelperInReviewOutcome::LeaveOpen {
                    reason: "review_chain_in_flight",
                };
            }
            let direct_replied = latest_direct_task.is_some()
                && direct_state.as_deref() == Some("typed")
                && direct_outcome.as_deref() == Some("replied");
            let chain_replied = latest_chain_task.is_some()
                && chain_state.as_deref() == Some("typed")
                && chain_outcome.as_deref() == Some("replied");
            let reply_ts = delivered_ms;

            let all_followups_replied = (latest_direct_task.is_some() || latest_chain_task.is_some())
                && (latest_direct_task.is_none() || direct_replied)
                && (!has_completed_chain || chain_replied)
                && reply_ts.is_some();

            if !all_followups_replied {
                let reason = if matches!(direct_state.as_deref(), Some("failed" | "dropped"))
                    || (has_completed_chain
                        && matches!(chain_state.as_deref(), Some("failed" | "dropped")))
                {
                    "delivery_failed_or_dropped"
                } else if direct_state.as_deref() == Some("deferred")
                    || (has_completed_chain && chain_state.as_deref() == Some("deferred"))
                {
                    "delivery_deferred"
                } else if matches!(direct_state.as_deref(), Some("pending" | "typing"))
                    || (has_completed_chain
                        && matches!(chain_state.as_deref(), Some("pending" | "typing")))
                {
                    // Still on its way; it ends as typed, failed or dropped.
                    "delivery_pending"
                } else if (latest_direct_task.is_some()
                    && direct_state.as_deref() == Some("typed")
                    && direct_outcome.is_none())
                    || (has_completed_chain
                        && latest_chain_task.is_some()
                        && chain_state.as_deref() == Some("typed")
                        && chain_outcome.is_none())
                {
                    "parent_never_replied"
                } else {
                    "no_active_followup_or_cancelled"
                };
                break 'classify HelperInReviewOutcome::LeaveOpen { reason };
            }

            let reply_ts = reply_ts.unwrap();
            if let HelperCleanupMode::Sweep48h { window_cutoff_ms } = mode
                && (updated_ms > window_cutoff_ms || reply_ts > window_cutoff_ms)
            {
                break 'classify HelperInReviewOutcome::LeaveOpen {
                    reason: "within_48h_window",
                };
            }

            if let Some(v @ (ReviewVerdict::Concerns | ReviewVerdict::Fail)) = verdict {
                if v == ReviewVerdict::Concerns
                    && let HelperCleanupMode::OneTime {
                        concerns_cutoff_ms,
                        run_ms,
                    } = mode
                    && updated_ms < concerns_cutoff_ms
                {
                    break 'classify HelperInReviewOutcome::DismissByAge {
                        reason: "review_concerns",
                        detail: dismiss_by_age_detail(run_ms),
                    };
                }
                let reason = match v {
                    ReviewVerdict::Concerns => "review_concerns",
                    ReviewVerdict::Fail => "review_fail",
                    ReviewVerdict::Pass => unreachable!(),
                };
                let next_detail = reopen_detail_for_verdict(v, detail.as_deref());
                break 'classify HelperInReviewOutcome::ReopenReviewToBot {
                    verdict: v,
                    next_detail,
                    reason,
                };
            }

            let detail_untouched = matches!(
                detail.as_deref().unwrap_or(""),
                "" | REVIEW_AWAITING_DETAIL
            );
            if updated_ms > reply_ts || (updated_ms == reply_ts && !detail_untouched) {
                break 'classify HelperInReviewOutcome::LeaveOpen {
                    reason: "updated_or_flagged_after_reply",
                };
            }

            let reason = if latest_direct_task.is_some() {
                "parent_followup_replied"
            } else {
                "parent_chain_review_replied"
            };
            HelperInReviewOutcome::DismissAbsorbedByParent { reason }
        };

        out.push(HelperInReviewRow {
            id,
            bot,
            status,
            detail,
            updated_ms,
            completed_ms,
            parent_id,
            delivered_ms,
            verdict,
            outcome,
        });
    }
    Ok(out)
}

fn build_cleanup_report(rows: &[HelperInReviewRow], cutoff_ms: i64) -> HelperCleanupReport {
    let mut outcomes: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut row_updated_ms: BTreeMap<i64, i64> = BTreeMap::new();
    for row in rows {
        outcomes
            .entry(outcome_key(&row.outcome))
            .or_default()
            .push(row.id);
        row_updated_ms.insert(row.id, row.updated_ms);
    }
    let counts = outcomes
        .iter()
        .map(|(k, ids)| (k.clone(), ids.len()))
        .collect();
    HelperCleanupReport {
        cutoff_ms,
        total_helper_in_review: rows.len(),
        outcomes,
        counts,
        row_updated_ms,
    }
}

fn apply_helper_in_review_rows(
    db: &Connection,
    rows: &[HelperInReviewRow],
    batch: &str,
    now_ms: i64,
    notify_unblocks: bool,
) -> rusqlite::Result<(usize, BTreeMap<String, Vec<i64>>)> {
    let mut changed = 0;
    let mut dismissed_by_age_by_bot: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for row in rows {
        let (new_status, new_detail, audit_reason, clear_completed, is_dismiss_by_age) =
            match &row.outcome {
                HelperInReviewOutcome::DismissAbsorbedByParent { reason } => (
                    "dismissed",
                    ABSORBED_BY_PARENT_REASON,
                    format!("{ABSORBED_BY_PARENT_REASON} ({reason})"),
                    false,
                    false,
                ),
                HelperInReviewOutcome::DismissByAge { reason, detail } => (
                    "dismissed",
                    detail.as_str(),
                    format!("dismissed by age ({reason})"),
                    false,
                    true,
                ),
                HelperInReviewOutcome::ReopenReviewToBot {
                    next_detail,
                    reason,
                    ..
                } => (
                    "in_progress",
                    next_detail.as_str(),
                    format!("reopened to owning bot ({reason})"),
                    true,
                    false,
                ),
                HelperInReviewOutcome::LeaveOpen { .. } => continue,
            };
        let inserted = db.execute(
            "INSERT OR IGNORE INTO bot_todo_status_cleanups (
                 todo_id, batch, prev_status, new_status, prev_detail,
                 prev_updated_ms, prev_completed_ms, reason, cleaned_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.id,
                batch,
                row.status,
                new_status,
                row.detail,
                row.updated_ms,
                row.completed_ms,
                audit_reason,
                now_ms
            ],
        )?;
        // Never overwrite saved old values or re-apply to a row already tracked in the audit table.
        if inserted == 0 {
            continue;
        }
        let updated = if clear_completed {
            db.execute(
                "UPDATE bot_todos
                 SET status = ?2, detail = ?3, updated_ms = ?4, completed_ms = NULL
                 WHERE id = ?1 AND status = 'in_review' AND updated_ms = ?5",
                params![row.id, new_status, new_detail, now_ms, row.updated_ms],
            )?
        } else {
            db.execute(
                "UPDATE bot_todos
                 SET status = ?2, detail = ?3, updated_ms = ?4
                 WHERE id = ?1 AND status = ?6 AND updated_ms = ?5",
                params![row.id, new_status, new_detail, now_ms, row.updated_ms, row.status],
            )?
        };
        if updated > 0 {
            changed += updated;
            if is_dismiss_by_age {
                dismissed_by_age_by_bot
                    .entry(row.bot.clone())
                    .or_default()
                    .push(row.id);
            }
            if notify_unblocks && new_status == "dismissed" {
                notify_dismissal_unblocks(db, &row.bot, row.id, row.parent_id, now_ms)?;
            }
        }
    }
    Ok((changed, dismissed_by_age_by_bot))
}

/// Sweeps `source = 'helper'` `in_review` todos older than 48 h whose parent processed the
/// helper's answer (`state = 'typed' AND outcome = 'replied'`) more than 48 h ago:
/// - `CONCERNS` / `FAIL` review results are NEVER closed; they reopen to `in_progress` for the
///   owning bot.
/// - Other eligible rows close as `dismissed` with recorded reason `"absorbed by parent"`.
///
/// Results the parent never answered within 48 h go into one passive queued Todo per bot
/// (`sweep_leftovers`); with a `CONCERNS` or `FAIL` verdict they stay `in_review`.
/// Failed helper Todos close after 7 days (`sweep_failed_helpers`), and review findings nobody worked on for a day
/// move to a Todo of the bot itself (`move_idle_review_findings`).
/// Records audit/undo metadata in `bot_todo_status_cleanups` via `INSERT OR IGNORE` so a second
/// run never overwrites saved old values.
pub(crate) fn sweep_stale_helper_in_review(
    db: &Connection,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let cutoff = now_ms.saturating_sub(STALE_HELPER_IN_REVIEW_MS);
    // Tasks from before this feature wait for the manual command (backup and id list first).
    let after_todo_id: i64 = db.query_row(
        "SELECT after_todo_id FROM bot_todo_sweep_start WHERE id = 1",
        [],
        |r| r.get(0),
    )?;
    let mut rows = classify_helper_in_review_rows(
        db,
        HelperCleanupMode::Sweep48h {
            window_cutoff_ms: cutoff,
        },
    )?;
    rows.retain(|row| row.id > after_todo_id);
    // All or nothing, also when the caller has no transaction open.
    db.execute_batch("SAVEPOINT helper_sweep")?;
    let swept = apply_helper_in_review_rows(db, &rows, SWEEP_HELPER_BATCH, now_ms, true)
        .and_then(|(changed, _)| Ok(changed + sweep_leftovers(db, rows, cutoff, now_ms)?))
        .and_then(|changed| Ok(changed + sweep_failed_helpers(db, now_ms)?))
        .and_then(|changed| Ok(changed + move_idle_review_findings(db, now_ms)?));
    if swept.is_err() {
        db.execute_batch("ROLLBACK TO helper_sweep")?;
    }
    db.execute_batch("RELEASE helper_sweep")?;
    swept
}

const SWEEP_FAILED_HELPERS_SQL: &str =
    "SELECT t.id, t.bot, t.helper_launch, t.detail, t.updated_ms, t.completed_ms, t.parent_id
     FROM bot_todos t
     WHERE t.source = 'helper' AND t.status = 'failed' AND t.updated_ms <= ?1
       AND NOT EXISTS (SELECT 1 FROM bot_todo_status_cleanups c WHERE c.todo_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM bot_todo_deps d JOIN bot_todos w ON w.id = d.todo_id
                       WHERE d.depends_on_id = t.id AND w.status NOT IN ('done', 'dismissed'))
     ORDER BY t.id";

/// Dismisses failed helper Todos that nobody changed for `FAILED_HELPER_KEEP_MS` and keeps why they failed in the
/// detail. Nothing else closes them. These stay:
/// - a failed review, because its findings are still open;
/// - one that another open Todo waits for, because dismissing it would start that Todo;
/// - one that another cleanup batch tracks, because its saved old values belong to that batch's undo.
///
/// Unlike the `in_review` sweep this also takes Todos from before `bot_todo_sweep_start`: they have no result to lose.
fn sweep_failed_helpers(db: &Connection, now_ms: i64) -> rusqlite::Result<usize> {
    let candidates = db
        .prepare_cached(SWEEP_FAILED_HELPERS_SQL)?
        .query_map([now_ms.saturating_sub(FAILED_HELPER_KEEP_MS)], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut rows = Vec::new();
    for (id, bot, launch, detail, updated_ms, completed_ms, parent_id) in candidates {
        // 0 is no launch, so only the detail counts then.
        let verdict = stored_helper_review_verdict(db, launch.unwrap_or(0), detail.as_deref())?;
        if matches!(verdict, Some(ReviewVerdict::Concerns | ReviewVerdict::Fail)) {
            continue;
        }
        let why = detail.as_deref().map(str::trim).filter(|why| !why.is_empty()).unwrap_or("no reason recorded");
        let closed = collapse_line(&format!("Failed, closed by age after 7 days: {why}"), DETAIL_MAX_CHARS);
        rows.push(HelperInReviewRow {
            id,
            bot,
            status: "failed".to_owned(),
            detail,
            updated_ms,
            completed_ms,
            parent_id,
            delivered_ms: None,
            verdict,
            outcome: HelperInReviewOutcome::DismissByAge { reason: "failed_helper", detail: closed },
        });
    }
    // Old failures are no news: they do not wake the bot.
    Ok(apply_helper_in_review_rows(db, &rows, SWEEP_FAILED_HELPER_BATCH, now_ms, false)?.0)
}

/// A helper Todo with review findings that nobody worked on for `STALE_IN_PROGRESS_MS`.
pub(super) struct IdleFindings {
    pub(super) id: i64,
    pub(super) launch: i64,
    pub(super) updated_ms: i64,
    bot: String,
    title: String,
    helper: String,
    detail: Option<String>,
    completed_ms: Option<i64>,
    review: Option<String>,
    verdict: ReviewVerdict,
}

/// A helper that has not answered its newest task, or whose chained review still runs, keeps its Todo.
pub(super) fn idle_review_findings(db: &Connection, now_ms: i64) -> rusqlite::Result<Vec<IdleFindings>> {
    let candidates = db
        .prepare_cached(
            "SELECT t.id, t.bot, t.title, t.helper_launch, coalesce(t.helper_name, '?'), t.detail, t.updated_ms, t.completed_ms,
                    (SELECT c.review_name FROM helper_review_chains c
                     WHERE c.source_launch = t.helper_launch AND c.state = 'completed'
                     ORDER BY c.created_ms DESC LIMIT 1)
             FROM bot_todos t JOIN journal j ON j.id = t.helper_launch
             WHERE t.source = 'helper' AND t.status = 'in_progress' AND t.updated_ms <= ?1
               AND NOT EXISTS (SELECT 1 FROM helper_review_chains c
                               WHERE c.source_launch = t.helper_launch AND c.state IN ('pending', 'running'))
               AND NOT EXISTS (SELECT 1 FROM bot_todo_deps d JOIN bot_todos w ON w.id = d.todo_id
                               WHERE d.depends_on_id = t.id AND w.status NOT IN ('done', 'dismissed'))
               AND EXISTS (SELECT 1 FROM helper_replies r WHERE r.reply_for = j.launch_key AND r.id > j.id
                           AND r.boundary >= coalesce((SELECT max(s.id) FROM journal s
                               WHERE s.core_id = j.core_id AND s.address = j.address AND s.created_ms = j.created_ms
                                 AND s.kind = 'task' AND s.state != 'not_sent'), j.id))
             ORDER BY t.id",
        )?
        .query_map([now_ms.saturating_sub(STALE_IN_PROGRESS_MS)], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut idle = Vec::new();
    for (id, bot, title, launch, helper, detail, updated_ms, completed_ms, review) in candidates {
        if let Some(verdict @ (ReviewVerdict::Concerns | ReviewVerdict::Fail)) =
            stored_helper_review_verdict(db, launch, detail.as_deref())?
        {
            idle.push(IdleFindings { id, launch, updated_ms, bot, title, helper, detail, completed_ms, review, verdict });
        }
    }
    Ok(idle)
}

/// Closes the helper Todos whose findings were dealt with before the work reached main (`review_merge`). `settled` has
/// the Todo, its `updated_ms` when git was asked, and the evidence; one that changed since then stays. The cleanup
/// command can undo it as `SWEEP_SHIPPED_BATCH`.
pub(super) fn close_settled_findings(
    db: &Connection,
    settled: &[(i64, i64, String)],
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let mut closed = 0;
    for idle in idle_review_findings(db, now_ms)? {
        let Some((_, _, evidence)) = settled.iter().find(|(id, seen, _)| (*id, *seen) == (idle.id, idle.updated_ms)) else {
            continue;
        };
        let why = collapse_line(&format!("Review findings settled: {evidence}"), DETAIL_MAX_CHARS);
        db.execute(
            "INSERT OR IGNORE INTO bot_todo_status_cleanups (
                 todo_id, batch, prev_status, new_status, prev_detail,
                 prev_updated_ms, prev_completed_ms, reason, cleaned_ms
             ) VALUES (?1, ?2, 'in_progress', 'dismissed', ?3, ?4, ?5, ?6, ?7)",
            params![idle.id, SWEEP_SHIPPED_BATCH, idle.detail, idle.updated_ms, idle.completed_ms, why, now_ms],
        )?;
        closed += db.execute(
            "UPDATE bot_todos SET status = 'dismissed', detail = ?2, updated_ms = ?3 WHERE id = ?1",
            params![idle.id, why, now_ms],
        )?;
    }
    Ok(closed)
}

/// Gives the owning bot a Todo of its own for review findings that nobody worked on for `STALE_IN_PROGRESS_MS`, and
/// closes the helper Todo in favour of it. A review with `CONCERNS` or `FAIL` opens the helper Todo again, but wakes
/// skip helper Todos, so nothing would remind the bot of it. Findings that shipped already are closed before this
/// (`review_merge::close_settled`).
fn move_idle_review_findings(db: &Connection, now_ms: i64) -> rusqlite::Result<usize> {
    let mut moved = 0;
    for idle in idle_review_findings(db, now_ms)? {
        let IdleFindings { id, updated_ms, bot, title, helper, detail, completed_ms, review, verdict, .. } = idle;
        let findings = reopen_detail_for_verdict(verdict, detail.as_deref());
        let item = PlanItem {
            title: collapse_line(&format!("Settle the review findings: {title}"), TITLE_MAX_CHARS),
            detail: Some(collapse_line(
                &format!(
                    "From helper {helper} (#todo-{id}). Read them with `swarmhub-herdr helper read {}`; fix and verify, or dismiss with the reason. {findings}",
                    review.as_deref().unwrap_or(&helper)
                ),
                DETAIL_MAX_CHARS,
            )),
            ..PlanItem::default()
        };
        // A bot that was removed gets no Todo, and the helper Todo stays as it is.
        let Ok(added) = create_one(db, &bot, item, "bot", now_ms, None)? else {
            continue;
        };
        // An earlier cleanup may track this row already. Its saved old values stay.
        db.execute(
            "INSERT OR IGNORE INTO bot_todo_status_cleanups (
                 todo_id, batch, prev_status, new_status, prev_detail,
                 prev_updated_ms, prev_completed_ms, reason, cleaned_ms
             ) VALUES (?1, ?2, 'in_progress', 'dismissed', ?3, ?4, ?5, ?6, ?7)",
            params![id, SWEEP_FINDINGS_BATCH, detail, updated_ms, completed_ms, format!("moved to #todo-{}", added.id), now_ms],
        )?;
        moved += db.execute(
            "UPDATE bot_todos SET status = 'dismissed', detail = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id, format!("Review findings moved to #todo-{}", added.id), now_ms],
        )?;
    }
    Ok(moved)
}

/// Dry-run classification for the standalone one-time cleanup command (read-only).
pub(crate) fn cleanup_helper_in_review_dry_run(
    db: &Connection,
    cutoff_ms: i64,
    now_ms: i64,
) -> rusqlite::Result<HelperCleanupReport> {
    let rows = classify_helper_in_review_rows(
        db,
        HelperCleanupMode::OneTime {
            concerns_cutoff_ms: cutoff_ms,
            run_ms: now_ms,
        },
    )?;
    Ok(build_cleanup_report(&rows, cutoff_ms))
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct HelperCleanupApplyResult {
    pub batch: String,
    pub applied_ms: i64,
    pub cutoff_ms: i64,
    pub backup_path: String,
    pub ids_path: String,
    pub changed: usize,
    pub added_todos: Vec<CleanupAddedTodo>,
    pub skipped_ids: Vec<i64>,
    pub report: HelperCleanupReport,
}

/// Applies the one-time helper `in_review` cleanup:
/// 1. Creates a full SQLite backup via `VACUUM INTO` BEFORE modifying any rows.
/// 2. Ensures cleanup audit tables exist and applies transitions in a transaction using
///    `INSERT OR IGNORE` so a second run never overwrites saved old values.
/// 3. For each bot with rows dismissed by age (`dismiss_by_age:review_concerns`), inserts at most
///    ONE passive queued rollup todo tracked in `bot_todo_cleanup_added` (never wakes the bot).
/// 4. Writes the affected ID list per outcome (no message texts) to `ids_out_path`.
pub(crate) fn cleanup_helper_in_review_apply(
    db_path: &std::path::Path,
    backup_path: &std::path::Path,
    ids_out_path: &std::path::Path,
    batch: &str,
    cutoff_ms: Option<i64>,
    expect_path: Option<&std::path::Path>,
    now_ms: i64,
) -> Result<HelperCleanupApplyResult, Box<dyn std::error::Error>> {
    if batch == SWEEP_HELPER_BATCH {
        return Err(format!("Batch name {SWEEP_HELPER_BATCH:?} is reserved for the 48h sweep.").into());
    }
    let expect: Option<HelperCleanupExpect> = match expect_path {
        Some(path) => {
            let raw = std::fs::read_to_string(path)?;
            Some(serde_json::from_str(&raw)?)
        }
        None => None,
    };
    let effective_cutoff_ms = match (cutoff_ms, &expect) {
        (Some(c), Some(exp)) if c != exp.cutoff_ms => {
            return Err(format!(
                "--cutoff-ms ({c}) does not match --expect-file cutoff_ms ({}).",
                exp.cutoff_ms
            )
            .into());
        }
        (Some(c), _) => c,
        (None, Some(exp)) => exp.cutoff_ms,
        (None, None) => now_ms.saturating_sub(CLEANUP_CONCERNS_CUTOFF_MS),
    };

    if let Some(parent) = backup_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = ids_out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    if backup_path.exists() {
        return Err(format!(
            "Refusing to overwrite existing backup file: {}",
            backup_path.display()
        )
        .into());
    }

    let db = Connection::open(db_path)?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    // Step 1: backup FIRST before any write.
    let backup_str = backup_path
        .to_str()
        .ok_or("Backup path must be valid UTF-8.")?;
    db.execute("VACUUM INTO ?1", [backup_str])?;
    if !backup_path.exists() || std::fs::metadata(backup_path)?.len() == 0 {
        return Err("Database backup failed to produce a non-empty file.".into());
    }

    // Step 2: ensure audit tables exist and apply inside an immediate transaction.
    db.execute_batch(include_str!("../migrate-helper-in-review-cleanup.sql"))?;
    let tx = rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
    let classified = classify_helper_in_review_rows(
        &tx,
        HelperCleanupMode::OneTime {
            concerns_cutoff_ms: effective_cutoff_ms,
            run_ms: now_ms,
        },
    )?;

    let mut skipped_ids = Vec::new();
    let rows = if let Some(exp) = &expect {
        let mut kept = Vec::with_capacity(classified.len());
        let mut kept_actionable_ids = HashSet::new();
        for row in classified {
            if matches!(row.outcome, HelperInReviewOutcome::LeaveOpen { .. }) {
                kept.push(row);
                continue;
            }
            if exp.row_updated_ms.get(&row.id) == Some(&row.updated_ms) {
                kept_actionable_ids.insert(row.id);
                kept.push(row);
            } else {
                skipped_ids.push(row.id);
            }
        }
        for (key, ids) in &exp.outcomes {
            if key.starts_with("leave_open:") {
                continue;
            }
            for &id in ids {
                if !kept_actionable_ids.contains(&id) {
                    skipped_ids.push(id);
                }
            }
        }
        skipped_ids.sort_unstable();
        skipped_ids.dedup();
        kept
    } else {
        classified
    };

    let report = build_cleanup_report(&rows, effective_cutoff_ms);
    let (changed, dismissed_by_age_by_bot) =
        apply_helper_in_review_rows(&tx, &rows, batch, now_ms, false)?;

    let mut added_todos = Vec::new();
    for (bot, mut ids) in dismissed_by_age_by_bot {
        ids.sort_unstable();
        let already_added: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_todo_cleanup_added WHERE batch = ?1 AND bot = ?2)",
            params![batch, bot],
            |r| r.get(0),
        )?;
        if already_added {
            continue;
        }
        let title = rollup_todo_title(ids.len());
        let detail = format_rollup_todo_detail(&ids, ids_out_path);
        let (todo_id, _) =
            add_passive_todo(&tx, &bot, &title, &detail, now_ms, |_| batch.to_owned())?;
        added_todos.push(CleanupAddedTodo {
            bot,
            todo_id,
            title,
            count: ids.len(),
            dismissed_ids: ids,
        });
    }
    tx.commit()?;

    // Step 3: write affected ID list per outcome (counts + IDs only, never message texts).
    let result = HelperCleanupApplyResult {
        batch: batch.to_owned(),
        applied_ms: now_ms,
        cutoff_ms: effective_cutoff_ms,
        backup_path: backup_path.display().to_string(),
        ids_path: ids_out_path.display().to_string(),
        changed,
        added_todos,
        skipped_ids,
        report,
    };
    let json = serde_json::to_string_pretty(&result)?;
    std::fs::write(ids_out_path, json)?;
    Ok(result)
}

/// Undoes a cleanup or sweep batch by restoring `status`, `detail`, `updated_ms`, and
/// `completed_ms` from `bot_todo_status_cleanups`, then removing those restored audit rows,
/// and removing any added rollup todos from `bot_todo_cleanup_added` only if nobody touched them.
/// A task that changed after the cleanup keeps its newer state and its audit row.
pub(crate) fn cleanup_helper_in_review_undo(
    db: &Connection,
    batch: &str,
) -> rusqlite::Result<HelperCleanupUndoResult> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    const UNCHANGED: &str = "SELECT c.todo_id FROM bot_todo_status_cleanups c
         JOIN bot_todos t ON t.id = c.todo_id
         WHERE c.batch = ?1 AND t.status = c.new_status AND t.updated_ms = c.cleaned_ms";
    let ids = tx
        .prepare(UNCHANGED)?
        .query_map([batch], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut restored = 0;
    for id in ids {
        restored += tx.execute(
            "UPDATE bot_todos
             SET status = (SELECT prev_status FROM bot_todo_status_cleanups WHERE todo_id = bot_todos.id AND batch = ?1),
                 detail = (SELECT prev_detail FROM bot_todo_status_cleanups WHERE todo_id = bot_todos.id AND batch = ?1),
                 updated_ms = (SELECT prev_updated_ms FROM bot_todo_status_cleanups WHERE todo_id = bot_todos.id AND batch = ?1),
                 completed_ms = (SELECT prev_completed_ms FROM bot_todo_status_cleanups WHERE todo_id = bot_todos.id AND batch = ?1)
             WHERE id = ?2",
            params![batch, id],
        )?;
        tx.execute(
            "DELETE FROM bot_todo_status_cleanups WHERE batch = ?1 AND todo_id = ?2",
            params![batch, id],
        )?;
    }

    let has_added_table: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'bot_todo_cleanup_added')",
        [],
        |r| r.get(0),
    )?;
    let mut removed_added = 0;
    let mut kept_added = 0;
    if has_added_table {
        let total_added: usize = tx.query_row(
            "SELECT count(*) FROM bot_todo_cleanup_added WHERE batch = ?1",
            [batch],
            |r| r.get(0),
        )?;
        let untouched_added: Vec<i64> = tx
            .prepare(&format!(
                "SELECT a.todo_id FROM bot_todo_cleanup_added a
                 JOIN bot_todos t ON t.id = a.todo_id
                 WHERE a.batch = ?1 AND {ADDED_TODO_UNTOUCHED}"
            ))?
            .query_map([batch], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in untouched_added {
            removed_added += tx.execute("DELETE FROM bot_todos WHERE id = ?1", [id])?;
            tx.execute(
                "DELETE FROM bot_todo_cleanup_added WHERE batch = ?1 AND todo_id = ?2",
                params![batch, id],
            )?;
        }
        kept_added = total_added.saturating_sub(removed_added);
    }
    tx.commit()?;
    Ok(HelperCleanupUndoResult {
        restored,
        removed_added,
        kept_added,
    })
}

/// Opens the Todos of a cleanup batch again that the cleanup had returned to their bots and an old
/// helper answer then put back to "Awaiting review". A Todo that anything else touched, or whose
/// helper answered since, stays as it is.
pub(crate) fn cleanup_helper_restore_reopened(
    db: &Connection,
    batch: &str,
    now_ms: i64,
) -> rusqlite::Result<Vec<i64>> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let rows = tx
        .prepare(
            "SELECT t.id, t.helper_launch, c.prev_detail
             FROM bot_todo_status_cleanups c JOIN bot_todos t ON t.id = c.todo_id
             WHERE c.batch = ?1 AND c.new_status = 'in_progress'
               AND t.source = 'helper' AND t.helper_launch IS NOT NULL
               AND t.status = 'in_review' AND t.detail = ?2 AND t.updated_ms > c.cleaned_ms
               AND NOT EXISTS (
                   SELECT 1 FROM journal j JOIN helper_replies r ON r.reply_for = j.launch_key
                   WHERE j.id = t.helper_launch AND r.at_ms > c.cleaned_ms
               )
             ORDER BY t.id",
        )?
        .query_map(params![batch, REVIEW_AWAITING_DETAIL], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut restored = Vec::new();
    for (id, launch, prev_detail) in rows {
        let Some(verdict @ (ReviewVerdict::Concerns | ReviewVerdict::Fail)) =
            stored_helper_review_verdict(&tx, launch, prev_detail.as_deref())?
        else {
            continue;
        };
        let detail = reopen_detail_for_verdict(verdict, prev_detail.as_deref());
        tx.execute(
            "UPDATE bot_todos SET status = 'in_progress', detail = ?2, updated_ms = ?3, completed_ms = NULL
             WHERE id = ?1",
            params![id, detail, now_ms],
        )?;
        // Keep the batch's undo valid for this row.
        tx.execute(
            "UPDATE bot_todo_status_cleanups SET cleaned_ms = ?3 WHERE todo_id = ?1 AND batch = ?2",
            params![id, batch, now_ms],
        )?;
        restored.push(id);
    }
    tx.commit()?;
    Ok(restored)
}

/// Reasons of `LeaveOpen` that mean the owning bot never answered a finished helper.
const LEFTOVER_REASONS: [&str; 3] = [
    "parent_never_replied",
    "no_active_followup_or_cancelled",
    "delivery_failed_or_dropped",
];
/// Every Todo the sweep collects into is its own batch (`PREFIX` + Todo id), so each can be undone.
const SWEEP_LEFTOVER_BATCH_PREFIX: &str = "sweep_48h_leftovers:";
const LEFTOVER_NAMES_MAX: usize = 30;
const LEFTOVER_DEFAULT_HOURS: u32 = 24;
/// A Todo in `bot_todo_cleanup_added` (`a`) that nobody has changed, linked or started (`t`).
const ADDED_TODO_UNTOUCHED: &str = "t.status = 'queued'
     AND t.updated_ms = a.created_ms
     AND t.title = a.title
     AND coalesce(t.detail, '') = coalesce(a.detail, '')
     AND t.eta IS NULL
     AND t.parent_id IS NULL
     AND NOT EXISTS (SELECT 1 FROM bot_todo_deps d WHERE d.todo_id = t.id OR d.depends_on_id = t.id)
     AND NOT EXISTS (SELECT 1 FROM bot_todos c WHERE c.parent_id = t.id)";

/// Adds a queued Todo that never starts work by itself: every wake and mission query skips a queued
/// row whose `updated_ms` still equals `created_ms` in `bot_todo_cleanup_added`.
fn add_passive_todo(
    db: &Connection,
    bot: &str,
    title: &str,
    detail: &str,
    now_ms: i64,
    batch: impl FnOnce(i64) -> String,
) -> rusqlite::Result<(i64, String)> {
    let order = next_order(db, bot, None, None, None)?;
    let todo_id: i64 = db.query_row(
        "INSERT INTO bot_todos (bot, title, status, source, detail, created_ms, updated_ms, sort_order)
         VALUES (?1, ?2, 'queued', 'bot', ?3, ?4, ?4, ?5)
         RETURNING id",
        params![bot, title, detail, now_ms, order],
        |r| r.get(0),
    )?;
    let batch = batch(todo_id);
    db.execute(
        "INSERT INTO bot_todo_cleanup_added (todo_id, batch, bot, title, detail, created_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![todo_id, batch, bot, title, detail, now_ms],
    )?;
    Ok((todo_id, batch))
}

fn leftover_title(count: usize) -> String {
    format!(
        "Check {count} leftover helper result{}: finish or reopen what still matters, dismiss the rest with a reason",
        if count == 1 { "" } else { "s" }
    )
}

/// Leftover rows whose Todo and last delivery are both at least as old as `cutoff_ms`, and the ids
/// of those that must stay as they are, by reason.
fn select_leftovers(
    db: &Connection,
    rows: Vec<HelperInReviewRow>,
    cutoff_ms: i64,
) -> rusqlite::Result<(Vec<HelperInReviewRow>, BTreeMap<&'static str, Vec<i64>>)> {
    let mut kept = Vec::new();
    let mut left: BTreeMap<&'static str, Vec<i64>> = BTreeMap::new();
    for row in rows {
        let HelperInReviewOutcome::LeaveOpen { reason } = row.outcome else {
            continue;
        };
        if !LEFTOVER_REASONS.contains(&reason)
            || row.updated_ms > cutoff_ms
            || row.delivered_ms.is_some_and(|at| at > cutoff_ms)
        {
            continue;
        }
        let (tracked, awaited, bot_present): (bool, bool, bool) = db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM bot_todo_status_cleanups WHERE todo_id = ?1),
                        EXISTS(SELECT 1 FROM bot_todo_deps d JOIN bot_todos t ON t.id = d.todo_id
                               WHERE d.depends_on_id = ?1 AND t.status NOT IN ('done', 'dismissed')),
                        EXISTS(SELECT 1 FROM bots WHERE id = ?2 AND removed_ms IS NULL)",
            )?
            .query_row(params![row.id, row.bot], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let stays = if tracked {
            // Never overwrite the old values another batch saved for its own undo.
            Some("tracked_by_another_batch")
        } else if awaited {
            // Dismissing it would start the Todo that waits for it.
            Some("another_todo_waits_for_it")
        } else if !bot_present {
            Some("bot_removed")
        } else {
            None
        };
        match stays {
            Some(why) => left.entry(why).or_default().push(row.id),
            None => kept.push(row),
        }
    }
    Ok((kept, left))
}

/// Dismisses `rows` in favour of `todo_id` and saves their old values under `batch`. Callers hold a
/// transaction or savepoint and got the rows from `select_leftovers` inside it.
fn dismiss_leftovers<'a>(
    db: &Connection,
    rows: impl IntoIterator<Item = &'a HelperInReviewRow>,
    batch: &str,
    todo_id: i64,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let detail = format!("Leftover, moved to #todo-{todo_id}, result not verified");
    for row in rows {
        db.execute(
            "INSERT INTO bot_todo_status_cleanups (
                 todo_id, batch, prev_status, new_status, prev_detail,
                 prev_updated_ms, prev_completed_ms, reason, cleaned_ms
             ) VALUES (?1, ?2, ?3, 'dismissed', ?4, ?5, ?6, ?7, ?8)",
            params![
                row.id,
                batch,
                row.status,
                row.detail,
                row.updated_ms,
                row.completed_ms,
                outcome_key(&row.outcome),
                now_ms
            ],
        )?;
        let changed = db.execute(
            "UPDATE bot_todos SET status = 'dismissed', detail = ?2, updated_ms = ?3
             WHERE id = ?1 AND status = 'in_review' AND updated_ms = ?4",
            params![row.id, detail, now_ms, row.updated_ms],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::StatementChangedRows(changed));
        }
    }
    Ok(())
}

/// Names as many helpers as fit, `LEFTOVER_NAMES_MAX` at most, and counts the rest.
fn sweep_leftover_detail(names: &[String], total: usize) -> String {
    let mut detail = String::new();
    for shown in 1..=names.len().min(LEFTOVER_NAMES_MAX) {
        let rest = total - shown;
        let more = if rest == 0 { String::new() } else { format!(", +{rest} more") };
        let next = format!(
            "Security, payments and production first. Read a result with `swarmhub-herdr helper read NAME`: {}{more}",
            names[..shown].join(", ")
        );
        if next.chars().count() > DETAIL_MAX_CHARS {
            break;
        }
        detail = next;
    }
    detail
}

/// Collects unanswered helper results into one passive queued Todo per bot, adding to the bot's
/// earlier one while nobody has touched it.
fn sweep_leftovers(
    db: &Connection,
    rows: Vec<HelperInReviewRow>,
    cutoff_ms: i64,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let (rows, _) = select_leftovers(db, rows, cutoff_ms)?;
    let mut by_bot: BTreeMap<&str, Vec<&HelperInReviewRow>> = BTreeMap::new();
    for row in &rows {
        // Review findings are never closed here.
        if !matches!(row.verdict, Some(ReviewVerdict::Concerns | ReviewVerdict::Fail)) {
            by_bot.entry(&row.bot).or_default().push(row);
        }
    }
    let mut moved = 0;
    for (bot, rows) in by_bot {
        let earlier: Option<(i64, String)> = db
            .prepare_cached(&format!(
                "SELECT a.todo_id, a.batch FROM bot_todo_cleanup_added a
                 JOIN bot_todos t ON t.id = a.todo_id
                 WHERE a.bot = ?1 AND substr(a.batch, 1, length(?2)) = ?2 AND {ADDED_TODO_UNTOUCHED}
                 ORDER BY a.todo_id DESC LIMIT 1"
            ))?
            .query_row([bot, SWEEP_LEFTOVER_BATCH_PREFIX], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (todo_id, batch) = match earlier {
            Some(found) => found,
            None => add_passive_todo(db, bot, &leftover_title(rows.len()), "", now_ms, |id| {
                format!("{SWEEP_LEFTOVER_BATCH_PREFIX}{id}")
            })?,
        };
        dismiss_leftovers(db, rows.iter().copied(), &batch, todo_id, now_ms)?;
        moved += rows.len();

        const STILL_MOVED: &str = "FROM bot_todo_status_cleanups c JOIN bot_todos t ON t.id = c.todo_id
             WHERE c.batch = ?1 AND t.status = c.new_status AND t.updated_ms = c.cleaned_ms";
        let total: usize =
            db.query_row(&format!("SELECT count(*) {STILL_MOVED}"), [&batch], |r| r.get(0))?;
        // `helper read` answers with the bot's newest helper of a name, so mark an older namesake.
        let names = db
            .prepare_cached(&format!(
                "SELECT t.id, coalesce(t.helper_name, '?'), EXISTS(
                     SELECT 1 FROM helpers h JOIN journal p ON p.launch_key = h.parent_key
                     JOIN bots b ON b.agent_name = p.agent
                     WHERE b.id = t.bot AND h.name = t.helper_name AND h.launch > t.helper_launch)
                 {STILL_MOVED} ORDER BY t.id LIMIT ?2"
            ))?
            .query_map(params![batch, LEFTOVER_NAMES_MAX as i64], |r| {
                let (id, name, reused): (i64, String, bool) = (r.get(0)?, r.get(1)?, r.get(2)?);
                Ok(if reused { format!("{name} (older one, #todo-{id})") } else { name })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let (title, detail) = (leftover_title(total), sweep_leftover_detail(&names, total));
        // The timestamps stay: a newer `updated_ms` would read as the bot's own progress.
        for sql in [
            "UPDATE bot_todos SET title = ?2, detail = ?3 WHERE id = ?1",
            "UPDATE bot_todo_cleanup_added SET title = ?2, detail = ?3 WHERE todo_id = ?1",
        ] {
            db.execute(sql, params![todo_id, title, detail])?;
        }
    }
    Ok(moved)
}

/// A leftover row with everything its file entry shows. Equality tells whether it changed meanwhile.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Leftover {
    row: HelperInReviewRow,
    bot_name: String,
    helper: String,
    task: String,
    /// The last stored answer: its source, text and time.
    answer: Option<(Option<String>, String, i64)>,
}

type LeftoverPlan = (BTreeMap<String, Vec<Leftover>>, BTreeMap<&'static str, Vec<i64>>);

fn plan_leftovers(db: &Connection, cutoff_ms: i64, now_ms: i64) -> rusqlite::Result<LeftoverPlan> {
    let rows = classify_helper_in_review_rows(
        db,
        HelperCleanupMode::OneTime { concerns_cutoff_ms: cutoff_ms, run_ms: now_ms },
    )?;
    let (rows, left) = select_leftovers(db, rows, cutoff_ms)?;
    let mut by_bot: BTreeMap<String, Vec<Leftover>> = BTreeMap::new();
    for row in rows {
        let (bot_name, helper, task, key): (String, String, String, Option<String>) = db
            .prepare_cached(
                "SELECT b.name, coalesce(t.helper_name, '?'), coalesce(j.text, t.title), j.launch_key
                 FROM bot_todos t JOIN bots b ON b.id = t.bot
                 LEFT JOIN journal j ON j.id = t.helper_launch WHERE t.id = ?1",
            )?
            .query_row([row.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        let answer = db
            .prepare_cached(
                "SELECT detail, text, at_ms FROM helper_replies WHERE reply_for = ?1
                 ORDER BY boundary DESC, captured_ns DESC, id DESC LIMIT 1",
            )?
            .query_row([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        by_bot
            .entry(row.bot.clone())
            .or_default()
            .push(Leftover { row, bot_name, helper, task, answer });
    }
    Ok((by_bot, left))
}

/// A code block whose fence is longer than any run of backticks in `text`.
fn fenced(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}text\n{}\n{fence}\n", text.trim_end())
}

fn leftover_file_text(rows: &[Leftover]) -> String {
    let mut text = format!(
        "# Leftover helper results: {}\n\n{} not verified by anyone. Look at security, payments and production first.\n",
        rows.first().map_or("", |r| r.bot_name.as_str()),
        if rows.len() == 1 { "1 result,".into() } else { format!("{} results,", rows.len()) },
    );
    for Leftover { row, helper, task, answer, .. } in rows {
        text.push_str(&format!(
            "\n## #todo-{}: {helper}\n\nWaiting since: {}\n",
            row.id,
            format_utc_date(row.updated_ms)
        ));
        if let Some(verdict) = row.verdict {
            text.push_str(&format!("Review verdict: {verdict:?}\n"));
        }
        if let Some(note) = row.detail.as_deref().filter(|d| !matches!(*d, "" | REVIEW_AWAITING_DETAIL)) {
            text.push_str(&format!("Note on the Todo: {note}\n"));
        }
        text.push_str(&format!("\nTask:\n\n{}\n", fenced(task)));
        match answer {
            None => text.push_str("No answer is stored for this helper.\n"),
            Some((source, answer, at_ms)) => {
                let partial = matches!(
                    source.as_deref(),
                    Some(crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
                );
                text.push_str(&format!(
                    "{} ({}):\n\n{}",
                    if partial {
                        "No final answer is stored; the helper ended first. Its last output"
                    } else {
                        "Last stored answer"
                    },
                    format_utc_date(*at_ms),
                    fenced(answer)
                ));
            }
        }
    }
    text
}

/// One file per bot. Different names can give the same safe name, so later ones get a number.
fn leftover_paths(
    dir: &std::path::Path,
    plan: &BTreeMap<String, Vec<Leftover>>,
) -> Result<BTreeMap<String, std::path::PathBuf>, String> {
    let mut used = HashSet::new();
    let mut paths = BTreeMap::new();
    for (bot, rows) in plan {
        let name = rows.first().map_or("", |r| r.bot_name.as_str());
        let safe: String = name
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-")
            .chars()
            .take(60)
            .collect();
        let safe = if safe.is_empty() { "bot".to_owned() } else { safe };
        let mut unique = safe.clone();
        let mut number = 2;
        while !used.insert(unique.to_ascii_lowercase()) {
            unique = format!("{safe}-{number}");
            number += 1;
        }
        let path = dir.join(format!("leftover-helper-results-{unique}.md"));
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(format!("{} exists already. Choose another --files-dir.", path.display()));
        }
        if leftover_file_detail(&path).chars().count() > DETAIL_MAX_CHARS {
            return Err("The --files-dir path is too long to name in a Todo.".into());
        }
        paths.insert(bot.clone(), path);
    }
    Ok(paths)
}

fn leftover_file_detail(path: &std::path::Path) -> String {
    format!("Results are in {}. Security, payments and production first.", path.display())
}

fn create_private(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// Files this run made; dropped before `keep`, they are removed again.
#[derive(Default)]
struct MadeFiles {
    files: Vec<std::path::PathBuf>,
    dir: Option<std::path::PathBuf>,
    keep: bool,
}

impl MadeFiles {
    fn write(&mut self, path: &std::path::Path, text: &str) -> std::io::Result<()> {
        use std::io::Write;
        let mut file = create_private(path)?;
        self.files.push(path.to_owned());
        file.write_all(text.as_bytes())?;
        file.sync_all()
    }

    fn remove(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        std::fs::remove_file(path)?;
        self.files.retain(|made| made != path);
        Ok(())
    }
}

impl Drop for MadeFiles {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        for path in &self.files {
            let _ = std::fs::remove_file(path);
        }
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn batch_exists(db: &Connection, batch: &str) -> rusqlite::Result<bool> {
    for table in ["bot_todo_status_cleanups", "bot_todo_cleanup_added"] {
        let found: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |r| r.get(0),
        )?;
        if found
            && db.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE batch = ?1)"),
                [batch],
                |r| r.get(0),
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn check_new_batch(db: &Connection, batch: &str) -> Result<(), Box<dyn std::error::Error>> {
    if batch.trim().is_empty()
        || batch == SWEEP_HELPER_BATCH
        || batch == CLEANUP_HELPER_BATCH
        || batch.starts_with(SWEEP_LEFTOVER_BATCH_PREFIX)
    {
        return Err(format!("Batch name {batch:?} is reserved. Choose another --batch.").into());
    }
    if batch_exists(db, batch)? {
        return Err(format!("Batch {batch:?} exists already. Choose another --batch.").into());
    }
    Ok(())
}

pub(crate) struct MoveLeftovers<'a> {
    pub db_path: &'a std::path::Path,
    pub files_dir: &'a std::path::Path,
    pub backup_path: &'a std::path::Path,
    pub batch: &'a str,
    pub older_than_hours: u32,
    pub dry_run: bool,
    pub now_ms: i64,
}

/// Counts and ids only: this is what the command prints.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct MovedForBot {
    pub bot: String,
    /// Missing in a dry run.
    pub todo_id: Option<i64>,
    pub count: usize,
    pub ids: Vec<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct MoveLeftoversResult {
    pub batch: String,
    pub dry_run: bool,
    /// Missing when nothing was written.
    pub backup_path: Option<String>,
    pub moved: usize,
    pub bots: Vec<MovedForBot>,
    pub changed_meanwhile_ids: Vec<i64>,
    pub left_ids: BTreeMap<&'static str, Vec<i64>>,
}

/// One-time move of helper results no bot ever answered: backup, one file per bot, then one
/// immediate transaction that adds a passive Todo per bot and dismisses the rows. Wakes nobody.
pub(crate) fn move_leftovers(run: &MoveLeftovers<'_>) -> Result<MoveLeftoversResult, Box<dyn std::error::Error>> {
    move_leftovers_with(run, |_| Ok(()))
}

/// `after_files` runs between the files and the transaction, so tests can change or break things.
fn move_leftovers_with(
    run: &MoveLeftovers<'_>,
    after_files: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> Result<MoveLeftoversResult, Box<dyn std::error::Error>> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let flags = if run.dry_run {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let db = Connection::open_with_flags(run.db_path, flags)?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    check_new_batch(&db, run.batch)?;

    let cutoff_ms = run.now_ms.saturating_sub(i64::from(run.older_than_hours) * 60 * 60 * 1_000);
    let (plan, left_ids) = plan_leftovers(&db, cutoff_ms, run.now_ms)?;
    let dir = std::path::absolute(run.files_dir)?;
    if dir.to_str().is_none() {
        return Err("--files-dir must be valid UTF-8.".into());
    }
    let paths = leftover_paths(&dir, &plan)?;
    let dir_exists = dir.exists();
    if dir_exists {
        let meta = std::fs::metadata(&dir)?;
        if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{} must be a folder only its owner can open (0700). Name a new folder.",
                dir.display()
            )
            .into());
        }
    }
    let mut result = MoveLeftoversResult {
        batch: run.batch.to_owned(),
        dry_run: run.dry_run,
        left_ids,
        ..Default::default()
    };
    if run.dry_run || plan.is_empty() {
        for (bot, rows) in plan {
            let ids: Vec<i64> = rows.iter().map(|r| r.row.id).collect();
            result.moved += ids.len();
            result.bots.push(MovedForBot { bot, todo_id: None, count: ids.len(), ids });
        }
        return Ok(result);
    }

    let backup_str = run.backup_path.to_str().ok_or("Backup path must be valid UTF-8.")?;
    if let Some(parent) = run.backup_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    // VACUUM INTO fills an empty file, so the backup is private from its first byte.
    create_private(run.backup_path)
        .map_err(|e| format!("Cannot create backup file {}: {e}", run.backup_path.display()))?;
    if let Err(error) = db.execute("VACUUM INTO ?1", [backup_str]) {
        let _ = std::fs::remove_file(run.backup_path);
        return Err(error.into());
    }
    if std::fs::metadata(run.backup_path)?.len() == 0 {
        return Err("Database backup failed to produce a non-empty file.".into());
    }
    result.backup_path = Some(run.backup_path.display().to_string());

    let mut made = MadeFiles::default();
    if !dir_exists {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        made.dir = Some(dir);
    }
    for (bot, rows) in &plan {
        made.write(&paths[bot], &leftover_file_text(rows))?;
    }
    after_files(&db)?;

    db.execute_batch(include_str!("../migrate-helper-in-review-cleanup.sql"))?;
    let tx = rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
    check_new_batch(&tx, run.batch)?;
    let (mut current, _) = plan_leftovers(&tx, cutoff_ms, run.now_ms)?;
    for (bot, planned) in plan {
        let current = current.remove(&bot).unwrap_or_default();
        let (rows, changed): (Vec<_>, Vec<_>) =
            planned.into_iter().partition(|row| current.contains(row));
        let path = &paths[&bot];
        if !changed.is_empty() {
            result.changed_meanwhile_ids.extend(changed.iter().map(|r| r.row.id));
            // The file must list exactly what is moved.
            made.remove(path)?;
            if rows.is_empty() {
                continue;
            }
            made.write(path, &leftover_file_text(&rows))?;
        }
        let (todo_id, _) = add_passive_todo(
            &tx,
            &bot,
            &leftover_title(rows.len()),
            &leftover_file_detail(path),
            run.now_ms,
            |_| run.batch.to_owned(),
        )?;
        dismiss_leftovers(&tx, rows.iter().map(|r| &r.row), run.batch, todo_id, run.now_ms)?;
        let ids: Vec<i64> = rows.iter().map(|r| r.row.id).collect();
        result.moved += ids.len();
        result.bots.push(MovedForBot { bot, todo_id: Some(todo_id), count: ids.len(), ids });
    }
    tx.commit()?;
    made.keep = result.moved > 0;
    Ok(result)
}

/// Standalone CLI command: `swarmhub-herdr cleanup-helper-todos --dry-run | --apply | --undo | --restore-reopened | --move-leftovers`.
/// Never runs automatically on server startup or inside migrations.
pub(crate) fn cleanup_cli() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    println!("{}", cleanup_run(&args)?);
    Ok(())
}

/// Runs the command and returns what it prints.
fn cleanup_run(args: &[String]) -> Result<String, Box<dyn std::error::Error>> {
    const USAGE: &str = "Usage:\n  swarmhub-herdr cleanup-helper-todos --dry-run [--db PATH] [--cutoff-ms N]\n  swarmhub-herdr cleanup-helper-todos --apply [--db PATH] [--cutoff-ms N] [--expect-file PATH] [--backup PATH] [--ids-out PATH] [--batch NAME]\n  swarmhub-herdr cleanup-helper-todos --undo [--db PATH] [--batch NAME]\n  swarmhub-herdr cleanup-helper-todos --restore-reopened [--db PATH] [--batch NAME]\n  swarmhub-herdr cleanup-helper-todos --move-leftovers --batch NAME --files-dir DIR [--db PATH] [--backup PATH] [--older-than-hours N] [--dry-run]";
    let mut mode: Option<&str> = None;
    let mut db_path: Option<std::path::PathBuf> = None;
    let mut backup_path: Option<std::path::PathBuf> = None;
    let mut ids_out_path: Option<std::path::PathBuf> = None;
    let mut expect_path: Option<std::path::PathBuf> = None;
    let mut cutoff_ms: Option<i64> = None;
    let mut batch: Option<String> = None;
    let mut move_mode = false;
    let mut files_dir: Option<std::path::PathBuf> = None;
    let mut older_than_hours: Option<u32> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => mode = Some("dry-run"),
            "--apply" => mode = Some("apply"),
            "--undo" => mode = Some("undo"),
            "--restore-reopened" => mode = Some("restore-reopened"),
            "--move-leftovers" => move_mode = true,
            "--files-dir" => {
                i += 1;
                files_dir = Some(std::path::PathBuf::from(
                    args.get(i).ok_or("--files-dir requires a path")?,
                ));
            }
            "--older-than-hours" => {
                i += 1;
                let raw = args.get(i).ok_or("--older-than-hours requires a number")?;
                older_than_hours = Some(
                    raw.parse()
                        .map_err(|_| format!("Invalid --older-than-hours value: {raw}"))?,
                );
            }
            "--db" => {
                i += 1;
                db_path = Some(std::path::PathBuf::from(
                    args.get(i).ok_or("--db requires a path")?,
                ));
            }
            "--cutoff-ms" => {
                i += 1;
                let raw = args.get(i).ok_or("--cutoff-ms requires an integer")?;
                cutoff_ms = Some(
                    raw.parse::<i64>()
                        .map_err(|_| format!("Invalid --cutoff-ms value: {raw}"))?,
                );
            }
            "--expect-file" => {
                i += 1;
                expect_path = Some(std::path::PathBuf::from(
                    args.get(i).ok_or("--expect-file requires a path")?,
                ));
            }
            "--backup" => {
                i += 1;
                backup_path = Some(std::path::PathBuf::from(
                    args.get(i).ok_or("--backup requires a path")?,
                ));
            }
            "--ids-out" => {
                i += 1;
                ids_out_path = Some(std::path::PathBuf::from(
                    args.get(i).ok_or("--ids-out requires a path")?,
                ));
            }
            "--batch" => {
                i += 1;
                batch = Some(args.get(i).ok_or("--batch requires a name")?.clone());
            }
            "-h" | "--help" => {
                return Ok(USAGE.to_owned());
            }
            other => return Err(format!("Unknown argument: {other}\n{USAGE}").into()),
        }
        i += 1;
    }

    if move_mode {
        if !matches!(mode, None | Some("dry-run"))
            || cutoff_ms.is_some()
            || expect_path.is_some()
            || ids_out_path.is_some()
        {
            return Err(format!("--move-leftovers cannot be combined with these options.\n{USAGE}").into());
        }
    } else if files_dir.is_some() || older_than_hours.is_some() {
        return Err(format!("--files-dir and --older-than-hours need --move-leftovers.\n{USAGE}").into());
    }
    let mode_is_dry_run = mode == Some("dry-run");
    let Some(mode) = (if move_mode { Some("move-leftovers") } else { mode }) else {
        return Err(format!("Specify one of --dry-run, --apply, --undo, --restore-reopened, or --move-leftovers.\n{USAGE}").into());
    };
    let db_path = match db_path {
        Some(p) => p,
        None => crate::history::History::default_db_path()?,
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    if move_mode {
        let batch = batch.ok_or("--move-leftovers requires --batch NAME")?;
        let files_dir = files_dir.ok_or("--move-leftovers requires --files-dir DIR")?;
        let backup_path = backup_path.unwrap_or_else(|| {
            db_path
                .with_file_name("backups")
                .join(format!("workspace-before-leftover-results-{now_ms}.sqlite3"))
        });
        let result = move_leftovers(&MoveLeftovers {
            db_path: &db_path,
            files_dir: &files_dir,
            backup_path: &backup_path,
            batch: &batch,
            older_than_hours: older_than_hours.unwrap_or(LEFTOVER_DEFAULT_HOURS),
            dry_run: mode_is_dry_run,
            now_ms,
        })?;
        return Ok(serde_json::to_string_pretty(&result)?);
    }
    let batch = batch.unwrap_or_else(|| CLEANUP_HELPER_BATCH.to_owned());

    let printed = match mode {
        "dry-run" => {
            let db = Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            let effective_cutoff_ms =
                cutoff_ms.unwrap_or_else(|| now_ms.saturating_sub(CLEANUP_CONCERNS_CUTOFF_MS));
            let report = cleanup_helper_in_review_dry_run(&db, effective_cutoff_ms, now_ms)?;
            serde_json::to_string_pretty(&report)?
        }
        "apply" => {
            let base_dir = db_path
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let backup_path = backup_path.unwrap_or_else(|| {
                base_dir
                    .join("backups")
                    .join(format!("workspace-before-helper-todo-cleanup-{now_ms}.sqlite3"))
            });
            let ids_out_path = ids_out_path.unwrap_or_else(|| {
                base_dir
                    .join("backups")
                    .join(format!("helper-todo-cleanup-{now_ms}-ids.json"))
            });
            let result = cleanup_helper_in_review_apply(
                &db_path,
                &backup_path,
                &ids_out_path,
                &batch,
                cutoff_ms,
                expect_path.as_deref(),
                now_ms,
            )?;
            serde_json::to_string_pretty(&result)?
        }
        "undo" => {
            let db = Connection::open(&db_path)?;
            db.busy_timeout(std::time::Duration::from_secs(30))?;
            db.pragma_update(None, "foreign_keys", "ON")?;
            let undo = cleanup_helper_in_review_undo(&db, &batch)?;
            serde_json::to_string_pretty(&serde_json::json!({
                    "batch": batch,
                    "restored": undo.restored,
                    "removed_added": undo.removed_added,
                    "kept_added": undo.kept_added,
                }))?
        }
        "restore-reopened" => {
            let db = Connection::open(&db_path)?;
            db.busy_timeout(std::time::Duration::from_secs(30))?;
            db.pragma_update(None, "foreign_keys", "ON")?;
            let ids = cleanup_helper_restore_reopened(&db, &batch, now_ms)?;
            serde_json::to_string_pretty(
                    &serde_json::json!({"batch": batch, "restored": ids.len(), "ids": ids})
                )?
        }
        _ => unreachable!(),
    };
    Ok(printed)
}

/// Re-opens a helper's auto-tracked todo to `in_progress` if a follow-up task is sent via `helper send`.
pub(crate) fn on_helper_reopened(
    db: &Connection,
    launch_key: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let changed = db.execute(
        "UPDATE bot_todos
         SET status = 'in_progress', detail = NULL, updated_ms = ?2, completed_ms = NULL
         WHERE helper_launch = (SELECT id FROM journal WHERE launch_key = ?1)
           AND status IN ('done', 'in_review')",
        params![launch_key, now_ms],
    )?;
    Ok(changed > 0)
}

/// Marks a helper's auto-tracked todo `failed` (sticky!) by its `helper_launch` id.
pub(crate) fn on_helper_failed(
    db: &Connection,
    helper_launch: i64,
    detail: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let detail = collapse_line(detail, DETAIL_MAX_CHARS);
    let detail = if detail.is_empty() {
        "Stopped before answering".to_owned()
    } else {
        detail
    };
    let changed = db.execute(
        "UPDATE bot_todos
         SET status = 'failed', detail = ?2, updated_ms = ?3, completed_ms = NULL
         WHERE helper_launch = ?1
           AND status IN ('in_progress', 'queued')",
        params![helper_launch, detail, now_ms],
    )?;
    Ok(changed > 0)
}

/// Marks a helper's auto-tracked todo `failed` (sticky!) by its `launch_key`.
pub(crate) fn on_helper_failed_by_key(
    db: &Connection,
    launch_key: &str,
    detail: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let detail = collapse_line(detail, DETAIL_MAX_CHARS);
    let detail = if detail.is_empty() {
        "Stopped before answering".to_owned()
    } else {
        detail
    };
    let changed = db.execute(
        "UPDATE bot_todos
         SET status = 'failed', detail = ?2, updated_ms = ?3, completed_ms = NULL
         WHERE helper_launch = (SELECT id FROM journal WHERE launch_key = ?1)
           AND status IN ('in_progress', 'queued')",
        params![launch_key, detail, now_ms],
    )?;
    Ok(changed > 0)
}

/// Removes an unlaunched helper todo when admission is rolled back before the helper ever starts.
pub(crate) fn on_helper_cancelled(
    db: &Connection,
    helper_launch: i64,
) -> rusqlite::Result<bool> {
    let changed = db.execute(
        "DELETE FROM bot_todos WHERE helper_launch = ?1 AND source = 'helper'",
        [helper_launch],
    )?;
    Ok(changed > 0)
}

// ---- Zero-Token Handoff Lifecycle Sync ----

const HANDOFF_HASH_QUALIFIERS: &[&str] = &["handoff", "hand-off"];

fn handoff_marker(handoff_id: i64) -> String {
    format!("handoff_id={handoff_id}")
}

fn extract_handoff_marker_ids(text: &str) -> Vec<i64> {
    const PREFIX: &str = "handoff_id=";
    let haystack = text.to_ascii_lowercase();
    let mut ids = Vec::new();
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(PREFIX) {
        let start = offset + rel;
        let digits_start = start + PREFIX.len();
        offset = digits_start;
        if !has_word_boundary_before(&haystack, start) {
            continue;
        }
        let digits_len = haystack[digits_start..]
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits_len == 0 {
            continue;
        }
        let end = digits_start + digits_len;
        if !has_word_boundary_after(&haystack, end) {
            continue;
        }
        if let Ok(id) = haystack[digits_start..end].parse::<i64>()
            && id > 0
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

fn contains_handoff_marker(text: &str, handoff_id: i64) -> bool {
    handoff_id > 0 && extract_handoff_marker_ids(text).contains(&handoff_id)
}

fn extract_auto_handoff_title_id(title: &str) -> Option<i64> {
    const PREFIX: &str = "handoff #";
    let trimmed = title.trim_start();
    if !trimmed
        .get(..PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX))
    {
        return None;
    }
    let digits_start = PREFIX.len();
    let digits_len = trimmed[digits_start..]
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits_len == 0 {
        return None;
    }
    let end = digits_start + digits_len;
    if !has_word_boundary_after(trimmed, end) {
        return None;
    }
    trimmed[digits_start..end].parse::<i64>().ok().filter(|&id| id > 0)
}

fn has_auto_handoff_title(title: &str, handoff_id: i64) -> bool {
    handoff_id > 0 && extract_auto_handoff_title_id(title) == Some(handoff_id)
}

fn is_linked_to_other_handoff(todo: &BotTodo, handoff_id: i64) -> bool {
    if extract_auto_handoff_title_id(&todo.title).is_some_and(|id| id != handoff_id) {
        return true;
    }
    todo.detail
        .as_deref()
        .is_some_and(|detail| extract_handoff_marker_ids(detail).into_iter().any(|id| id != handoff_id))
}

/// Requires an explicit handoff qualifier (`handoff #<id>` or `hand-off #<id>`, case-insensitive,
/// word-bounded before the qualifier and after `<id>`, with at least one separator before `#` so
/// URL fragments like `.../handoff#1` and bare `#<id>` references never match).
fn contains_explicit_handoff_hash_id(text: &str, handoff_id: i64) -> bool {
    if handoff_id <= 0 {
        return false;
    }
    let id = handoff_id.to_string();
    let mut offset = 0;
    while let Some(rel) = text[offset..].find('#') {
        let hash_idx = offset + rel;
        let after_hash = hash_idx + 1;
        offset = after_hash;

        if !text[after_hash..].starts_with(&id)
            || !has_word_boundary_after(text, after_hash + id.len())
        {
            continue;
        }
        let prefix = &text[..hash_idx];
        if preceded_by_todo_word(prefix) {
            continue;
        }
        let before = prefix.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-'));
        // Require at least one separator (whitespace, `:` or `-`) between the qualifier and `#`.
        if before.len() == prefix.len() {
            continue;
        }
        let before_lower = before.to_lowercase();
        if HANDOFF_HASH_QUALIFIERS
            .iter()
            .any(|q| ends_with_delimited_qualifier(&before_lower, q))
        {
            return true;
        }
    }
    false
}

fn contains_handoff_ref(text: &str, handoff_id: i64) -> bool {
    contains_handoff_marker(text, handoff_id)
        || contains_explicit_handoff_hash_id(text, handoff_id)
}

fn todo_references_handoff(todo: &BotTodo, handoff_id: i64) -> bool {
    contains_handoff_ref(&todo.title, handoff_id)
        || todo
            .detail
            .as_deref()
            .is_some_and(|detail| contains_handoff_ref(detail, handoff_id))
}

fn is_linked_handoff_todo(todo: &BotTodo, handoff_id: i64) -> bool {
    todo.detail
        .as_deref()
        .is_some_and(|detail| contains_handoff_marker(detail, handoff_id))
        || has_auto_handoff_title(&todo.title, handoff_id)
}

fn attach_handoff_marker(existing: Option<&str>, handoff_id: i64) -> String {
    let marker = handoff_marker(handoff_id);
    let Some(existing) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return marker;
    };
    if contains_handoff_marker(existing, handoff_id) {
        let collapsed = collapse_line(existing, DETAIL_MAX_CHARS);
        if contains_handoff_marker(&collapsed, handoff_id) {
            return collapsed;
        }
    }
    let sep = " · ";
    let budget = DETAIL_MAX_CHARS.saturating_sub(sep.chars().count() + marker.chars().count());
    let prefix = collapse_line(existing, budget);
    if prefix.is_empty() {
        marker
    } else {
        format!("{prefix}{sep}{marker}")
    }
}

fn preserve_handoff_markers(
    before_detail: Option<&str>,
    raw_next: Option<&str>,
    validated_next: Option<String>,
) -> Option<String> {
    let mut marker_ids = before_detail
        .map(extract_handoff_marker_ids)
        .unwrap_or_default();
    if let Some(raw) = raw_next {
        for id in extract_handoff_marker_ids(raw) {
            if !marker_ids.contains(&id) {
                marker_ids.push(id);
            }
        }
    }
    if marker_ids.is_empty() {
        return validated_next;
    }
    let mut out = validated_next;
    for id in marker_ids {
        out = Some(attach_handoff_marker(out.as_deref(), id));
    }
    out
}

fn extract_handoff_summary(task: &str, max_chars: usize) -> String {
    for raw_line in task.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        loop {
            let trimmed = line
                .trim_start_matches(['#', '>', '-', '*', '•'])
                .trim_start();
            if trimmed.len() == line.len() {
                break;
            }
            line = trimmed;
        }
        if line
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("task:"))
        {
            line = line[5..].trim_start();
        }
        let masked = crate::secret_mask::mask(line);
        let cleaned = collapse_line(&masked, max_chars);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    let masked_fallback = crate::secret_mask::mask(task);
    collapse_line(&masked_fallback, max_chars)
}

/// Builds `Handoff #<id> (<sender>): <compact first line>` truncated cleanly to <= 180 chars.
pub(crate) fn format_handoff_title(handoff_id: i64, sender_name: &str, task: &str) -> String {
    let sender = collapse_line(&crate::secret_mask::mask(sender_name), HANDOFF_SENDER_MAX_CHARS);
    let prefix = if sender.is_empty() {
        format!("Handoff #{handoff_id}")
    } else {
        format!("Handoff #{handoff_id} ({sender})")
    };
    let summary_budget = HANDOFF_TITLE_MAX_CHARS.saturating_sub(prefix.chars().count() + 2);
    let summary = if summary_budget >= 8 {
        extract_handoff_summary(task, summary_budget)
    } else {
        String::new()
    };
    let full = if summary.is_empty() {
        prefix
    } else {
        format!("{prefix}: {summary}")
    };
    collapse_line(&full, HANDOFF_TITLE_MAX_CHARS)
}

fn format_handoff_detail(handoff_id: i64, sender_name: &str, task: &str) -> String {
    let marker = handoff_marker(handoff_id);
    let sender = collapse_line(&crate::secret_mask::mask(sender_name), HANDOFF_SENDER_MAX_CHARS);
    let lead = if sender.is_empty() {
        format!("Auto-tracked {marker}")
    } else {
        format!("Auto-tracked {marker} from {sender}")
    };
    let masked_task = crate::secret_mask::mask(task);
    let body_budget = DETAIL_MAX_CHARS.saturating_sub(lead.chars().count() + 3);
    let summary = if body_budget >= 16 {
        collapse_line(&masked_task, body_budget)
    } else {
        String::new()
    };
    if summary.is_empty() {
        collapse_line(&lead, DETAIL_MAX_CHARS)
    } else {
        format!("{lead} — {summary}")
    }
}

/// Ensures the accepting bot has a persistent `in_progress` todo linked to `handoff_id`.
///
/// If the bot already has an open (`queued`, `in_progress`, or `in_review`) user/bot todo
/// explicitly referencing `handoff #<handoff_id>` / `hand-off #<handoff_id>` or already linked via
/// `handoff_id=<handoff_id>` (and not already linked to a different handoff), promotes it from
/// `queued` to `in_progress` and attaches the deterministic marker without duplicating.
/// Otherwise creates a new `in_progress` todo with `source = 'bot'`.
pub(crate) fn on_handoff_accepted(
    db: &Connection,
    bot_id: &str,
    handoff_id: i64,
    sender_name: &str,
    task: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<BotTodo>> {
    if handoff_id <= 0 {
        return Ok(None);
    }
    let mut stmt = db.prepare_cached(
        "SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                t.helper_launch, t.helper_name, t.eta, t.detail,
                t.created_ms, t.updated_ms, t.completed_ms, t.parent_id, t.sort_order,
                t.external_ref, t.source_url
         FROM bot_todos t
         JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
         WHERE t.bot = ?1
           AND t.source IN ('user', 'bot')
           AND t.status IN ('queued', 'in_progress', 'in_review')
         ORDER BY
           CASE t.status WHEN 'in_progress' THEN 0 WHEN 'in_review' THEN 1 ELSE 2 END,
           t.updated_ms DESC,
           t.id DESC",
    )?;
    let open: Vec<BotTodo> = stmt
        .query_map([bot_id], read_todo)?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let existing = open
        .iter()
        .filter(|todo| !is_linked_to_other_handoff(todo, handoff_id))
        .find(|todo| is_linked_handoff_todo(todo, handoff_id))
        .or_else(|| {
            open.iter()
                .filter(|todo| !is_linked_to_other_handoff(todo, handoff_id))
                .find(|todo| todo_references_handoff(todo, handoff_id))
        })
        .cloned();

    if let Some(existing) = existing {
        let next_detail = attach_handoff_marker(existing.detail.as_deref(), handoff_id);
        let promote = existing.status == "queued";
        let detail_changed = existing.detail.as_deref() != Some(next_detail.as_str());
        if promote || detail_changed {
            if let Ok(Some(changed)) = patch(
                db,
                bot_id,
                existing.id,
                TodoPatch {
                    status: promote.then(|| "in_progress".to_owned()),
                    detail: Some(next_detail),
                    force: true,
                    ..TodoPatch::default()
                },
                now_ms,
            )? {
                return Ok(Some(changed.todo));
            }
        }
        return Ok(Some(existing));
    }

    let item = PlanItem {
        title: format_handoff_title(handoff_id, sender_name, task),
        status: Some("in_progress".to_owned()),
        active: true,
        detail: Some(format_handoff_detail(handoff_id, sender_name, task)),
        ..PlanItem::default()
    };
    Ok(create_one(db, bot_id, item, "bot", now_ms, None)?.ok())
}

fn close_handoff_todos(
    db: &Connection,
    bot_id: &str,
    handoff_id: i64,
    target_status: &str,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    if handoff_id <= 0 {
        return Ok(0);
    }
    let mut stmt = db.prepare_cached(
        "SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                t.helper_launch, t.helper_name, t.eta, t.detail,
                t.created_ms, t.updated_ms, t.completed_ms, t.parent_id, t.sort_order,
                t.external_ref, t.source_url
         FROM bot_todos t
         JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
         WHERE t.bot = ?1
           AND t.source IN ('user', 'bot')
           AND t.status IN ('queued', 'in_progress', 'in_review', 'failed')
         ORDER BY t.id ASC",
    )?;
    let open: Vec<BotTodo> = stmt
        .query_map([bot_id], read_todo)?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let mut closed = 0usize;
    for todo in open {
        if !is_linked_handoff_todo(&todo, handoff_id) {
            continue;
        }
        if let Ok(Some(_)) = patch(
            db,
            bot_id,
            todo.id,
            TodoPatch {
                status: Some(target_status.to_owned()),
                detail: todo.detail.clone(),
                force: true,
                ..TodoPatch::default()
            },
            now_ms,
        )? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Marks the bot's open linked hand-off todo(s) `done` when the hand-off is replied to.
/// Clean idempotent no-op if already closed or never created.
#[cfg(test)]
pub(crate) fn on_handoff_replied(
    db: &Connection,
    bot_id: &str,
    handoff_id: i64,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    close_handoff_todos(db, bot_id, handoff_id, "done", now_ms)
}

/// Marks the bot's open linked hand-off todo(s) `dismissed` when the hand-off is declined.
/// Clean idempotent no-op if already closed or never created.
pub(crate) fn on_handoff_declined(
    db: &Connection,
    bot_id: &str,
    handoff_id: i64,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    close_handoff_todos(db, bot_id, handoff_id, "dismissed", now_ms)
}

// Keep todos as SQLite's outer loop. Starting at by_session(core_id) reads the full
// core's journal on each sweep while holding the history connection.
const HELPER_TODO_CANDIDATES: &str =
    "SELECT t.helper_launch, j.launch_key
     FROM bot_todos t CROSS JOIN journal j ON j.id=t.helper_launch
     WHERE t.source='helper' AND t.status='in_progress' AND j.core_id=?1
       AND (j.state='unconfirmed' OR (j.address IS NOT NULL AND j.created_ms IS NOT NULL))";

/// Capture eligible helpers before asking Core for its terminal list. A newly acknowledged
/// launch may be absent from that list even while running. After a lost receipt or restart,
/// an unconfirmed launch can have only its launch key for identification.
pub(crate) fn helper_todo_candidates(
    db: &Connection,
    core_id: &str,
) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut stmt = db.prepare_cached(HELPER_TODO_CANDIDATES)?;
    stmt.query_map([core_id], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
}

/// Reconcile helper todos whose terminal disappeared without going through the normal stop paths.
pub(crate) fn reconcile_gone_helpers(
    db: &Connection,
    candidates: Vec<(i64, String)>,
    agents: &[Terminal],
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let present: HashSet<&str> = agents.iter().filter_map(Terminal::launch_key).collect();
    let mut reconciled = 0usize;
    for (launch, key) in candidates {
        if present.contains(key.as_str()) {
            continue;
        }
        let latest_task: i64 = db.query_row(
            "SELECT coalesce(max(t.id), ?1)
             FROM journal j JOIN journal t ON t.core_id=j.core_id
                 AND t.address=j.address AND t.created_ms=j.created_ms
             WHERE j.id=?1 AND t.kind='task' AND t.id>=j.id",
            [launch],
            |row| row.get(0),
        )?;
        let reply_row: Option<(Option<String>, String, i64)> = db
            .query_row(
                "SELECT detail, text, at_ms FROM helper_replies
                 WHERE reply_for = ?1 AND id > ?2 AND boundary >= ?2
                 ORDER BY boundary DESC, captured_ns DESC, id DESC LIMIT 1",
                params![key, latest_task],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        // A Todo changed after the helper's last answer was opened again on purpose (review
        // findings, the cleanup, a person). That old answer must not settle it a second time.
        if let Some((_, _, replied_ms)) = &reply_row {
            let reopened: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_todos WHERE helper_launch = ?1
                     AND status = 'in_progress' AND updated_ms > ?2)",
                params![launch, replied_ms],
                |row| row.get(0),
            )?;
            if reopened {
                continue;
            }
        }
        match reply_row {
            Some((detail, text, _))
                if detail.as_deref() != Some(crate::helpers::STOPPED_SOURCE)
                    && detail.as_deref() != Some(crate::helpers::CLOSED_SOURCE) =>
            {
                if on_helper_replied(db, &key, &text, now_ms)? {
                    reconciled += 1;
                }
            }
            _ => {
                if on_helper_failed(db, launch, "Stopped before answering", now_ms)? {
                    reconciled += 1;
                }
            }
        }
    }
    Ok(reconciled)
}

/// Candidate actionable leaf ids in priority order: `in_progress` first, then unblocked `queued`,
/// the person's own requests first, then by `sort_order, id`. Open children still own the work.
/// Only local (`user` / `bot`) todos are dispatchable; `helper` and passive `external` mirrors are excluded.
fn actionable_candidates(db: &Connection, bot: &str) -> rusqlite::Result<Vec<(i64, String)>> {
    db.prepare_cached(
        "SELECT t.id, t.status FROM bot_todos t WHERE t.bot=?1 AND t.source IN ('user','bot')
           AND t.status IN ('in_progress','queued')
           AND NOT EXISTS (
               SELECT 1 FROM bot_todo_cleanup_added a
               WHERE a.todo_id = t.id AND t.status = 'queued' AND t.updated_ms = a.created_ms
           )
           AND NOT (t.status='queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id=t.id))
           -- One that is back from waiting is told about in a notice that does not wake the bot.
           AND NOT EXISTS (
               SELECT 1 FROM bot_todo_returns r JOIN bot_outbox o ON o.id=r.outbox
               WHERE r.todo_id=t.id AND t.status='queued' AND t.updated_ms=r.returned_ms
                 AND o.state IN ('deferred','pending','typing'))
           AND (t.status='in_progress' OR NOT EXISTS (
               SELECT 1 FROM bot_todo_deps d JOIN bot_todos p ON p.id=d.depends_on_id
               WHERE d.todo_id=t.id AND p.status NOT IN ('done','dismissed')))
           AND NOT EXISTS (SELECT 1 FROM bot_todos c WHERE c.bot=t.bot AND c.parent_id=t.id
               AND c.source IN ('user','bot') AND c.status NOT IN ('done','dismissed'))
         ORDER BY t.status='queued',
           -- The first one is the only one a bot is woken for, so an old untouched Todo must not hide these.
           CASE WHEN t.source='bot' AND t.external_ref LIKE 'journal:%' THEN 0 ELSE 1 END,
           t.sort_order,t.id",
    )?
    .query_map([bot], |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn has_word_boundary_before(text: &str, byte_idx: usize) -> bool {
    text[..byte_idx]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_word_char(ch))
}

fn has_word_boundary_after(text: &str, byte_idx: usize) -> bool {
    text[byte_idx..]
        .chars()
        .next()
        .is_none_or(|ch| !is_word_char(ch))
}

fn preceded_by_todo_word(prefix: &str) -> bool {
    let trimmed = prefix.trim_end_matches(|c: char| c.is_ascii_whitespace());
    let word_start = trimmed
        .rfind(|c: char| !is_word_char(c))
        .map_or(0, |idx| {
            idx + trimmed[idx..].chars().next().map_or(1, char::len_utf8)
        });
    trimmed[word_start..].eq_ignore_ascii_case("todo")
}

/// Matches delimited `#todo-<id>`, `todo-<id>`, or `todo #<id>` (case-insensitive)
/// with non-word boundaries so `#todo-29` never matches `#todo-2909`.
fn contains_todo_ref(text: &str, todo_id: i64) -> bool {
    if todo_id <= 0 {
        return false;
    }
    let id = todo_id.to_string();
    let lower = text.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(rel) = lower[offset..].find("todo") {
        let start = offset + rel;
        let after_todo = start + 4;
        offset = after_todo;

        let lead_ok = if start > 0 && lower.as_bytes()[start - 1] == b'#' {
            has_word_boundary_before(&lower, start - 1)
        } else {
            has_word_boundary_before(&lower, start)
        };
        if !lead_ok {
            continue;
        }

        let rest = &lower[after_todo..];
        let digits_start = if let Some(after_dash) = rest.strip_prefix('-') {
            after_dash.starts_with(&id).then_some(after_todo + 1)
        } else {
            let ws_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_whitespace())
                .count();
            let after_ws = &rest[ws_len..];
            after_ws
                .strip_prefix('#')
                .is_some_and(|after_hash| after_hash.starts_with(&id))
                .then_some(after_todo + ws_len + 1)
        };

        if let Some(d_start) = digits_start
            && has_word_boundary_after(&lower, d_start + id.len())
        {
            return true;
        }
    }
    false
}

const CHECKIN_HASH_QUALIFIERS: &[&str] = &["check-in", "checkin", "check in"];
const MESSAGE_HASH_QUALIFIERS: &[&str] = &["handoff", "hand-off", "ask", "message", "msg"];

fn ends_with_delimited_qualifier(before_lower: &str, qualifier: &str) -> bool {
    let q = qualifier.trim();
    if q.is_empty() {
        return false;
    }
    let q_lower = q.to_lowercase();
    before_lower.ends_with(&q_lower)
        && has_word_boundary_before(before_lower, before_lower.len() - q_lower.len())
}

/// Matches a namespace-qualified `#<id>` token where one of `qualifiers` (or `extra_qualifier`)
/// appears immediately before `#<id>` with optional whitespace, `:`, or `-` between them
/// (case-insensitive, word-bounded before the qualifier and after `<id>`).
fn contains_qualified_hash_id(
    text: &str,
    id_num: i64,
    qualifiers: &[&str],
    extra_qualifier: Option<&str>,
) -> bool {
    if id_num <= 0 {
        return false;
    }
    let id = id_num.to_string();
    let mut offset = 0;
    while let Some(rel) = text[offset..].find('#') {
        let hash_idx = offset + rel;
        let after_hash = hash_idx + 1;
        offset = after_hash;

        if !text[after_hash..].starts_with(&id)
            || !has_word_boundary_after(text, after_hash + id.len())
        {
            continue;
        }
        let prefix = &text[..hash_idx];
        if preceded_by_todo_word(prefix) {
            continue;
        }
        let before = prefix.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-'));
        let before_lower = before.to_lowercase();
        if qualifiers
            .iter()
            .copied()
            .chain(extra_qualifier)
            .any(|q| ends_with_delimited_qualifier(&before_lower, q))
        {
            return true;
        }
    }
    false
}

/// Case-insensitive delimited match for a bot name (at least 3 chars to avoid tiny noise).
fn contains_delimited_phrase(text: &str, needle: &str) -> bool {
    let needle = needle.trim();
    if needle.chars().count() < 3 {
        return false;
    }
    let haystack = text.to_lowercase();
    let needle = needle.to_lowercase();
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(&needle) {
        let start = offset + rel;
        let end = start + needle.len();
        if has_word_boundary_before(&haystack, start) && has_word_boundary_after(&haystack, end) {
            return true;
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

fn parse_eta_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    for fmt in ["%Y-%m-%dT%H:%M%#z", "%Y-%m-%d %H:%M%#z"] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(s, fmt) {
            return Some(dt.timestamp_millis());
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt.and_utc().timestamp_millis());
        }
    }
    if s.len() == 10
        && s.as_bytes()[4] == b'-'
        && s.as_bytes()[7] == b'-'
        && let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
    {
        return date
            .and_hms_opt(0, 0, 0)
            .map(|dt| dt.and_utc().timestamp_millis());
    }
    None
}

fn has_future_eta(eta: Option<&str>, now: i64) -> bool {
    eta.and_then(parse_eta_ms).is_some_and(|ms| ms > now)
}

fn todo_mentions_qualified_hash_id(
    todo: &BotTodo,
    id: i64,
    qualifiers: &[&str],
    extra_qualifier: Option<&str>,
) -> bool {
    contains_qualified_hash_id(&todo.title, id, qualifiers, extra_qualifier)
        || todo
            .detail
            .as_deref()
            .is_some_and(|d| contains_qualified_hash_id(d, id, qualifiers, extra_qualifier))
}

fn todo_mentions_bot_name(todo: &BotTodo, name: &str) -> bool {
    contains_delimited_phrase(&todo.title, name)
        || todo
            .detail
            .as_deref()
            .is_some_and(|d| contains_delimited_phrase(d, name))
}

fn has_linked_future_checkin(db: &Connection, todo: &BotTodo, now: i64) -> rusqlite::Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT id, what FROM bot_checkins
         WHERE bot=?1 AND state='planned' AND enabled=1 AND next_ms IS NOT NULL AND next_ms>?2",
    )?;
    let rows = stmt.query_map(params![todo.bot_id, now], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (checkin_id, what) = row?;
        if contains_todo_ref(&what, todo.id)
            || todo_mentions_qualified_hash_id(todo, checkin_id, CHECKIN_HASH_QUALIFIERS, None)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_linked_open_handoff_or_ask(
    db: &Connection,
    todo: &BotTodo,
    now: i64,
) -> rusqlite::Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT m.id, m.text, r.name
         FROM bot_messages m
         LEFT JOIN bots r ON r.id = m.receiver
         WHERE m.sender=?1
           AND m.kind IN ('handoff','ask')
           AND m.state IN ('open','accepted')
           AND (m.state = 'accepted' OR m.deadline_ms IS NULL OR m.deadline_ms > ?2)",
    )?;
    let rows = stmt.query_map(params![todo.bot_id, now], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (msg_id, text, receiver_name) = row?;
        let receiver = receiver_name.as_deref();
        if contains_todo_ref(&text, todo.id)
            || todo_mentions_qualified_hash_id(todo, msg_id, MESSAGE_HASH_QUALIFIERS, receiver)
            || receiver.is_some_and(|name| todo_mentions_bot_name(todo, name))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns `true` when an `in_progress` todo is actively waiting on a future planned check-in,
/// a future ETA, or an open/accepted outgoing handoff/ask. Never suppresses `queued` todos.
pub(super) fn is_waiting_in_progress(db: &Connection, todo: &BotTodo, now: i64) -> rusqlite::Result<bool> {
    if todo.status != "in_progress" {
        return Ok(false);
    }
    if has_future_eta(todo.eta.as_deref(), now) {
        return Ok(true);
    }
    if has_linked_future_checkin(db, todo, now)? {
        return Ok(true);
    }
    if has_linked_open_handoff_or_ask(db, todo, now)? {
        return Ok(true);
    }
    Ok(false)
}

fn head_any(db: &Connection, bot: &str) -> rusqlite::Result<Option<i64>> {
    Ok(actionable_candidates(db, bot)?
        .into_iter()
        .next()
        .map(|(id, _)| id))
}

/// Select across the whole queue, including plans beyond the UI page limit, skipping
/// `in_progress` items actively waiting on a future check-in, future ETA, or outgoing handoff/ask.
fn head_at(db: &Connection, bot: &str, now: i64) -> rusqlite::Result<Option<i64>> {
    head_without(db, bot, now, &HashSet::new())
}

fn head_without(db: &Connection, bot: &str, now: i64, skipped: &HashSet<i64>) -> rusqlite::Result<Option<i64>> {
    for (id, status) in actionable_candidates(db, bot)? {
        if skipped.contains(&id) {
            continue;
        }
        if status != "in_progress" {
            return Ok(Some(id));
        }
        if let Some(todo) = one(db, bot, id)?
            && !is_waiting_in_progress(db, &todo, now)?
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

const USED_UP_TODOS_SQL: &str =
    "SELECT n.todo_id FROM bot_todo_nudges n CROSS JOIN bot_outbox o ON o.id=n.outbox CROSS JOIN bot_todos t ON t.id=n.todo_id
     WHERE n.bot=?1 AND n.nudge_count>=?2 AND n.seen_updated_ms=t.updated_ms AND o.state='typed'";

/// The Todos whose wakes are used up: the bot was told about them `WAKES_PER_TODO` times and they did not change since.
fn used_up(db: &Connection, bot: &str) -> rusqlite::Result<HashSet<i64>> {
    db.prepare_cached(USED_UP_TODOS_SQL)?
    .query_map(params![bot, WAKES_PER_TODO], |r| r.get(0))?
    .collect()
}

/// The Todo that a wake is about. `advance` and `delivery_ready_at` both ask here, so a wake that was just queued is
/// not dropped at the next look.
///
/// One whose wakes are used up is passed over. One that only waits for its next wake is not: it keeps its place, and
/// nothing behind it is taken meanwhile. An explicit human wake (`requested == true`) always finds one: with nothing
/// fresh left it falls back to the first that is used up, and to one that is waiting when every actionable item is.
fn select_head(
    db: &Connection,
    bot: &str,
    now: i64,
    requested: bool,
) -> rusqlite::Result<Option<i64>> {
    let used_up = used_up(db, bot)?;
    if let Some(id) = head_without(db, bot, now, &used_up)? {
        return Ok(Some(id));
    }
    if !requested {
        return Ok(None);
    }
    if !used_up.is_empty()
        && let Some(id) = head_at(db, bot, now)?
    {
        return Ok(Some(id));
    }
    head_any(db, bot)
}

#[cfg(test)]
fn head(db: &Connection, bot: &str) -> rusqlite::Result<Option<i64>> {
    head_at(db, bot, crate::history::now())
}

/// A person can request an immediate look, but cannot bypass another turn or
/// reorder the queue. Consume the request only when a wake is delivered.
pub(super) fn user_wake(ctx: &super::Ctx<'_>, bot: &str) -> rusqlite::Result<()> {
    if head_any(ctx.db, bot)?.is_some() {
        ctx.db.execute(
            "INSERT INTO bot_todo_wakes VALUES (?1,?2)
             ON CONFLICT(bot) DO UPDATE SET user_wake_ms=excluded.user_wake_ms",
            params![bot, ctx.now],
        )?;
    }
    Ok(())
}

pub(super) fn actionable(todo: &BotTodo) -> bool {
    matches!(todo.source.as_str(), "user" | "bot")
        && (todo.status == "in_progress" || (todo.status == "queued" && !todo.is_blocked()))
}

const BOT_AVAILABLE_SQL: &str =
    "WITH helper_candidates(launch) AS (
         SELECT m.helper_launch FROM bot_todos m INDEXED BY bot_todos_helper_launch_open
         WHERE m.helper_launch IS NOT NULL AND m.status IN ('queued','in_progress')
         UNION
         SELECT h.launch FROM journal j INDEXED BY journal_tasks_by_time_session
         JOIN helpers h ON h.launch=j.id
         WHERE j.kind='task' AND j.state!='not_sent' AND j.at_ms>?4
         UNION
         SELECT h.launch FROM (
             SELECT DISTINCT s.core_id, s.address, s.created_ms
             FROM journal s INDEXED BY journal_tasks_by_time_session
             WHERE s.kind='task' AND s.state!='not_sent' AND s.at_ms>?4
         ) s
         JOIN journal j INDEXED BY journal_session_launches
           ON j.core_id=s.core_id AND j.address=s.address AND j.created_ms=s.created_ms
          AND j.launch_key IS NOT NULL
         JOIN helpers h ON h.launch=j.id
     )
     SELECT EXISTS(SELECT 1 FROM bots b WHERE b.id=?1 AND b.removed_ms IS NULL
       AND NOT b.sleeping AND b.takes_initiative AND b.takes_messages
       AND NOT EXISTS (SELECT 1 FROM bot_outbox WHERE bot=b.id AND id IS NOT ?2
           AND state IN ('pending','typing'))
       AND NOT EXISTS (SELECT 1 FROM person_pending WHERE bot=b.id AND state IN ('pending','delivering'))
       AND NOT EXISTS (SELECT 1 FROM bot_cards WHERE bot=b.id AND state='open' AND posted_ms>?3)
       AND NOT EXISTS (SELECT 1 FROM bot_goals WHERE bot=b.id AND state='running')
       AND NOT EXISTS (SELECT 1 FROM bot_missions WHERE bot=b.id AND attempt IS NOT NULL)
       AND NOT EXISTS (
           SELECT 1 FROM session_active_task a JOIN journal t ON t.id=a.task_id
           WHERE (t.agent=b.agent_name OR a.launch_key=b.noted_launch)
             AND t.state!='not_sent' AND a.task_id IS NOT (SELECT task FROM bot_outbox WHERE id=?2)
             AND a.launch_key=coalesce((SELECT launch_key FROM journal WHERE agent=b.agent_name
                 AND launch_key IS NOT NULL AND state='sent' ORDER BY id DESC LIMIT 1),a.launch_key)
             AND NOT EXISTS (SELECT 1 FROM journal r WHERE r.reply_for=a.launch_key
                 AND r.kind='reply' AND r.detail IS NOT 'fast_desk' AND r.id>a.task_id
                 AND (r.reply_to_id=a.task_id OR (r.reply_to_id IS NULL AND r.at_ms>=a.dispatched_ms))))
       AND NOT EXISTS (
           SELECT 1 FROM helper_candidates c
           CROSS JOIN helpers h ON h.launch=c.launch
           CROSS JOIN journal p ON p.launch_key=h.parent_key
           CROSS JOIN journal j ON j.id=h.launch
           WHERE p.agent=b.agent_name AND p.launch_key IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM bot_todos m WHERE m.helper_launch=h.launch
                 AND m.status IN ('done','dismissed','failed','in_review'))
             AND j.state!='not_sent'
             AND (coalesce((SELECT max(s.at_ms) FROM journal s
                     WHERE s.core_id=j.core_id AND s.address=j.address AND s.created_ms=j.created_ms
                       AND s.kind='task' AND s.state!='not_sent'),j.at_ms)>?4
                 OR EXISTS (SELECT 1 FROM bot_todos m WHERE m.helper_launch=h.launch
                     AND m.status IN ('queued','in_progress')))
             AND NOT EXISTS (SELECT 1 FROM helper_replies r WHERE r.reply_for=j.launch_key
                 AND r.id>j.id AND r.boundary>=coalesce((SELECT max(s.id) FROM journal s
                     WHERE s.core_id=j.core_id AND s.address=j.address AND s.created_ms=j.created_ms
                       AND s.kind='task' AND s.state!='not_sent'),j.id))))";

// The session target survives replies. Only an unanswered current dispatch
// blocks a new turn. During warm delivery the target may already be our own.
// A command in the background does not hold what a person asked for (`requested`).
fn available(db: &Connection, bot: &str, own: Option<i64>, now: i64, requested: bool) -> rusqlite::Result<bool> {
    let free: bool = db.prepare_cached(BOT_AVAILABLE_SQL)?
    .query_row(params![bot, own, now - CARD_HOLD_MS, now - HELPER_HOLD_MS], |r| r.get(0))?;
    Ok(free && (requested || !held_by_background(db, bot, own, now)?))
}

/// Whether the bot left a command running and was active a short time ago. The delivery of the wake itself (`own`) is
/// in the journal before it is typed and does not count.
fn held_by_background(db: &Connection, bot: &str, own: Option<i64>, now: i64) -> rusqlite::Result<bool> {
    if crate::background_commands::of_bot(db, bot)?.is_empty() {
        return Ok(false);
    }
    let last: Option<i64> = db
        .prepare_cached(
            "SELECT at_ms FROM journal WHERE agent=(SELECT agent_name FROM bots WHERE id=?1) AND kind IN ('task','reply')
               AND id IS NOT (SELECT task FROM bot_outbox WHERE id=?2)
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row(params![bot, own], |r| r.get(0))
        .optional()?;
    Ok(last.is_some_and(|at| now - at < BACKGROUND_HOLD_MS))
}

/// The text of a wake, with a line about what the bot still has running in the background.
fn with_background(ctx: &super::Ctx<'_>, bot: &str, mut text: String) -> rusqlite::Result<String> {
    let running = crate::background_commands::of_bot(ctx.db, bot)?;
    if running.is_empty() {
        return Ok(text);
    }
    let mut shown: Vec<String> = running
        .iter()
        .filter(|running| !running.command.is_empty())
        .take(BACKGROUND_SHOWN)
        .map(|running| {
            let command: String = running.command.chars().filter(|c| !c.is_control()).take(120).collect();
            match running.started_ms {
                Some(at) => format!("`{command}` (for {})", super::card_life::ago(ctx.now - at)),
                None => format!("`{command}`"),
            }
        })
        .collect();
    match (running.len() - shown.len(), shown.is_empty()) {
        (0, _) => {}
        (rest, true) => shown.push(format!("{rest} command(s) whose text is not known")),
        (rest, false) => shown.push(format!("{rest} more")),
    }
    text.push_str(&format!(
        "{BACKGROUND_LEAD}{}. Look at how far it is before you start the same again.",
        shown.join(", ")
    ));
    Ok(text)
}

/// Whether a queued wake still says `text`. The line about the background is left out of it: commands come and go
/// while the wake waits, and that must not drop it.
fn still_says(queued: &str, text: &str) -> bool {
    queued.strip_prefix(text).is_some_and(|rest| rest.is_empty() || rest.starts_with(BACKGROUND_LEAD))
}

/// Core may still be running a helper after a reply was recorded (e.g. background tools).
pub(super) fn live_helper(db: &Connection, bot: &Bot, agents: &[Terminal]) -> rusqlite::Result<bool> {
    let mut helper = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM journal j JOIN helpers h ON h.launch=j.id
         JOIN journal p ON p.launch_key=h.parent_key
         WHERE j.launch_key=?1 AND (p.agent=?2 OR j.parent_bot_id=?3))",
    )?;
    for key in agents
        .iter()
        .filter(|a| a.state == "live")
        .filter_map(Terminal::launch_key)
    {
        if helper.query_row(params![key, bot.agent_name, bot.id], |r| r.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn cleanup_state_key(bot: &str) -> String {
    format!("todo_cleanup_ms:{bot}")
}

fn is_cleanup_prompt(text: &str) -> bool {
    let trimmed = text
        .strip_prefix(super::notes::SERVER_LEAD)
        .map_or(text, str::trim_start);
    trimmed.starts_with(CLEANUP_LEAD)
}

fn last_cleanup_ms(db: &Connection, bot: &str) -> rusqlite::Result<i64> {
    let raw: Option<String> = db
        .prepare_cached("SELECT value FROM bot_state WHERE key=?1")?
        .query_row([cleanup_state_key(bot)], |r| r.get(0))
        .optional()?;
    Ok(raw.and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0))
}

fn has_open_non_helper_todos(db: &Connection, bot: &str) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM bot_todos
         WHERE bot=?1 AND source IN ('user','bot') AND status IN ('queued','in_progress','in_review','failed')
           AND NOT EXISTS (
               SELECT 1 FROM bot_todo_cleanup_added a
               WHERE a.todo_id = bot_todos.id AND bot_todos.status = 'queued' AND bot_todos.updated_ms = a.created_ms
           )
           AND NOT (status = 'queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = bot_todos.id)))",
    )?
    .query_row([bot], |r| r.get(0))
}

/// The daily cleanup prompt, with what a bot over the limit for open questions has to merge.
fn cleanup_prompt(db: &Connection, bot: &str) -> rusqlite::Result<String> {
    Ok(match super::todo_questions::over_limit(db, bot)? {
        Some(over) => format!("{CLEANUP_PROMPT}\n\n{over}"),
        None => CLEANUP_PROMPT.into(),
    })
}

fn prompt(db: &Connection, todo: &BotTodo, include_cleanup: bool) -> rusqlite::Result<String> {
    let mut text = if include_cleanup {
        format!(
            "{}\n\nContinue #todo-{} [{}] {}",
            cleanup_prompt(db, &todo.bot_id)?, todo.id, todo.status, todo.title
        )
    } else {
        format!(
            "{} Continue #todo-{} [{}] {}",
            super::notes::SERVER_LEAD,
            todo.id,
            todo.status,
            todo.title
        )
    };
    if let Some(detail) = &todo.detail {
        text.push_str(&format!("\n{detail}"));
    }
    if let Some(what) = super::todo_waits::waited_for(db, todo)? {
        text.push_str(&format!("\nIt waited for: {what}"));
    }
    if super::todo_questions::was_undone(db, todo.id)? {
        text.push_str("\nIt had closed by itself after your reply and was opened again.");
    }
    if super::todo_autotrack::has_raw_title(db, todo.id)? {
        text.push_str(&format!("\nIts title is still the person's message: {}.", super::todo_autotrack::NAME_TODO));
    }
    if let Some(id) = todo.parent_id
        && let Some(parent) = one(db, &todo.bot_id, id)?
    {
        text.push_str(&format!("\nParent #todo-{id} {}", parent.title));
    }
    text.push_str(
        "\nCheck todo_list and execute the current ready leaf. Use helpers for work over 30s. \
        Verify and close completed work with todo_done, todo_dismiss if obsolete, todo_review only \
        for verification by another bot, Jarvis, or a review helper (naming that reviewer; never for \
        person approval), todo_wait with what for and the next check date while it waits for a person, \
        a date, another Todo or an event, or todo_fail with a reason if blocked. After each closure or pause \
        immediately take the next ready Todo (in_progress first, then todo_start unblocked queued \
        by sort_order and id). Keep going until no actionable Todos remain.",
    );
    Ok(text)
}

fn release_check_key(bot: &str) -> String {
    format!("todo_release_check:{bot}")
}

fn saved_state(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.prepare_cached("SELECT value FROM bot_state WHERE key=?1")?
        .query_row([key], |r| r.get(0))
        .optional()
}

/// Whether a text speaks of a release, an upgrade or a version, in English or Polish.
fn mentions_release(text: &str) -> bool {
    const WORDS: [&str; 10] = [
        "release", "upgrade", "deploy", "rollout", "roll out", "next version", "wydani", "aktualizacj", "wdroż", "wdroz",
    ];
    let lower = text.to_lowercase();
    WORDS.iter().any(|word| lower.contains(word))
        || lower.split(|c: char| !(c.is_ascii_digit() || c == '.')).any(|part| {
            let numbers: Vec<&str> = part.trim_matches('.').split('.').collect();
            numbers.len() == 3 && numbers.iter().all(|n| (1..=3).contains(&n.len()))
        })
}

/// The Todos a new server version may have settled: work that speaks of a release or was not changed for a
/// day, and those that wait for a release.
fn release_todos(db: &Connection, bot: &str, now_ms: i64) -> rusqlite::Result<Vec<BotTodo>> {
    let mut todos = open_local(db, bot, LIST_TEXT_LIMIT)?;
    todos.retain(|todo| match &todo.waiting {
        Some(wait) => mentions_release(&wait.what),
        None => {
            todo.status == "in_progress"
                && matches!(todo.source.as_str(), "user" | "bot")
                && (stale_note(todo, now_ms).is_some()
                    || mentions_release(&todo.title)
                    || todo.detail.as_deref().is_some_and(mentions_release))
        }
    });
    Ok(todos)
}

fn release_prompt(from: &str, version: &str, todos: &[BotTodo]) -> String {
    let mut text = format!(
        "{} Release check: the SwarmHub server was upgraded from {from} to {version}. These open Todos speak of a release or had no change for over 24 h:",
        super::notes::SERVER_LEAD
    );
    for todo in todos.iter().take(RELEASE_SHOWN) {
        text.push_str(&format!(
            "\n- #todo-{} [{}] {}",
            todo.id,
            todo.status,
            super::rotation::clip_bytes(&collapse_line(&todo.title, TITLE_MAX_CHARS), 120)
        ));
    }
    if todos.len() > RELEASE_SHOWN {
        text.push_str(&format!("\n- {} more in todo_list", todos.len() - RELEASE_SHOWN));
    }
    text.push_str(
        "\nCheck each against the running version and the real state (commits, live behavior). Shipped and verified: \
        todo_done. Still waiting: todo_wait with what for and the next check date. Obsolete: todo_dismiss with a \
        reason. Otherwise continue it.",
    );
    text
}

/// Notices a newer server version once and leaves a release check for every bot with Todos it may have settled.
/// The first version seen is only noted. An older one never counts, so going back and forth wakes nobody.
fn note_release(ctx: &super::Ctx<'_>, version: &str) -> rusqlite::Result<usize> {
    let known = saved_state(ctx.db, RELEASE_VERSION_KEY)?;
    if known.as_deref().is_some_and(|known| !crate::update::newer(version, known)) {
        return Ok(0);
    }
    ctx.db.execute(
        "INSERT INTO bot_state(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![RELEASE_VERSION_KEY, version],
    )?;
    let Some(known) = known else {
        return Ok(0);
    };
    let bots = ctx
        .db
        .prepare_cached("SELECT id FROM bots WHERE removed_ms IS NULL")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut noted = 0;
    for bot in bots {
        if release_todos(ctx.db, &bot, ctx.now)?.is_empty() {
            continue;
        }
        // One that still waits for an earlier check hears of both upgrades at once.
        noted += ctx.db.execute(
            "INSERT OR IGNORE INTO bot_state(key, value) VALUES (?1, ?2)",
            params![release_check_key(&bot), known],
        )?;
    }
    Ok(noted)
}

const DROP_UNSENT_PERSON_TODOS_SQL: &str =
    "SELECT t.bot, j.id FROM bot_todos t
     JOIN journal j ON j.id = CAST(substr(t.external_ref, 9) AS INTEGER)
     WHERE t.status = 'in_progress' AND t.source = 'bot' AND t.external_ref IS NOT NULL
       AND t.external_ref LIKE 'journal:%'
       AND t.created_ms = t.updated_ms AND j.kind = 'task' AND j.state = 'not_sent'
       AND NOT EXISTS (SELECT 1 FROM person_pending p
                       WHERE p.task = j.id AND p.state IN ('pending', 'delivering'))";

/// Takes back the Todo of a person's message that ended as not sent: the bot never saw it, and the person is
/// told so and sends it again. Queued messages can end this way long after their Todo was made.
fn drop_unsent_person_todos(db: &Connection) -> rusqlite::Result<usize> {
    let unsent = db
        .prepare_cached(DROP_UNSENT_PERSON_TODOS_SQL)?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut dropped = 0;
    for (bot, task) in unsent {
        dropped += super::todo_autotrack::rollback_person_task(db, &bot, task)?;
    }
    Ok(dropped)
}

/// A queued prompt may become obsolete while a terminal starts.
pub(crate) fn delivery_ready(db: &Connection, outbox: i64) -> rusqlite::Result<bool> {
    delivery_ready_at(db, outbox, crate::history::now())
}

pub(crate) fn delivery_ready_at(db: &Connection, outbox: i64, now: i64) -> rusqlite::Result<bool> {
    let receipt: Option<(String, i64, i64, i64, String)> = db
        .prepare_cached(
            "SELECT n.bot,n.todo_id,n.seen_updated_ms,n.last_nudged_ms,o.text
             FROM bot_todo_nudges n JOIN bot_outbox o ON o.id=n.outbox WHERE n.outbox=?1",
        )?
        .query_row([outbox], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((bot, id, seen, queued_ms, queued)) = receipt else {
        return Ok(true);
    };
    let user_wake: bool = db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM bot_todo_wakes WHERE bot=?1)")?
        .query_row([&bot], |r| r.get(0))?;
    if !available(db, &bot, Some(outbox), now, user_wake)? {
        return Ok(false);
    }
    if id == CLEANUP_TODO_ID {
        return Ok(!user_wake
            && has_open_non_helper_todos(db, &bot)?
            && last_cleanup_ms(db, &bot)? == seen
            && still_says(&queued, &cleanup_prompt(db, &bot)?));
    }
    if id == RELEASE_TODO_ID {
        let Some(from) = saved_state(db, &release_check_key(&bot))? else {
            return Ok(false);
        };
        let version = saved_state(db, RELEASE_VERSION_KEY)?.unwrap_or_default();
        let todos = release_todos(db, &bot, now)?;
        return Ok(!user_wake && !todos.is_empty() && still_says(&queued, &release_prompt(&from, &version, &todos)));
    }
    if select_head(db, &bot, now, user_wake)? != Some(id) {
        return Ok(false);
    }
    let Some(todo) = one(db, &bot, id)? else {
        return Ok(false);
    };
    let with_cleanup = is_cleanup_prompt(&queued);
    if with_cleanup && last_cleanup_ms(db, &bot)? >= queued_ms {
        return Ok(false);
    }
    // Renaming the parent changes the prompt without touching the child's timestamp.
    Ok(todo.updated_ms == seen && still_says(&queued, &prompt(db, &todo, with_cleanup)?))
}

/// Commit the reservation at the outbox's first confirmed delivery time.
/// A later request must survive replay of an older delivery receipt.
pub(super) fn delivered(db: &Connection, outbox: i64) -> rusqlite::Result<()> {
    if let Some((bot, todo_id, at)) = db
        .prepare_cached(
            "UPDATE bot_todo_nudges SET last_nudged_ms=(SELECT typed_ms FROM bot_outbox WHERE id=?1)
             WHERE outbox=?1 RETURNING bot,todo_id,last_nudged_ms",
        )?
        .query_row([outbox], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        })
        .optional()?
    {
        if todo_id == RELEASE_TODO_ID {
            db.execute("DELETE FROM bot_state WHERE key=?1", [release_check_key(&bot)])?;
        } else if todo_id != CLEANUP_TODO_ID {
            db.execute(
                "DELETE FROM bot_todo_wakes WHERE bot=?1 AND user_wake_ms<=?2",
                params![bot, at],
            )?;
        }
        let is_cleanup = todo_id == CLEANUP_TODO_ID
            || db
                .prepare_cached("SELECT text FROM bot_outbox WHERE id=?1")?
                .query_row([outbox], |r| r.get::<_, String>(0))
                .optional()?
                .is_some_and(|text| is_cleanup_prompt(&text));
        if is_cleanup {
            db.execute(
                "INSERT INTO bot_state(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value
                 WHERE CAST(bot_state.value AS INTEGER) < CAST(excluded.value AS INTEGER)",
                params![cleanup_state_key(&bot), at.to_string()],
            )?;
        }
    }
    Ok(())
}

pub(crate) const BOT_PROGRESS: &str =
    "SELECT max(coalesce((SELECT max(updated_ms) FROM bot_todos WHERE bot=b.id AND source!='external'
                    AND NOT EXISTS (SELECT 1 FROM bot_todo_cleanup_added a WHERE a.todo_id = bot_todos.id AND bot_todos.updated_ms = a.created_ms)
                    AND NOT EXISTS (SELECT 1 FROM bot_todo_status_cleanups c WHERE c.todo_id = bot_todos.id AND bot_todos.updated_ms = c.cleaned_ms)),0),
                    coalesce((SELECT max(j.at_ms) FROM journal p INDEXED BY journal_agent_launches CROSS JOIN helpers h ON h.parent_key=p.launch_key
                        CROSS JOIN journal j INDEXED BY journal_launch_times ON j.id=h.launch WHERE p.agent=b.agent_name
                        AND p.launch_key IS NOT NULL AND j.launch_key IS NOT NULL AND j.state!='not_sent'),0))
             FROM bots b WHERE b.id=?1";

/// When the bot last changed a Todo or started a helper.
fn progress(db: &Connection, bot: &str) -> rusqlite::Result<i64> {
    db.prepare_cached(BOT_PROGRESS)?.query_row([bot], |r| r.get(0))
}

/// Whether nothing came of the last `WAKES_WITHOUT_PROGRESS` wakes: since the first of them no Todo changed, no helper
/// was started and the person asked for nothing. Any of these lets the bot be woken again.
fn wakes_spent(db: &Connection, bot: &str, bot_progress: i64) -> rusqlite::Result<bool> {
    let first: Option<i64> = db
        .prepare_cached(
            "SELECT coalesce(o.typed_ms, n.last_nudged_ms)
             FROM bot_todo_nudges n JOIN bot_outbox o ON o.id=n.outbox
             WHERE n.bot=?1 AND n.todo_id>0 AND o.state='typed'
             ORDER BY n.outbox DESC LIMIT 1 OFFSET ?2",
        )?
        .query_row(params![bot, WAKES_WITHOUT_PROGRESS - 1], |r| r.get(0))
        .optional()?;
    let Some(first) = first else {
        return Ok(false);
    };
    if bot_progress >= first {
        return Ok(false);
    }
    let asked: Option<i64> = db
        .prepare_cached(
            "SELECT max(at_ms) FROM journal
             WHERE agent=(SELECT agent_name FROM bots WHERE id=?1) AND task_origin='user' AND state='sent'",
        )?
        .query_row([bot], |r| r.get(0))?;
    Ok(asked.is_none_or(|at| at < first))
}

fn next_count(
    ctx: &super::Ctx<'_>,
    todo: &BotTodo,
    activity: i64,
    requested: bool,
) -> rusqlite::Result<Option<i64>> {
    // Query monotonic typed-nudge history strictly for this (bot, todo_id, seen_updated_ms).
    let same_version: Option<(i64, i64)> = match ctx
        .db
        .prepare_cached(
            "SELECT max(n.nudge_count), max(coalesce(o.typed_ms, n.last_nudged_ms))
             FROM bot_todo_nudges n JOIN bot_outbox o ON o.id=n.outbox
             WHERE n.bot=?1 AND n.todo_id=?2 AND n.seen_updated_ms=?3 AND o.state='typed'",
        )?
        .query_row(params![todo.bot_id, todo.id, todo.updated_ms], |r| {
            Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?))
        })? {
        (Some(count), Some(last)) => Some((count, last)),
        _ => super::todo_waits::told_ms(ctx.db, todo)?.map(|told| (1, told)),
    };

    if requested {
        let prior = same_version.map_or(0, |(count, _)| count.max(0));
        return Ok(Some(prior + 1));
    }

    let progress = progress(ctx.db, &todo.bot_id)?;
    if wakes_spent(ctx.db, &todo.bot_id, progress)? {
        return Ok(None);
    }

    if let Some((count, last)) = same_version {
        let retry = match count {
            1 => 15 * 60_000,
            2 => 60 * 60_000,
            _ => return Ok(None),
        };
        if ctx.now < last + retry {
            return Ok(None);
        }
        return Ok((activity == 0 || ctx.now - activity >= 60_000).then_some(count + 1));
    }

    // Never nudged yet for this (bot, todo_id, seen_updated_ms): start at 1.
    // Shorten settle to 5s only when the bot made todo/helper progress since its last wake;
    // otherwise respect the 60s idle settle window. A bot that did nothing about the last Todo
    // is not chased through the rest of its queue: the wake about another one waits longer.
    let previous: Option<(i64, i64, i64)> = ctx
        .db
        .prepare_cached(
            "SELECT n.todo_id, n.seen_updated_ms, coalesce(o.typed_ms, n.last_nudged_ms)
             FROM bot_todo_nudges n JOIN bot_outbox o ON o.id=n.outbox
             WHERE n.bot=?1 AND n.todo_id>0 AND o.state='typed'
             ORDER BY n.outbox DESC LIMIT 1",
        )?
        .query_row([&todo.bot_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let settle = if let Some((prev_id, prev_seen, prev_last)) = previous {
        if progress > prev_last || (prev_id == todo.id && todo.updated_ms > prev_seen) {
            5_000
        } else if prev_id != todo.id && ctx.now < prev_last + NO_PROGRESS_PAUSE_MS {
            return Ok(None);
        } else {
            60_000
        }
    } else if progress >= activity - 60_000
        && ctx
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM bot_todos WHERE bot=?1 AND source!='external' AND updated_ms=?2 AND updated_ms>created_ms
                    AND NOT EXISTS (SELECT 1 FROM bot_todo_cleanup_added a WHERE a.todo_id = bot_todos.id AND bot_todos.updated_ms = a.created_ms)
                    AND NOT EXISTS (SELECT 1 FROM bot_todo_status_cleanups c WHERE c.todo_id = bot_todos.id AND bot_todos.updated_ms = c.cleaned_ms))",
            )?
            .query_row(params![todo.bot_id, progress], |r| r.get::<_, bool>(0))?
    {
        5_000
    } else {
        60_000
    };
    Ok((activity == 0 || ctx.now - activity >= settle).then_some(1))
}

/// Called last in the desk's immediate transaction. The outbox check and
/// receipt commit together, including across simultaneous desk ticks.
pub(crate) fn advance(ctx: &super::Ctx<'_>) -> rusqlite::Result<usize> {
    advance_as(ctx, crate::update::VERSION)
}

/// Whether the helper Todos are swept now (`sweep_stale_helper_in_review`).
pub(super) fn helper_sweep_due(db: &Connection, now_ms: i64) -> rusqlite::Result<bool> {
    let last: i64 = saved_state(db, STALE_HELPER_SWEEP_STATE_KEY)?.and_then(|v| v.parse().ok()).unwrap_or(0);
    Ok(last == 0 || now_ms.saturating_sub(last) >= STALE_HELPER_SWEEP_INTERVAL_MS)
}

const RECENT_TODO_NUDGES_SQL: &str =
    "SELECT count(*) FROM bot_todo_nudges n CROSS JOIN bot_outbox o ON o.id=n.outbox
     WHERE n.last_nudged_ms>?1 AND o.state IN ('pending','typing','typed')";

fn advance_as(ctx: &super::Ctx<'_>, version: &str) -> rusqlite::Result<usize> {
    let db = ctx.db;
    super::todo_waits::bring_back(ctx)?;
    drop_unsent_person_todos(db)?;
    super::todo_questions::close_answered(ctx)?;
    note_release(ctx, version)?;
    if helper_sweep_due(db, ctx.now)? {
        let _ = sweep_stale_helper_in_review(db, ctx.now)?;
        db.execute(
            "INSERT INTO bot_state(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![STALE_HELPER_SWEEP_STATE_KEY, ctx.now.to_string()],
        )?;
    }
    let pending = db
        .prepare_cached(
            "SELECT o.id FROM bot_outbox o JOIN bot_todo_nudges n ON n.outbox=o.id WHERE o.state='pending'",
        )?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in pending {
        if !delivery_ready_at(db, id, ctx.now)? {
            db.execute(
                "UPDATE bot_outbox SET state='dropped',detail='Todo no longer ready' WHERE id=?1",
                [id],
            )?;
        }
    }
    // Pending reservations pace enqueue bursts. Dropped or failed attempts release
    // their slots immediately and never enter the delivered retry history.
    let recent: usize = db
        .prepare_cached(RECENT_TODO_NUDGES_SQL)?
        .query_row([ctx.now - 30_000], |r| r.get(0))?;
    if recent >= 2 {
        return Ok(0);
    }
    let mut candidates = db.prepare_cached(
        "SELECT b.id,w.user_wake_ms IS NOT NULL AS requested,
                coalesce((SELECT at_ms FROM journal WHERE agent=b.agent_name AND kind IN ('task','reply')
                    ORDER BY id DESC LIMIT 1),0) AS activity
         FROM bots b LEFT JOIN bot_todo_wakes w ON w.bot=b.id
         WHERE b.removed_ms IS NULL AND NOT b.sleeping AND b.takes_initiative AND b.takes_messages
           AND (w.bot IS NOT NULL OR EXISTS (SELECT 1 FROM bot_state s WHERE s.key='todo_release_check:'||b.id)
             OR EXISTS (SELECT 1 FROM bot_todos WHERE bot=b.id
                AND status IN ('queued','in_progress','in_review','failed') AND source IN ('user','bot')
                AND NOT EXISTS (
                    SELECT 1 FROM bot_todo_cleanup_added a
                    WHERE a.todo_id = bot_todos.id AND bot_todos.status = 'queued' AND bot_todos.updated_ms = a.created_ms
                )
                AND NOT (status = 'queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = bot_todos.id))))
         ORDER BY requested DESC,activity,b.id",
    )?;
    let mut posted = 0;
    for row in candidates.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))? {
        let (bot, requested, activity): (String, bool, i64) = row?;
        let last_cleanup = last_cleanup_ms(db, &bot)?;
        let due_cleanup = ctx.now.saturating_sub(last_cleanup) >= CLEANUP_INTERVAL_MS;
        if !requested && let Some(from) = saved_state(db, &release_check_key(&bot))? {
            let todos = release_todos(db, &bot, ctx.now)?;
            if todos.is_empty() {
                db.execute("DELETE FROM bot_state WHERE key=?1", [release_check_key(&bot)])?;
            } else if (activity == 0 || ctx.now - activity >= CLEANUP_SETTLE_MS)
                && available(db, &bot, None, ctx.now, false)?
            {
                // An older server that runs again for a while does not change what is told.
                let version = saved_state(db, RELEASE_VERSION_KEY)?.unwrap_or_default();
                let outbox = super::rules::post(
                    ctx,
                    super::rules::Post {
                        bot: &bot,
                        text: &with_background(ctx, &bot, release_prompt(&from, &version, &todos))?,
                        cause: "notice",
                        ..Default::default()
                    },
                )?;
                db.execute(
                    "INSERT INTO bot_todo_nudges(outbox,bot,todo_id,seen_updated_ms,last_nudged_ms,nudge_count)
                     VALUES (?1,?2,?3,0,?4,0)",
                    params![outbox, bot, RELEASE_TODO_ID, ctx.now],
                )?;
                posted += 1;
                if posted + recent == 2 {
                    break;
                }
                continue;
            }
        }
        if let Some(id) = select_head(db, &bot, ctx.now, requested)? {
            if let Some(todo) = one(db, &bot, id)?
                && let Some(count) = next_count(ctx, &todo, activity, requested)?
            {
                if !available(db, &bot, None, ctx.now, requested)? {
                    continue;
                }
                let outbox = super::rules::post(
                    ctx,
                    super::rules::Post {
                        bot: &bot,
                        text: &with_background(ctx, &bot, prompt(db, &todo, due_cleanup)?)?,
                        cause: "notice",
                        ..Default::default()
                    },
                )?;
                db.execute(
                    "INSERT INTO bot_todo_nudges(outbox,bot,todo_id,seen_updated_ms,last_nudged_ms,nudge_count)
                     VALUES (?1,?2,?3,?4,?5,?6)",
                    params![outbox, bot, id, todo.updated_ms, ctx.now, count],
                )?;
                posted += 1;
                if posted + recent == 2 {
                    break;
                }
                continue;
            }
        } else if requested {
            db.execute("DELETE FROM bot_todo_wakes WHERE bot=?1", [&bot])?;
        }
        if due_cleanup
            && (activity == 0 || ctx.now - activity >= CLEANUP_SETTLE_MS)
            && has_open_non_helper_todos(db, &bot)?
            && available(db, &bot, None, ctx.now, false)?
        {
            let outbox = super::rules::post(
                ctx,
                super::rules::Post {
                    bot: &bot,
                    text: &with_background(ctx, &bot, cleanup_prompt(db, &bot)?)?,
                    cause: "notice",
                    ..Default::default()
                },
            )?;
            db.execute(
                "INSERT INTO bot_todo_nudges(outbox,bot,todo_id,seen_updated_ms,last_nudged_ms,nudge_count)
                 VALUES (?1,?2,?3,?4,?5,0)",
                params![outbox, bot, CLEANUP_TODO_ID, last_cleanup, ctx.now],
            )?;
            posted += 1;
            if posted + recent == 2 {
                break;
            }
        }
    }
    Ok(posted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;

    fn setup() -> (tempfile::TempDir, History) {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("workspace")).unwrap();
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bots (id, name, agent_name, main, created_ms, updated_ms)
                 VALUES ('alpha', 'Alpha', 'alpha-1', 1, 1000, 1000),
                        ('beta', 'Beta', 'beta-2', 0, 1000, 1000),
                        ('gone', 'Gone', 'gone-3', 0, 1000, 1000);
                 UPDATE bots SET removed_ms = 2000 WHERE id = 'gone';",
            )
            .unwrap();
        (dir, history)
    }

    fn plan(db: &Connection, items: serde_json::Value) -> Result<CreatedPlan, String> {
        create_plan(
            db,
            "alpha",
            serde_json::from_value(items).unwrap(),
            "bot",
            1000,
        )
        .unwrap()
    }

    fn tick(history: &History, now: i64) -> usize {
        crate::bots::testing::at(history, now, &crate::bots::Settings::default(), advance)
    }

    fn finish_wake(db: &Connection) {
        db.execute("UPDATE bot_outbox SET state='typed' WHERE state='pending'", [])
            .unwrap();
    }

    #[test]
    fn follower_prefers_ready_leaves_and_ignores_non_actionable_rows() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let ids = plan(
            &db,
            serde_json::json!([
                {"key":"parent","title":"Plan","active":true},
                {"key":"group","title":"Group","parent":"parent","active":true},
                {"key":"leaf","title":"Build","parent":"group","detail":"Run tests"},
                {"key":"blocked","title":"Publish","depends_on":["leaf"]},
                {"key":"other","title":"Other"}
            ]),
        )
        .unwrap()
        .keys;
        db.execute_batch(
            "INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms) VALUES
                ('alpha','review','in_review','bot',1,1),('alpha','fail','failed','user',1,1),
                ('alpha','help','in_progress','helper',1,1),('alpha','done','done','bot',1,1),
                ('alpha','cancel','dismissed','user',1,1);
             UPDATE bot_todos SET sort_order=0 WHERE title='Publish';
             UPDATE bot_todos SET sort_order=5 WHERE title IN ('Other','Build');",
        )
        .unwrap();
        assert_eq!(head(&db, "alpha").unwrap(), Some(ids["leaf"]));
        db.execute("UPDATE bot_todos SET sort_order=1 WHERE title='Other'", [])
            .unwrap();
        assert_eq!(head(&db, "alpha").unwrap(), Some(ids["other"]));
        db.execute("UPDATE bot_todos SET status='in_progress' WHERE title='Build'", [])
            .unwrap();
        drop(db);
        assert_eq!(tick(&history, 100_000), 1);
        let db = history.db().unwrap();
        let text: String = db.query_row("SELECT text FROM bot_outbox", [], |r| r.get(0)).unwrap();
        assert!(text.contains(&format!("#todo-{} [in_progress] Build", ids["leaf"])));
        assert!(text.contains(&format!("Parent #todo-{} Group", ids["group"])));
        assert!(text.contains("Run tests") && text.contains("until no actionable Todos remain"));
        db.execute(
            "UPDATE bot_todos SET status='in_review' WHERE title IN ('Build','Other')",
            [],
        )
        .unwrap();
        assert_eq!(head(&db, "alpha").unwrap(), None);
        drop(db);
        assert_eq!(tick(&history, 200_000), 0);
        let db = history.db().unwrap();
        assert_eq!(
            db.query_row("SELECT state FROM bot_outbox", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "dropped"
        );
    }

    #[test]
    fn follower_replaces_pending_child_wake_after_parent_rename() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let ids = plan(
            &db,
            serde_json::json!([
                {"key":"parent","title":"Original"},
                {"key":"child","title":"Build","parent":"parent"}
            ]),
        )
        .unwrap()
        .keys;
        drop(db);
        assert_eq!(tick(&history, 100_000), 1);
        let db = history.db().unwrap();
        let outbox: i64 = db.query_row("SELECT id FROM bot_outbox", [], |r| r.get(0)).unwrap();
        assert!(delivery_ready(&db, outbox).unwrap());
        db.execute(
            "UPDATE bot_todos SET title='Renamed',updated_ms=100001 WHERE id=?1",
            [ids["parent"]],
        )
        .unwrap();
        assert!(!delivery_ready(&db, outbox).unwrap());
        drop(db);
        assert_eq!(tick(&history, 100_002), 1);
        let db = history.db().unwrap();
        let state: String = db
            .query_row("SELECT state FROM bot_outbox WHERE id=?1", [outbox], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "dropped");
        let text: String = db
            .query_row("SELECT text FROM bot_outbox WHERE state='pending'", [], |r| r.get(0))
            .unwrap();
        assert!(text.contains(&format!("Parent #todo-{} Renamed", ids["parent"])));
    }

    #[test]
    fn follower_failed_launch_does_not_hide_unanswered_task() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        plan(&db, serde_json::json!([{"title":"Ready"}])).unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES
                (1,'live','c','alpha-1','task','sent','working',10000),
                (2,'failed','c','alpha-1','task','not_sent','failed launch',20000);
             INSERT INTO session_active_task VALUES ('live',1,0,10000)",
        )
        .unwrap();
        drop(db);
        assert_eq!(tick(&history, 100_000), 0);
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO journal(reply_for,reply_to_id,core_id,agent,kind,state,text,at_ms)
             VALUES('live',1,'c','alpha-1','reply','received','finished',101000)",
            )
            .unwrap();
        assert_eq!(tick(&history, 161_000), 1);
    }

    #[test]
    fn follower_ignores_late_reply_to_previous_task() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        plan(&db, serde_json::json!([{"title":"Ready"}])).unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES
                (1,'key','c','alpha-1','task','sent','previous',10000),
                (2,NULL,'c','alpha-1','task','sent','current',20000);
             INSERT INTO session_active_task VALUES ('key',2,0,20000);
             INSERT INTO journal(reply_for,reply_to_id,core_id,agent,kind,state,text,at_ms)
                VALUES('key',1,'c','alpha-1','reply','received','late',30000);",
        )
        .unwrap();
        drop(db);
        assert_eq!(tick(&history, 100_000), 0);
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO journal(reply_for,reply_to_id,core_id,agent,kind,state,text,at_ms)
                 VALUES('key',2,'c','alpha-1','reply','received','finished',101000)",
            )
            .unwrap();
        assert_eq!(tick(&history, 161_000), 1);
    }

    #[test]
    fn follower_chains_after_reply_then_stops_at_empty_queue() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let ids = plan(
            &db,
            serde_json::json!([
                {"key":"a","title":"First"}, {"key":"b","title":"Second","depends_on":["a"]}
            ]),
        )
        .unwrap()
        .keys;
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms)
            VALUES(1,'key','c','alpha-1','task','sent','unrelated',10000)",
        )
        .unwrap();
        drop(db);
        assert_eq!(tick(&history, 69_999), 0);
        assert_eq!(tick(&history, 70_000), 1);
        assert_eq!(tick(&history, 70_001), 0);
        let db = history.db().unwrap();
        finish_wake(&db);
        db.execute_batch("INSERT INTO session_active_task VALUES ('key',1,0,70000)")
            .unwrap();
        transition(&db, "alpha", ids["a"], "done", None, None, 71_000)
            .unwrap()
            .unwrap();
        drop(db);
        assert_eq!(tick(&history, 77_000), 0);
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO journal(reply_for,core_id,agent,kind,state,text,at_ms)
            VALUES('key','c','alpha-1','reply','received','finished',78000)",
            )
            .unwrap();
        assert_eq!(tick(&history, 82_999), 0);
        assert_eq!(tick(&history, 83_000), 1);
        let db = history.db().unwrap();
        assert_eq!(
            db.query_row(
                "SELECT todo_id FROM bot_todo_nudges ORDER BY outbox DESC LIMIT 1",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            ids["b"]
        );
        finish_wake(&db);
        transition(&db, "alpha", ids["b"], "done", None, None, 84_000)
            .unwrap()
            .unwrap();
        drop(db);
        assert_eq!(tick(&history, 180_000), 0);
    }

    #[test]
    fn follower_guards_all_busy_and_disabled_states() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        plan(&db, serde_json::json!([{"title":"Ready"}])).unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms)
            VALUES(1,'key','c','alpha-1','task','sent','work',1)",
        )
        .unwrap();
        drop(db);
        for guard in [
            "UPDATE bots SET sleeping=1", "UPDATE bots SET takes_initiative=0",
            "UPDATE bots SET takes_messages=0", "UPDATE bots SET removed_ms=1",
            "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms) VALUES('alpha','note','x','pending',1,200000)",
            "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms) VALUES('alpha','notice','x','typing',1,200000)",
            "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms) VALUES('alpha','c','t',1,1,'p',1)",
            "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms,state) VALUES('alpha','c','t',1,1,'p',1,'delivering')",
            "INSERT INTO bot_cards(bot,launch_key,reply,card,question,posted_ms,state,created_ms) VALUES('alpha','key',1,1,'?',1,'open',1)",
            "INSERT INTO bot_goals(bot,objective,state,step_limit,created_ms,updated_ms) VALUES('alpha','g','running',1,1,1)",
            "INSERT INTO bot_missions(bot,objective,interval_seconds,next_ms,attempt,report_due_ms,created_ms,updated_ms)
                VALUES('alpha','m',1,2,'attempt',3,1,1)",
            "INSERT INTO session_active_task VALUES('key',1,0,1)",
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES(2,'h','c','helper','task','sent','help',2);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(2,'key','H','easy','code','small')",
        ] {
            crate::bots::testing::at(&history, 100_000, &crate::bots::Settings::default(), |ctx| {
                ctx.db.execute_batch("SAVEPOINT guard")?;
                ctx.db.execute_batch(guard)?;
                assert_eq!(advance(ctx)?, 0, "{guard}");
                ctx.db.execute_batch("ROLLBACK TO guard; RELEASE guard")
            });
        }
        assert_eq!(tick(&history, 100_000), 1);
    }

    /// A helper of Alpha that never answered, launched at `at`.
    fn unanswered_helper(db: &Connection, at: i64) {
        db.execute_batch(&format!(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (1,'key','c','t1',1,'alpha-1','task','sent','work',1),
                (2,'h','c','t2',2,'helper','task','sent','help',{at});
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(2,'key','H','easy','code','small');"
        ))
        .unwrap();
    }

    #[test]
    fn a_dead_helper_launch_holds_neither_todo_wakes_nor_the_daily_cleanup() {
        const NOW: i64 = 1_800_000_000_000;
        // A Todo to go on with gets a wake of its own; with only a review left the standalone cleanup is sent.
        for (status, standalone) in [("queued", false), ("in_review", true)] {
            let (_dir, history) = setup();
            {
                let db = history.db().unwrap();
                db.execute(
                    "INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms) VALUES('alpha','Ready',?1,'bot',1,1)",
                    [status],
                )
                .unwrap();
                unanswered_helper(&db, NOW - HELPER_HOLD_MS);
                assert!(available(&db, "alpha", None, NOW, false).unwrap());
            }
            assert_eq!(tick(&history, NOW), 1, "{status}");
            {
                let db = history.db().unwrap();
                let (outbox, todo, text): (i64, i64, String) = db
                    .query_row(
                        "SELECT o.id,n.todo_id,o.text FROM bot_outbox o JOIN bot_todo_nudges n ON n.outbox=o.id",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .unwrap();
                assert_eq!(todo == CLEANUP_TODO_ID, standalone, "{status}");
                assert!(is_cleanup_prompt(&text), "{text}");
                // The same check runs again before the wake is typed.
                assert!(delivery_ready_at(&db, outbox, NOW + 1).unwrap());
            }
            deliver_pending(&history, NOW + 1_000);
            assert_eq!(last_cleanup_ms(&history.db().unwrap(), "alpha").unwrap(), NOW + 1_000);
        }
    }

    #[test]
    fn an_unanswered_helper_holds_wakes_for_a_day_or_while_its_todo_is_open() {
        const NOW: i64 = 1_800_000_000_000;
        let old = NOW - 30 * HELPER_HOLD_MS;
        for (at, todo, held) in [
            (NOW, None, true),
            (NOW - HELPER_HOLD_MS + 1, None, true),
            (NOW - HELPER_HOLD_MS, None, false),
            (old, None, false),
            (old, Some("queued"), true),
            (old, Some("in_progress"), true),
            (old, Some("in_review"), false),
            (old, Some("failed"), false),
            (old, Some("dismissed"), false),
            (NOW, Some("in_progress"), true),
            (NOW, Some("done"), false),
        ] {
            let (_dir, history) = setup();
            {
                let db = history.db().unwrap();
                plan(&db, serde_json::json!([{"title":"Ready"}])).unwrap();
                unanswered_helper(&db, at);
                if let Some(status) = todo {
                    db.execute(
                        "INSERT INTO bot_todos(bot,title,status,source,helper_launch,helper_name,created_ms,updated_ms)
                         VALUES('alpha','Help',?1,'helper',2,'H',?2,?2)",
                        params![status, at],
                    )
                    .unwrap();
                }
                for requested in [false, true] {
                    assert_eq!(available(&db, "alpha", None, NOW, requested).unwrap(), !held, "{at} {todo:?}");
                }
            }
            assert_eq!(tick(&history, NOW), usize::from(!held), "{at} {todo:?}");
        }

        // An answer frees the bot at once, as before.
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        unanswered_helper(&db, NOW);
        assert!(!available(&db, "alpha", None, NOW, false).unwrap());
        db.execute(
            "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES('h','c','t2',2,'helper','reply','received','ok',?1)",
            [NOW],
        )
        .unwrap();
        assert!(available(&db, "alpha", None, NOW, false).unwrap());
    }

    #[test]
    fn follower_retries_from_delivery_after_long_wait() {
        let (_dir, history) = setup();
        plan(&history.db().unwrap(), serde_json::json!([{"title":"Ready"}])).unwrap();
        assert_eq!(tick(&history, 100_000), 1);
        assert_eq!(tick(&history, 1_100_000), 0);
        let id: i64 = history
            .db()
            .unwrap()
            .query_row("UPDATE bot_outbox SET state='typing' RETURNING id", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tick(&history, 1_100_001), 0);
        crate::bots::testing::at(&history, 1_200_000, &crate::bots::Settings::default(), |ctx| {
            crate::bots::rules::typed(ctx, id)
        });
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
             VALUES('c','alpha-1','reply','received','ok',1201000)",
            )
            .unwrap();
        assert_eq!(tick(&history, 1_261_000), 0);
        assert_eq!(tick(&history, 2_099_999), 0);
        assert_eq!(tick(&history, 2_100_000), 1);
    }

    #[test]
    fn follower_restart_only_consumes_confirmed_wake() {
        let (_dir, history) = setup();
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms)
             SELECT id,'Ready','queued','user',1,1 FROM bots;
             INSERT INTO bot_todo_wakes VALUES('alpha',100000),('beta',100000)",
            )
            .unwrap();
        assert_eq!(tick(&history, 100_000), 2);
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO journal(id,core_id,agent,kind,state,text,at_ms) VALUES
                (1,'c','alpha-1','task','sent','ready',100001),
                (2,'c','beta-2','task','not_sent','ready',100001);
             UPDATE bot_outbox SET state='typing',task=CASE bot WHEN 'alpha' THEN 1 ELSE 2 END",
            )
            .unwrap();
        crate::bots::desk::recover_outbox(&history);
        let db = history.db().unwrap();
        let remaining: String = db
            .query_row("SELECT group_concat(bot) FROM bot_todo_wakes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, "beta");
        let dropped: String = db
            .query_row("SELECT bot FROM bot_outbox WHERE state='dropped'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dropped, "beta");
    }

    #[test]
    fn follower_displaced_person_wake_retains_request_and_releases_slot() {
        let (_dir, history) = setup();
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms)
             SELECT id,'Ready','queued','user',1,1 FROM bots;
             INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
             VALUES('c','alpha-1','reply','received','recent',99999);
             INSERT INTO bot_todo_wakes VALUES('alpha',100000)",
            )
            .unwrap();
        assert_eq!(tick(&history, 100_000), 2);
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms)
             VALUES('alpha','note','priority','pending',100001,200000)",
            )
            .unwrap();
        assert_eq!(tick(&history, 100_001), 0);
        let db = history.db().unwrap();
        assert_eq!(
            db.query_row("SELECT user_wake_ms FROM bot_todo_wakes WHERE bot='alpha'", [], |r| r
                .get::<_, i64>(
                0
            ),)
                .unwrap(),
            100_000
        );
        db.execute("UPDATE bot_outbox SET state='typed' WHERE cause='note'", [])
            .unwrap();
        drop(db);
        // Beta still occupies one slot. Alpha needs both the freed slot and
        // the person's override of the normal quiet period.
        assert_eq!(tick(&history, 100_002), 1);
        crate::bots::testing::at(&history, 100_003, &crate::bots::Settings::default(), |ctx| {
            let id = ctx.db.query_row(
                "SELECT id FROM bot_outbox WHERE bot='alpha' AND state='pending'",
                [],
                |r| r.get(0),
            )?;
            crate::bots::rules::typed(ctx, id)?;
            assert!(
                !ctx.db
                    .query_row("SELECT EXISTS(SELECT 1 FROM bot_todo_wakes)", [], |r| r
                        .get::<_, bool>(0))?
            );
            Ok(())
        });
    }

    #[test]
    fn follower_retries_monotonically_and_pauses_until_todo_updates() {
        let (_dir, history) = setup();
        let primary = plan(&history.db().unwrap(), serde_json::json!([{"title":"Ready"}]))
            .unwrap()
            .todos[0]
            .id;
        assert_eq!(tick(&history, 100_000), 1);
        finish_wake(&history.db().unwrap());
        assert_eq!(tick(&history, 999_999), 0);
        assert_eq!(tick(&history, 1_000_000), 1);
        finish_wake(&history.db().unwrap());
        assert_eq!(tick(&history, 4_599_999), 0);
        assert_eq!(tick(&history, 4_600_000), 1);
        finish_wake(&history.db().unwrap());

        // Capped at count=3 for unchanged (bot, todo_id, seen_updated_ms).
        assert_eq!(tick(&history, 50_000_000), 0);

        // (a) Launching & finishing a helper or updating another todo does NOT reset the cap.
        let other = create(&history.db().unwrap(), "alpha", "Side task", "queued", "bot", None, 50_000_001)
            .unwrap()
            .unwrap()
            .id;
        transition(&history.db().unwrap(), "alpha", other, "done", None, None, 50_000_002)
            .unwrap()
            .unwrap();
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES
               (1,'key','c','alpha-1','task','sent','work',50000003),
               (2,'h','c','helper','task','sent','help',50000004);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
               VALUES(2,'key','H','easy','code','small');
             INSERT INTO journal(reply_for,core_id,agent,kind,state,text,at_ms)
               VALUES('h','c','helper','reply','received','ok',50000005)"
        ).unwrap();
        assert_eq!(tick(&history, 50_070_000), 0);

        // (b) An unrelated human message does NOT reset nudge_count on the unchanged todo.
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(core_id,agent,kind,state,text,at_ms,task_origin)
             VALUES('c','alpha-1','task','sent','hi',50071000,'user')"
        ).unwrap();
        assert_eq!(tick(&history, 50_140_000), 0);

        // (c) Another todo briefly becoming head and getting nudged does NOT reset the original cap.
        let urgent = create(&history.db().unwrap(), "alpha", "Urgent", "in_progress", "bot", None, 50_141_000)
            .unwrap()
            .unwrap()
            .id;
        assert_eq!(tick(&history, 50_210_000), 1);
        finish_wake(&history.db().unwrap());
        transition(&history.db().unwrap(), "alpha", urgent, "done", None, None, 50_211_000)
            .unwrap()
            .unwrap();
        // Original primary todo is head again, still unchanged -> remains capped!
        assert_eq!(tick(&history, 50_300_000), 0);

        // (d) Server restart reading fresh SQLite state preserves the monotonic cap.
        crate::bots::desk::recover_outbox(&history);
        assert_eq!(tick(&history, 60_000_000), 0);

        // Legitimately advancing primary.updated_ms starts a fresh 1 -> 2 -> 3 cycle.
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_todos SET updated_ms=60000001 WHERE id=?1",
                [primary],
            )
            .unwrap();
        assert_eq!(tick(&history, 60_006_000), 1);
        finish_wake(&history.db().unwrap());
        // Still monotonic between 1 -> 2 even if an unrelated human message arrives mid-backoff.
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(core_id,agent,kind,state,text,at_ms,task_origin)
             VALUES('c','alpha-1','task','sent','another ping',60010000,'user')"
        ).unwrap();
        assert_eq!(tick(&history, 60_905_999), 0);
        assert_eq!(tick(&history, 60_906_000), 1);

        let db = history.db().unwrap();
        let primary_counts = db
            .prepare("SELECT nudge_count FROM bot_todo_nudges WHERE todo_id=?1 ORDER BY outbox")
            .unwrap()
            .query_map([primary], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(primary_counts, [1, 2, 3, 1, 2]);
    }

    #[test]
    fn follower_user_wake_increments_nudge_count_monotonically() {
        let (_dir, history) = setup();
        let todo_id = plan(&history.db().unwrap(), serde_json::json!([{"title":"Ready"}]))
            .unwrap()
            .todos[0]
            .id;

        // Automatic nudge #1.
        assert_eq!(tick(&history, 100_000), 1);
        deliver_pending(&history, 100_005);

        // Explicit user wake on the SAME unchanged version must record count=2 (never reset to 1).
        history
            .db()
            .unwrap()
            .execute("INSERT INTO bot_todo_wakes VALUES('alpha', 150000)", [])
            .unwrap();
        assert_eq!(tick(&history, 150_000), 1);
        deliver_pending(&history, 150_005);

        // Next automatic nudge waits 60m (since count is now 2) and records count=3.
        assert_eq!(tick(&history, 150_005 + 15 * 60_000), 0);
        assert_eq!(tick(&history, 150_005 + 60 * 60_000 - 1), 0);
        assert_eq!(tick(&history, 150_005 + 60 * 60_000), 1);
        deliver_pending(&history, 150_005 + 60 * 60_000);

        // Capped for automatic ticks, but another explicit user wake still fires with count=4.
        let t_capped = 150_005 + 120 * 60_000;
        assert_eq!(tick(&history, t_capped), 0);
        history
            .db()
            .unwrap()
            .execute("INSERT INTO bot_todo_wakes VALUES('alpha', ?1)", [t_capped + 10])
            .unwrap();
        assert_eq!(tick(&history, t_capped + 10), 1);
        deliver_pending(&history, t_capped + 15);
        // Subsequent automatic ticks remain capped.
        assert_eq!(tick(&history, t_capped + 120 * 60_000), 0);

        let db = history.db().unwrap();
        let counts: Vec<i64> = db
            .prepare("SELECT nudge_count FROM bot_todo_nudges WHERE todo_id=?1 ORDER BY outbox")
            .unwrap()
            .query_map([todo_id], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(counts, [1, 2, 3, 4]);
    }

    const MINUTE: i64 = 60_000;

    /// The Todos the bot was woken for, in order, and which wake about each it was.
    fn woken(history: &History) -> Vec<(i64, i64)> {
        let db = history.db().unwrap();
        let mut rows = db.prepare("SELECT todo_id, nudge_count FROM bot_todo_nudges ORDER BY outbox").unwrap();
        rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    fn pending_wake(history: &History) -> (i64, String) {
        history
            .db()
            .unwrap()
            .query_row("SELECT id, text FROM bot_outbox WHERE state='pending'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    }

    #[test]
    fn follower_passes_a_used_up_todo_over_for_the_next_in_the_queue() {
        let (_dir, history) = setup();
        let ids = plan(
            &history.db().unwrap(),
            serde_json::json!([{"key":"first","title":"First"}, {"key":"second","title":"Second"}]),
        )
        .unwrap()
        .keys;
        let (first, second) = (ids["first"], ids["second"]);
        assert_eq!(tick(&history, 100_000), 1);
        deliver_pending(&history, 100_000);
        // Between its wakes the first one keeps its place: the second is not taken meanwhile.
        for at in [1_000_000, 4_600_000] {
            assert_eq!(tick(&history, at - 1), 0);
            assert_eq!(tick(&history, at), 1);
            deliver_pending(&history, at);
        }
        assert_eq!(woken(&history), [(first, 1), (first, 2), (first, 3)]);

        // Nothing came of the last wake, so the next Todo waits a quarter of an hour, not five seconds.
        let turn = 4_600_000 + 15 * MINUTE;
        assert_eq!(tick(&history, 4_606_000), 0);
        assert_eq!(tick(&history, turn - 1), 0);
        assert_eq!(tick(&history, turn), 1);
        // The next look chooses the same Todo and keeps the wake.
        let (outbox, text) = pending_wake(&history);
        assert!(text.contains(&format!("Continue #todo-{second} ")), "{text}");
        assert!(delivery_ready_at(&history.db().unwrap(), outbox, turn + 2_000).unwrap());
        assert_eq!(tick(&history, turn + 2_000), 0);
        assert_eq!(pending_wake(&history).0, outbox);
        deliver_pending(&history, turn + 3_000);

        // A change gives the first one its turn again, and at once.
        history
            .db()
            .unwrap()
            .execute("UPDATE bot_todos SET updated_ms=?1 WHERE id=?2", params![turn + 10_000, first])
            .unwrap();
        assert_eq!(tick(&history, turn + 60_000), 1);
        assert_eq!(woken(&history)[3..], [(second, 1), (first, 1)]);
    }

    #[test]
    fn follower_leaves_a_bot_alone_after_six_wakes_without_progress() {
        const DAY: i64 = 24 * 60 * MINUTE;
        let (_dir, history) = setup();
        let ids: Vec<i64> = {
            let db = history.db().unwrap();
            // The daily cleanup prompt is not what this test looks at.
            db.execute(
                "INSERT INTO bot_state(key, value) VALUES('todo_cleanup_ms:alpha', ?1)",
                [(1_000 * DAY).to_string()],
            )
            .unwrap();
            (0..10)
                .map(|n| create(&db, "alpha", &format!("Ignored {n}"), "queued", "bot", None, 1_000).unwrap().unwrap().id)
                .collect()
        };
        // Two days in which the bot answers every wake with nothing.
        let ignored_from = |from: i64| -> Vec<i64> {
            (0..2 * 24 * 4)
                .map(|step| from + step * 15 * MINUTE)
                .filter(|at| tick(&history, *at) == 1 && deliver_pending(&history, *at) > 0)
                .collect()
        };
        let wakes = ignored_from(100_000);
        assert_eq!(wakes.len(), 6, "{wakes:?}");
        assert!(wakes.windows(2).all(|pair| pair[1] - pair[0] >= 15 * MINUTE), "{wakes:?}");
        assert_eq!(
            woken(&history),
            [(ids[0], 1), (ids[0], 2), (ids[0], 3), (ids[1], 1), (ids[1], 2), (ids[1], 3)]
        );

        // A message of the person, a helper it started, and a change to a Todo each let it be woken again.
        for (day, news) in [
            (3, "INSERT INTO journal(core_id,agent,kind,state,text,at_ms,task_origin)
                 VALUES('c','alpha-1','task','sent','hi',{at},'user')"),
            (6, "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES
                 (901,'key','c','alpha-1','task','sent','work',{at}),(902,'h','c','helper','task','sent','help',{at});
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                 VALUES(902,'key','H','easy','code','small');
                 INSERT INTO bot_todos(bot,title,status,source,helper_launch,created_ms,updated_ms)
                 VALUES('alpha','H','done','helper',902,1,1)"),
            (9, "UPDATE bot_todos SET updated_ms={at} WHERE title='Ignored 9'"),
        ] {
            let at = day * DAY;
            assert_eq!(tick(&history, at), 0, "{news}");
            history.db().unwrap().execute_batch(&news.replace("{at}", &at.to_string())).unwrap();
            let wakes = ignored_from(at + 2 * MINUTE);
            assert_eq!(wakes.len(), 6, "{news}: {wakes:?}");
        }
    }

    #[test]
    fn follower_waits_a_quarter_of_an_hour_for_an_open_card() {
        let (_dir, history) = setup();
        let posted = 10_000_000_i64;
        {
            let db = history.db().unwrap();
            plan(&db, serde_json::json!([{"title":"Ready"}])).unwrap();
            db.execute_batch(&format!(
                "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms)
                 VALUES(1,'key','c','alpha-1','task','sent','work',1);
                 INSERT INTO bot_cards(bot,launch_key,reply,card,question,posted_ms,state,created_ms)
                 VALUES('alpha','key',1,1,'?',{posted},'open',{posted})"
            ))
            .unwrap();
        }
        assert_eq!(tick(&history, posted + 14 * MINUTE), 0);
        assert_eq!(tick(&history, posted + 16 * MINUTE), 1);
        let (outbox, _) = pending_wake(&history);
        assert!(delivery_ready_at(&history.db().unwrap(), outbox, posted + 16 * MINUTE).unwrap());
    }

    #[test]
    fn follower_waits_half_an_hour_for_a_command_in_the_background() {
        let (_dir, history) = setup();
        let active = 10_000_000_i64;
        {
            let db = history.db().unwrap();
            plan(&db, serde_json::json!([{"title":"Ready"}])).unwrap();
            db.execute(
                "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms)
                 VALUES(1,'key','c','alpha-1','task','sent','work',?1)",
                [active],
            )
            .unwrap();
            crate::background_commands::claude_started(&db, "key", "b1", "cargo test --workspace", None, active - 5 * MINUTE)
                .unwrap();
        }
        assert_eq!(tick(&history, active + 29 * MINUTE), 0);
        let due = active + 31 * MINUTE;
        assert_eq!(tick(&history, due), 1);
        let (outbox, text) = pending_wake(&history);
        assert!(
            text.contains("\nStill running in the background: `cargo test --workspace` (for 36 min). "),
            "{text}"
        );
        assert!(crate::core::validate_task(&text).is_ok());

        // The delivery itself is in the journal before it is typed. It is no activity that holds its own wake.
        history
            .db()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO journal(id,core_id,agent,kind,state,text,at_ms)
                 VALUES(2,'c','alpha-1','task','pending','wake',{due});
                 UPDATE bot_outbox SET state='typing',task=2 WHERE id={outbox}"
            ))
            .unwrap();
        assert!(delivery_ready_at(&history.db().unwrap(), outbox, due + 1_000).unwrap());
        // Nor does it drop the wake that the command ends just then.
        crate::background_commands::claude_stopped(&history.db().unwrap(), "key", Some(&serde_json::json!([]))).unwrap();
        assert!(delivery_ready_at(&history.db().unwrap(), outbox, due + 1_000).unwrap());
    }

    #[test]
    fn follower_does_not_hold_a_persons_request_for_a_command_in_the_background() {
        let (_dir, history) = setup();
        let active = 10_000_000_i64;
        {
            let db = history.db().unwrap();
            plan(&db, serde_json::json!([{"title":"Ready"}])).unwrap();
            db.execute_batch(&format!(
                "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms)
                 VALUES(1,'key','c','alpha-1','task','sent','work',{active});
                 INSERT INTO background_commands(launch,id,command) VALUES(1,'b1','npm run dev'),(1,'b2','')"
            ))
            .unwrap();
        }
        assert_eq!(tick(&history, active + 2 * MINUTE), 0);
        history
            .db()
            .unwrap()
            .execute("INSERT INTO bot_todo_wakes VALUES('alpha',?1)", [active + 2 * MINUTE])
            .unwrap();
        assert_eq!(tick(&history, active + 2 * MINUTE), 1);
        let (outbox, text) = pending_wake(&history);
        assert!(text.contains("background: `npm run dev`, 1 more. "), "{text}");
        assert!(delivery_ready_at(&history.db().unwrap(), outbox, active + 2 * MINUTE).unwrap());
    }

    #[test]
    fn follower_suppresses_waiting_in_progress_with_linked_future_checkin() {
        let (_dir, history) = setup();
        let now = 100_000_i64;
        let (waiting_id, queued_id) = {
            let db = history.db().unwrap();
            let waiting = create(&db, "alpha", "Verify rollout", "in_progress", "bot", None, 1_000)
                .unwrap()
                .unwrap();
            let queued = create(&db, "alpha", "Ready queued work", "queued", "bot", None, 2_000)
                .unwrap()
                .unwrap();
            // Future planned & enabled check-in referencing #todo-<waiting.id>.
            db.execute(
                "INSERT INTO bot_checkins(id, bot, what, schedule, next_ms, state, enabled, created_ms)
                 VALUES(627, 'alpha', ?1, '{\"kind\":\"once\"}', ?2, 'planned', 1, 1000)",
                params![format!("Recheck metrics (#todo-{}) in 48h", waiting.id), now + 3_600_000],
            )
            .unwrap();
            assert!(is_waiting_in_progress(&db, &waiting, now).unwrap());
            // Waiting in_progress is skipped; ready queued todo is picked instead.
            assert_eq!(head_at(&db, "alpha", now).unwrap(), Some(queued.id));
            (waiting.id, queued.id)
        };

        assert_eq!(tick(&history, now), 1);
        {
            let db = history.db().unwrap();
            let nudged: i64 = db
                .query_row("SELECT todo_id FROM bot_todo_nudges ORDER BY outbox DESC LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(nudged, queued_id);
            finish_wake(&db);
            transition(&db, "alpha", queued_id, "done", None, None, now + 1000)
                .unwrap()
                .unwrap();
        }
        // Only the waiting in_progress todo remains -> suppressed while next_ms > now.
        assert_eq!(tick(&history, now + 10_000), 0);

        // Once next_ms <= now, the todo is no longer waiting and resumes.
        assert_eq!(tick(&history, now + 3_600_000), 1);
        {
            let db = history.db().unwrap();
            let nudged: i64 = db
                .query_row("SELECT todo_id FROM bot_todo_nudges ORDER BY outbox DESC LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(nudged, waiting_id);
            finish_wake(&db);
        }

        // Reverse link via `check-in #CID` in todo.detail, plus boundary test (#todo-29 != #todo-2909).
        {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO bot_todos(id, bot, title, status, source, detail, created_ms, updated_ms)
                 VALUES(29, 'alpha', 'Boundary task', 'in_progress', 'bot', 'No checkin link', 1000, 1000)",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_checkins(id, bot, what, schedule, next_ms, state, enabled, created_ms)
                 VALUES(700, 'alpha', 'Follow up on #todo-2909 later', '{\"kind\":\"once\"}', ?1, 'planned', 1, 1000)",
                [now + 9_000_000],
            )
            .unwrap();
            let todo_29 = one(&db, "alpha", 29).unwrap().unwrap();
            assert!(!is_waiting_in_progress(&db, &todo_29, now).unwrap());

            // Updating detail to mention `check-in #700` links it and suppresses while planned & enabled.
            db.execute(
                "UPDATE bot_todos SET detail='Waiting for check-in #700' WHERE id=29",
                [],
            )
            .unwrap();
            let todo_29 = one(&db, "alpha", 29).unwrap().unwrap();
            assert!(is_waiting_in_progress(&db, &todo_29, now).unwrap());

            // Disabled check-in does NOT suppress.
            db.execute("UPDATE bot_checkins SET enabled=0 WHERE id=700", [])
                .unwrap();
            assert!(!is_waiting_in_progress(&db, &todo_29, now).unwrap());

            // Queued todo with a linked future check-in is NEVER suppressed.
            db.execute("UPDATE bot_checkins SET enabled=1 WHERE id=700", [])
                .unwrap();
            db.execute("UPDATE bot_todos SET status='queued' WHERE id=29", [])
                .unwrap();
            let todo_29_queued = one(&db, "alpha", 29).unwrap().unwrap();
            assert!(!is_waiting_in_progress(&db, &todo_29_queued, now).unwrap());
        }
    }

    #[test]
    fn follower_suppresses_waiting_in_progress_with_future_eta() {
        let (_dir, history) = setup();
        // 2026-12-16T12:00:00Z
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-16T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let eta_rfc3339_ms = chrono::DateTime::parse_from_rfc3339("2026-12-16T14:00:00Z")
            .unwrap()
            .timestamp_millis();
        let eta_date_start_ms = chrono::DateTime::parse_from_rfc3339("2026-12-17T00:00:00Z")
            .unwrap()
            .timestamp_millis();

        {
            let db = history.db().unwrap();
            // Stamp recent cleanup so standalone 24h cleanup does not confound the assertion.
            db.execute(
                "INSERT INTO bot_state(key, value) VALUES('todo_cleanup_ms:alpha', ?1)",
                [now.to_string()],
            )
            .unwrap();
            create(
                &db,
                "alpha",
                "Wait for window",
                "in_progress",
                "bot",
                Some("2026-12-16T14:00:00Z"),
                now - 10_000,
            )
            .unwrap()
            .unwrap();
        }
        // Suppressed before RFC3339 ETA, resumes at ETA.
        assert_eq!(tick(&history, now), 0);
        assert_eq!(tick(&history, eta_rfc3339_ms - 1), 0);
        assert_eq!(tick(&history, eta_rfc3339_ms), 1);
        finish_wake(&history.db().unwrap());

        // Test ISO date YYYY-MM-DD, past ETA, relative ETA, and queued immunity.
        {
            let db = history.db().unwrap();
            let future_date = create(&db, "alpha", "Tomorrow task", "in_progress", "bot", Some("2026-12-17"), now)
                .unwrap()
                .unwrap();
            assert!(is_waiting_in_progress(&db, &future_date, now).unwrap());
            assert!(is_waiting_in_progress(&db, &future_date, eta_date_start_ms - 1).unwrap());
            assert!(!is_waiting_in_progress(&db, &future_date, eta_date_start_ms).unwrap());

            let today_date = create(&db, "alpha", "Today task", "in_progress", "bot", Some("2026-12-16"), now)
                .unwrap()
                .unwrap();
            assert!(!is_waiting_in_progress(&db, &today_date, now).unwrap());

            let past_rfc = create(
                &db,
                "alpha",
                "Past task",
                "in_progress",
                "bot",
                Some("2026-12-16T11:59:59Z"),
                now,
            )
            .unwrap()
            .unwrap();
            assert!(!is_waiting_in_progress(&db, &past_rfc, now).unwrap());

            let relative = create(&db, "alpha", "Relative task", "in_progress", "bot", Some("~15m"), now)
                .unwrap()
                .unwrap();
            assert!(!is_waiting_in_progress(&db, &relative, now).unwrap());

            let queued_future = create(
                &db,
                "alpha",
                "Queued future",
                "queued",
                "bot",
                Some("2026-12-20T14:00:00Z"),
                now,
            )
            .unwrap()
            .unwrap();
            assert!(!is_waiting_in_progress(&db, &queued_future, now).unwrap());
        }
    }

    #[test]
    fn follower_suppresses_waiting_in_progress_with_outgoing_handoff_or_ask() {
        let (_dir, history) = setup();
        let now = 200_000_i64;
        let (todo_by_ref, todo_by_msg_id, todo_by_name) = {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bots (id, name, agent_name, main, created_ms, updated_ms)
                 VALUES ('operator', 'Operator', 'operator-4', 0, 1000, 1000),
                        ('tiny', 'Op', 'op-5', 0, 1000, 1000);
                 INSERT INTO bot_work(id, started_by, owner, origin, chain, state, started_ms)
                 VALUES(1, 'alpha', 'alpha', 'test', '[\"alpha\"]', 'open', 1000);",
            )
            .unwrap();
            let t1 = create(&db, "alpha", "Follow up deploy", "in_progress", "bot", None, 1000)
                .unwrap()
                .unwrap();
            let t2 = create_one(
                &db,
                "alpha",
                Placement {
                    detail: Some("Waiting on handoff #9499 from teammate".into()),
                    ..Default::default()
                }
                .into_item("Deploy release".into(), Some("in_progress".into()), None),
                "bot",
                1000,
                None,
            )
            .unwrap()
            .unwrap();
            let t3 = create_one(
                &db,
                "alpha",
                Placement {
                    detail: Some("Waiting on Operator to verify DNS".into()),
                    ..Default::default()
                }
                .into_item("DNS migration".into(), Some("in_progress".into()), None),
                "bot",
                1000,
                None,
            )
            .unwrap()
            .unwrap();

            // 1) Match by #todo-<id> in outgoing ask text.
            db.execute(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms)
                 VALUES(9100, 1, 'ask', 'alpha', 'beta', ?1, 'open', 1000)",
                [format!("Please check status for #todo-{} soon", t1.id)],
            )
            .unwrap();
            // 2) Match by #9499 in todo.detail.
            db.execute(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms)
                 VALUES(9499, 1, 'handoff', 'alpha', 'beta', 'Run rollout script', 'accepted', 1000)",
                [],
            )
            .unwrap();
            // 3) Match by receiver bot name ('Operator') with accepted handoff.
            db.execute(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms, deadline_ms)
                 VALUES(9323, 1, 'handoff', 'alpha', 'operator', 'Verify records', 'accepted', 1000, ?1)",
                [now - 1],
            )
            .unwrap();
            // Short 2-char bot name ('Op') must NOT trigger name matching.
            db.execute(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms)
                 VALUES(9324, 1, 'handoff', 'alpha', 'tiny', 'Tiny task', 'accepted', 1000)",
                [],
            )
            .unwrap();

            assert!(is_waiting_in_progress(&db, &t1, now).unwrap());
            assert!(is_waiting_in_progress(&db, &t2, now).unwrap());
            assert!(is_waiting_in_progress(&db, &t3, now).unwrap());

            // Non-delimited substring ('Cooperator') and short name ('Op') do NOT suppress.
            let non_match = create_one(
                &db,
                "alpha",
                Placement {
                    detail: Some("Cooperator and Op mentioned".into()),
                    ..Default::default()
                }
                .into_item("Unrelated".into(), Some("in_progress".into()), None),
                "bot",
                1000,
                None,
            )
            .unwrap()
            .unwrap();
            assert!(!is_waiting_in_progress(&db, &non_match, now).unwrap());
            transition(&db, "alpha", non_match.id, "dismissed", None, None, 1001)
                .unwrap()
                .unwrap();

            // Open handoff matched only by receiver name stops suppressing once deadline_ms <= now.
            db.execute(
                "UPDATE bot_messages SET state='open', deadline_ms=?1 WHERE id=9323",
                [now],
            )
            .unwrap();
            assert!(!is_waiting_in_progress(&db, &t3, now).unwrap());
            // Restore deadline > now so all 3 are suppressed.
            db.execute(
                "UPDATE bot_messages SET deadline_ms=?1 WHERE id=9323",
                [now + 60_000],
            )
            .unwrap();
            assert!(is_waiting_in_progress(&db, &t3, now).unwrap());

            (t1.id, t2.id, t3.id)
        };

        // All 3 in_progress todos are waiting -> zero nudges.
        assert_eq!(tick(&history, now), 0);

        // Resumes immediately once handoff/ask settles to answered / declined / expired / stopped.
        for (msg_id, todo_id, terminal_state) in [
            (9100_i64, todo_by_ref, "answered"),
            (9499_i64, todo_by_msg_id, "declined"),
            (9323_i64, todo_by_name, "expired"),
        ] {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE bot_messages SET state=?1 WHERE id=?2",
                params![terminal_state, msg_id],
            )
            .unwrap();
            let todo = one(&db, "alpha", todo_id).unwrap().unwrap();
            assert!(!is_waiting_in_progress(&db, &todo, now).unwrap());
        }
        // Also verify 'stopped' clears waiting.
        {
            let db = history.db().unwrap();
            db.execute("UPDATE bot_messages SET state='open' WHERE id=9100", [])
                .unwrap();
            let todo = one(&db, "alpha", todo_by_ref).unwrap().unwrap();
            assert!(is_waiting_in_progress(&db, &todo, now).unwrap());
            db.execute("UPDATE bot_messages SET state='stopped' WHERE id=9100", [])
                .unwrap();
            assert!(!is_waiting_in_progress(&db, &todo, now).unwrap());
        }
        // First todo is now eligible and gets nudged immediately.
        assert_eq!(tick(&history, now + 1), 1);
    }

    #[test]
    fn follower_qualified_hash_id_prevents_bare_and_cross_namespace_collisions() {
        // Direct parser assertions for check-in qualifiers.
        for matching in [
            "Waiting on check-in #7",
            "Check-In: #7",
            "checkin #7",
            "checkin-#7",
            "check in #7",
            "check in - #7",
            "check-in#7",
        ] {
            assert!(
                contains_qualified_hash_id(matching, 7, CHECKIN_HASH_QUALIFIERS, None),
                "expected check-in match for {matching:?}"
            );
        }
        for non_matching in [
            "PR #7",
            "Step #7",
            "Issue #7",
            "Waiting (#7)",
            "#7",
            "handoff #7",
            "ask #7",
            "todo #7",
            "mycheckin #7",
            "check-in #70",
        ] {
            assert!(
                !contains_qualified_hash_id(non_matching, 7, CHECKIN_HASH_QUALIFIERS, None),
                "expected no check-in match for {non_matching:?}"
            );
        }

        // Direct parser assertions for message/bot qualifiers.
        for (text, id, receiver) in [
            ("Waiting on handoff #9499", 9499, Some("Beta")),
            ("Hand-Off: #9499", 9499, Some("Beta")),
            ("ask-#9499", 9499, Some("Beta")),
            ("message #9499", 9499, Some("Beta")),
            ("msg - #9499", 9499, Some("Beta")),
            ("Operator #9323", 9323, Some("Operator")),
            ("Operator: #9323", 9323, Some("Operator")),
            ("Op #9324", 9324, Some("Op")),
        ] {
            assert!(
                contains_qualified_hash_id(text, id, MESSAGE_HASH_QUALIFIERS, receiver),
                "expected message match for {text:?}"
            );
        }
        for (text, id, receiver) in [
            ("PR #1", 1, Some("Beta")),
            ("Step #1", 1, Some("Beta")),
            ("Issue #12", 12, Some("Beta")),
            ("task #1", 1, Some("Beta")),
            ("check-in #7", 7, Some("Beta")),
            ("checkin #7", 7, Some("Beta")),
            ("Waiting (#9499)", 9499, Some("Beta")),
            ("Cooperator #9323", 9323, Some("Operator")),
            ("Operator #9323", 9323, Some("Beta")),
            ("handoff #94990", 9499, Some("Beta")),
        ] {
            assert!(
                !contains_qualified_hash_id(text, id, MESSAGE_HASH_QUALIFIERS, receiver),
                "expected no message match for {text:?}"
            );
        }

        // End-to-end DB suppression checks for cross-namespace & bare #<id> non-collisions.
        let (_dir, history) = setup();
        let now = 250_000_i64;
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bots (id, name, agent_name, main, created_ms, updated_ms)
                 VALUES ('operator', 'Operator', 'operator-4', 0, 1000, 1000),
                        ('tiny', 'Op', 'op-5', 0, 1000, 1000);
                 INSERT INTO bot_work(id, started_by, owner, origin, chain, state, started_ms)
                 VALUES(1, 'alpha', 'alpha', 'test', '[\"alpha\"]', 'open', 1000);",
            )
            .unwrap();

            // Active future check-in #7, plus open handoffs #1, #12, #9499, #9323 (Operator), #9324 (Op).
            db.execute(
                "INSERT INTO bot_checkins(id, bot, what, schedule, next_ms, state, enabled, created_ms)
                 VALUES(7, 'alpha', 'Unrelated scheduled check', '{\"kind\":\"once\"}', ?1, 'planned', 1, 1000)",
                [now + 3_600_000],
            )
            .unwrap();
            db.execute_batch(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms) VALUES
                    (1, 1, 'handoff', 'alpha', 'beta', 'Unrelated #1', 'open', 1000),
                    (12, 1, 'ask', 'alpha', 'beta', 'Unrelated #12', 'open', 1000),
                    (9499, 1, 'handoff', 'alpha', 'beta', 'Ship patch', 'open', 1000),
                    (9323, 1, 'handoff', 'alpha', 'operator', 'Verify DNS', 'open', 1000),
                    (9324, 1, 'handoff', 'alpha', 'tiny', 'Quick op check', 'open', 1000);",
            )
            .unwrap();

            let make_todo = |title: &str, detail: &str| {
                create_one(
                    &db,
                    "alpha",
                    Placement {
                        detail: Some(detail.into()),
                        ..Default::default()
                    }
                    .into_item(title.into(), Some("in_progress".into()), None),
                    "bot",
                    1000,
                    None,
                )
                .unwrap()
                .unwrap()
            };

            // Bare PR #1, Step #1, Issue #12, and cross-namespace `handoff #7` (when only check-in #7 exists)
            // must NOT falsely suppress.
            for (title, detail) in [
                ("Merge PR #1", "Review PR #1 comments"),
                ("Run Step #1", "Finish Step #1 verification"),
                ("Triage Issue #12", "Reproduce Issue #12 locally"),
                ("Cross-namespace handoff", "Waiting on handoff #7"),
                ("Bare hash only", "Tracking (#9499) and (#7)"),
            ] {
                let t = make_todo(title, detail);
                assert!(
                    !is_waiting_in_progress(&db, &t, now).unwrap(),
                    "must NOT suppress {title:?} / {detail:?}"
                );
                transition(&db, "alpha", t.id, "dismissed", None, None, 1001)
                    .unwrap()
                    .unwrap();
            }

            // Qualified references DO suppress.
            for (title, detail) in [
                ("Wait check-in", "Waiting on check-in #7"),
                ("Wait handoff", "Waiting on handoff #9499"),
                ("Wait operator", "Waiting on Operator #9323"),
                ("Wait short bot with id", "Waiting on Op #9324"),
            ] {
                let t = make_todo(title, detail);
                assert!(
                    is_waiting_in_progress(&db, &t, now).unwrap(),
                    "MUST suppress {title:?} / {detail:?}"
                );
                transition(&db, "alpha", t.id, "dismissed", None, None, 1001)
                    .unwrap()
                    .unwrap();
            }

            // Reverse cross-namespace check: disable check-in #7 and create open handoff #7 ->
            // `check-in #7` must NOT falsely match handoff #7, while `handoff #7` DOES.
            db.execute("UPDATE bot_checkins SET enabled=0 WHERE id=7", [])
                .unwrap();
            db.execute(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms)
                 VALUES(7, 1, 'handoff', 'alpha', 'beta', 'Do task 7', 'open', 1000)",
                [],
            )
            .unwrap();
            let cross_checkin = make_todo("Cross-namespace check-in", "Waiting on check-in #7");
            assert!(!is_waiting_in_progress(&db, &cross_checkin, now).unwrap());
            let matched_handoff = make_todo("Matched handoff", "Waiting on handoff #7");
            assert!(is_waiting_in_progress(&db, &matched_handoff, now).unwrap());
        }
    }

    #[test]
    fn follower_expired_open_handoff_or_ask_never_suppresses_any_match_branch() {
        let (_dir, history) = setup();
        let now = 260_000_i64;
        let (todo_by_ref, todo_by_handoff_id, todo_by_operator_id) = {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bots (id, name, agent_name, main, created_ms, updated_ms)
                 VALUES ('operator', 'Operator', 'operator-4', 0, 1000, 1000);
                 INSERT INTO bot_work(id, started_by, owner, origin, chain, state, started_ms)
                 VALUES(1, 'alpha', 'alpha', 'test', '[\"alpha\"]', 'open', 1000);",
            )
            .unwrap();

            let t_ref = create(&db, "alpha", "By todo ref", "in_progress", "bot", None, 1000)
                .unwrap()
                .unwrap();
            let t_handoff = create_one(
                &db,
                "alpha",
                Placement {
                    detail: Some("Waiting on handoff #9502".into()),
                    ..Default::default()
                }
                .into_item("By handoff id".into(), Some("in_progress".into()), None),
                "bot",
                1000,
                None,
            )
            .unwrap()
            .unwrap();
            let t_op = create_one(
                &db,
                "alpha",
                Placement {
                    detail: Some("Waiting on Operator #9503".into()),
                    ..Default::default()
                }
                .into_item("By operator id".into(), Some("in_progress".into()), None),
                "bot",
                1000,
                None,
            )
            .unwrap()
            .unwrap();

            // Unaccepted open ask/handoffs with future deadlines -> all 3 suppress.
            db.execute(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms, deadline_ms)
                 VALUES(9501, 1, 'ask', 'alpha', 'beta', ?1, 'open', 1000, ?2)",
                params![format!("Need answer for #todo-{}", t_ref.id), now + 1],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms, deadline_ms)
                 VALUES(9502, 1, 'handoff', 'alpha', 'beta', 'Run script', 'open', 1000, ?1)",
                [now + 1],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms, deadline_ms)
                 VALUES(9503, 1, 'handoff', 'alpha', 'operator', 'Verify DNS', 'open', 1000, ?1)",
                [now + 1],
            )
            .unwrap();

            assert!(is_waiting_in_progress(&db, &t_ref, now).unwrap());
            assert!(is_waiting_in_progress(&db, &t_handoff, now).unwrap());
            assert!(is_waiting_in_progress(&db, &t_op, now).unwrap());

            (t_ref.id, t_handoff.id, t_op.id)
        };

        assert_eq!(tick(&history, now), 0);

        // Once deadline_ms <= now on unaccepted 'open' messages, NONE of the matching branches suppress.
        {
            let db = history.db().unwrap();
            db.execute(
                "UPDATE bot_messages SET deadline_ms=?1 WHERE id IN (9501, 9502, 9503)",
                [now],
            )
            .unwrap();
            for todo_id in [todo_by_ref, todo_by_handoff_id, todo_by_operator_id] {
                let todo = one(&db, "alpha", todo_id).unwrap().unwrap();
                assert!(
                    !is_waiting_in_progress(&db, &todo, now).unwrap(),
                    "expired open handoff/ask must not suppress todo {todo_id}"
                );
            }

            // Accepted handoff with deadline_ms <= now still suppresses.
            db.execute(
                "UPDATE bot_messages SET state='accepted', deadline_ms=?1 WHERE id=9502",
                [now - 5_000],
            )
            .unwrap();
            let todo_accepted = one(&db, "alpha", todo_by_handoff_id).unwrap().unwrap();
            assert!(is_waiting_in_progress(&db, &todo_accepted, now).unwrap());
        }

        // First expired todo (todo_by_ref) is now actionable and nudged immediately.
        assert_eq!(tick(&history, now), 1);
        let nudged: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT todo_id FROM bot_todo_nudges ORDER BY outbox DESC LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(nudged, todo_by_ref);
    }

    #[test]
    fn follower_delivery_ready_drops_pending_nudge_when_todo_becomes_waiting() {
        let (_dir, history) = setup();
        let now = 300_000_i64;
        let todo_id = create(&history.db().unwrap(), "alpha", "Active work", "in_progress", "bot", None, 1000)
            .unwrap()
            .unwrap()
            .id;

        // 1) Pending nudge becomes stale when a linked future check-in is added before typing.
        assert_eq!(tick(&history, now), 1);
        let outbox_1: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE state='pending'", [], |r| r.get(0))
            .unwrap();
        assert!(delivery_ready_at(&history.db().unwrap(), outbox_1, now).unwrap());

        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO bot_checkins(id, bot, what, schedule, next_ms, state, enabled, created_ms)
                 VALUES(801, 'alpha', ?1, '{\"kind\":\"once\"}', ?2, 'planned', 1, ?3)",
                params![format!("Check #todo-{todo_id} later"), now + 3_600_000, now + 1],
            )
            .unwrap();
        assert!(!delivery_ready_at(&history.db().unwrap(), outbox_1, now + 2).unwrap());
        assert_eq!(tick(&history, now + 2), 0);
        assert_eq!(
            history
                .db()
                .unwrap()
                .query_row("SELECT state FROM bot_outbox WHERE id=?1", [outbox_1], |r| r.get::<_, String>(0))
                .unwrap(),
            "dropped"
        );

        // Clear check-in so a second nudge can be queued.
        history
            .db()
            .unwrap()
            .execute("UPDATE bot_checkins SET state='done' WHERE id=801", [])
            .unwrap();
        assert_eq!(tick(&history, now + 10), 1);
        let outbox_2: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE state='pending'", [], |r| r.get(0))
            .unwrap();
        assert!(delivery_ready_at(&history.db().unwrap(), outbox_2, now + 10).unwrap());

        // 2) Pending nudge becomes stale when an outgoing accepted handoff is created before typing.
        history
            .db()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO bot_work(id, started_by, owner, origin, chain, state, started_ms)
                 VALUES(2, 'alpha', 'alpha', 'test', '[\"alpha\"]', 'open', {});
                 INSERT INTO bot_messages(id, work, kind, sender, receiver, text, state, sent_ms)
                 VALUES(9901, 2, 'handoff', 'alpha', 'beta', 'Handle #todo-{todo_id}', 'accepted', {});",
                now + 11,
                now + 11
            ))
            .unwrap();
        assert!(!delivery_ready_at(&history.db().unwrap(), outbox_2, now + 12).unwrap());
        assert_eq!(tick(&history, now + 12), 0);
        assert_eq!(
            history
                .db()
                .unwrap()
                .query_row("SELECT state FROM bot_outbox WHERE id=?1", [outbox_2], |r| r.get::<_, String>(0))
                .unwrap(),
            "dropped"
        );
    }

    #[test]
    fn follower_limits_workspace_bursts_person_then_oldest_idle() {
        let (_dir, history) = setup();
        history.db().unwrap().execute_batch(
            "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('gamma','Gamma','gamma-3',1,1);
             INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms) SELECT id,'Ready','queued','user',1,1 FROM bots;
             INSERT INTO journal(core_id,agent,kind,state,text,at_ms) VALUES
               ('c','alpha-1','reply','received','ok',20000),('c','beta-2','reply','received','ok',10000),
               ('c','gamma-3','reply','received','ok',99999);
             INSERT INTO bot_todo_wakes VALUES('gamma',100000)"
        ).unwrap();
        assert_eq!(tick(&history, 100_000), 2);
        let db = history.db().unwrap();
        let bots = db
            .prepare("SELECT bot FROM bot_outbox ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(bots, ["gamma", "beta"]);
        drop(db);
        assert_eq!(tick(&history, 129_999), 0);
        assert_eq!(tick(&history, 130_000), 1);
    }

    fn deliver_pending(history: &History, at: i64) -> i64 {
        let outbox: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id FROM bot_outbox WHERE state='pending' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        crate::bots::testing::at(history, at, &crate::bots::Settings::default(), |ctx| {
            crate::bots::rules::typed(ctx, outbox)
        });
        outbox
    }

    #[test]
    fn daily_cleanup_fires_once_per_24h_and_updates_timestamp_on_delivery() {
        let (_dir, history) = setup();
        let base = 1_800_000_000_000_i64;
        {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms) VALUES
                    ('alpha','Old review item','in_review','bot',1,1),
                    ('alpha','Stale failure','failed','user',1,1);
                 INSERT INTO journal(core_id,agent,kind,state,text,at_ms)
                 VALUES('c','alpha-1','reply','received','done',{base});"
            ))
            .unwrap();
            assert_eq!(head(&db, "alpha").unwrap(), None);
        }

        // Respects the 60s idle settle window after recent activity.
        assert_eq!(tick(&history, base + CLEANUP_SETTLE_MS - 1), 0);

        // Fires once idle and >= 24h since last cleanup (none yet).
        let enqueue_at = base + CLEANUP_SETTLE_MS;
        assert_eq!(tick(&history, enqueue_at), 1);
        assert_eq!(tick(&history, enqueue_at + 10_000), 0);
        {
            let db = history.db().unwrap();
            let (outbox, text, todo_id): (i64, String, i64) = db
                .query_row(
                    "SELECT o.id, o.text, n.todo_id
                     FROM bot_outbox o JOIN bot_todo_nudges n ON n.outbox=o.id
                     WHERE o.state='pending'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(todo_id, CLEANUP_TODO_ID);
            assert_eq!(text, CLEANUP_PROMPT);
            assert!(crate::core::validate_task(&text).is_ok());
            assert!(delivery_ready(&db, outbox).unwrap());
            // Timestamp is NOT recorded until confirmed delivery.
            assert_eq!(last_cleanup_ms(&db, "alpha").unwrap(), 0);
        }

        // Confirmed delivery records todo_cleanup_ms:<bot> in bot_state.
        let delivered_at = enqueue_at + 5_000;
        let first_outbox = deliver_pending(&history, delivered_at);
        {
            let db = history.db().unwrap();
            assert_eq!(last_cleanup_ms(&db, "alpha").unwrap(), delivered_at);
            let stored: String = db
                .query_row(
                    "SELECT value FROM bot_state WHERE key='todo_cleanup_ms:alpha'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stored, delivered_at.to_string());
        }

        // Does not repeat anywhere within the next 24 hours.
        assert_eq!(tick(&history, delivered_at + 60_000), 0);
        assert_eq!(tick(&history, delivered_at + CLEANUP_INTERVAL_MS - 1), 0);

        // Fires again exactly at 24h after delivery.
        let next_due = delivered_at + CLEANUP_INTERVAL_MS;
        assert_eq!(tick(&history, next_due), 1);
        let second_delivered_at = next_due + 2_000;
        deliver_pending(&history, second_delivered_at);
        assert_eq!(
            last_cleanup_ms(&history.db().unwrap(), "alpha").unwrap(),
            second_delivered_at
        );

        // Replaying an older delivery receipt never moves todo_cleanup_ms backwards.
        delivered(&history.db().unwrap(), first_outbox).unwrap();
        assert_eq!(
            last_cleanup_ms(&history.db().unwrap(), "alpha").unwrap(),
            second_delivered_at
        );
    }

    #[test]
    fn daily_cleanup_skips_bots_with_zero_open_non_helper_todos() {
        let (_dir, history) = setup();
        let now = 1_800_000_000_000_i64;
        // Empty todo list -> never fires.
        assert_eq!(tick(&history, now), 0);

        // Only closed and helper-sourced todos -> still 0 open non-helper todos -> skip.
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms) VALUES
                    ('alpha','Finished','done','bot',1,1),
                    ('alpha','Dropped','dismissed','user',1,1),
                    ('alpha','Helper task','in_progress','helper',1,1),
                    ('alpha','Helper failed','failed','helper',1,1),
                    ('alpha','Helper review','in_review','helper',1,1);",
            )
            .unwrap();
        }
        assert_eq!(tick(&history, now + 100_000), 0);
        assert_eq!(last_cleanup_ms(&history.db().unwrap(), "alpha").unwrap(), 0);

        // If a bot's last open non-helper todo closes before delivery, the pending cleanup drops
        // and does not advance todo_cleanup_ms.
        let item = create(&history.db().unwrap(), "alpha", "Open review", "queued", "bot", None, 1)
            .unwrap()
            .unwrap();
        transition(&history.db().unwrap(), "alpha", item.id, "in_review", None, None, 2)
            .unwrap()
            .unwrap();
        assert_eq!(tick(&history, now + 200_000), 1);
        let outbox: i64 = history
            .db()
            .unwrap()
            .query_row("SELECT id FROM bot_outbox WHERE state='pending'", [], |r| r.get(0))
            .unwrap();
        assert!(delivery_ready(&history.db().unwrap(), outbox).unwrap());
        transition(&history.db().unwrap(), "alpha", item.id, "done", None, None, now + 200_001)
            .unwrap()
            .unwrap();
        assert!(!delivery_ready(&history.db().unwrap(), outbox).unwrap());
        assert_eq!(tick(&history, now + 200_002), 0);
        let db = history.db().unwrap();
        let state: String = db
            .query_row("SELECT state FROM bot_outbox WHERE id=?1", [outbox], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "dropped");
        assert_eq!(last_cleanup_ms(&db, "alpha").unwrap(), 0);
    }

    #[test]
    fn daily_cleanup_prepends_to_actionable_nudge_and_recovers_after_backoff_pause() {
        let (_dir, history) = setup();
        let base = 1_800_000_000_000_i64;
        let ids = plan(
            &history.db().unwrap(),
            serde_json::json!([
                {"key":"parent","title":"Release"},
                {"key":"child","title":"Verify build","parent":"parent"}
            ]),
        )
        .unwrap()
        .keys;

        // First wake combines the daily cleanup reminder with the actionable Todo nudge.
        assert_eq!(tick(&history, base), 1);
        let first_outbox = {
            let db = history.db().unwrap();
            let (id, text, todo_id): (i64, String, i64) = db
                .query_row(
                    "SELECT o.id, o.text, n.todo_id
                     FROM bot_outbox o JOIN bot_todo_nudges n ON n.outbox=o.id",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(todo_id, ids["child"]);
            assert!(text.starts_with(CLEANUP_PROMPT));
            assert!(text.contains(&format!("Continue #todo-{} [queued] Verify build", ids["child"])));
            assert!(text.contains(&format!("Parent #todo-{} Release", ids["parent"])));
            assert!(delivery_ready(&db, id).unwrap());
            id
        };

        // Renaming the parent still invalidates and re-enqueues the combined prompt cleanly.
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_todos SET title='Release v2', updated_ms=?1 WHERE id=?2",
                params![base + 1, ids["parent"]],
            )
            .unwrap();
        assert!(!delivery_ready(&history.db().unwrap(), first_outbox).unwrap());
        assert_eq!(tick(&history, base + 2), 1);

        // Delivering the combined nudge records todo_cleanup_ms so retries within 24h omit cleanup.
        let delivered_1 = base + 10_000;
        deliver_pending(&history, delivered_1);
        assert_eq!(last_cleanup_ms(&history.db().unwrap(), "alpha").unwrap(), delivered_1);

        // Retry #2 (+15m) and Retry #3 (+60m) are normal nudges without the daily cleanup prefix.
        let retry_2 = delivered_1 + 15 * 60_000;
        assert_eq!(tick(&history, retry_2), 1);
        let text_2: String = history
            .db()
            .unwrap()
            .query_row(
                "SELECT text FROM bot_outbox WHERE state='pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!is_cleanup_prompt(&text_2));
        deliver_pending(&history, retry_2);

        let retry_3 = retry_2 + 60 * 60_000;
        assert_eq!(tick(&history, retry_3), 1);
        deliver_pending(&history, retry_3);

        // Regular nudges are now paused (count 3). Nothing fires before 24h after delivered_1.
        assert_eq!(tick(&history, delivered_1 + CLEANUP_INTERVAL_MS - 1), 0);

        // At 24h after delivered_1, standalone daily cleanup fires even though regular nudges paused.
        let day_2 = delivered_1 + CLEANUP_INTERVAL_MS;
        assert_eq!(tick(&history, day_2), 1);
        let (todo_id, text): (i64, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT n.todo_id, o.text FROM bot_outbox o JOIN bot_todo_nudges n ON n.outbox=o.id
                 WHERE o.state='pending'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(todo_id, CLEANUP_TODO_ID);
        assert_eq!(text, CLEANUP_PROMPT);
    }

    #[test]
    fn daily_cleanup_respects_human_first_availability_gates_and_lane_7() {
        let (_dir, history) = setup();
        let now = 1_800_000_000_000_i64;
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms)
                 VALUES('alpha','Awaiting signoff','in_review','bot',1,1);
                 INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms)
                 VALUES(1,'key','c','alpha-1','task','sent','work',1);",
            )
            .unwrap();
        }
        // Every busy, disabled, and human-first gate blocks standalone daily cleanup.
        for guard in [
            "UPDATE bots SET sleeping=1",
            "UPDATE bots SET takes_initiative=0",
            "UPDATE bots SET takes_messages=0",
            "UPDATE bots SET removed_ms=1",
            "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms) VALUES('alpha','note','x','pending',1,9999999999999)",
            "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms) VALUES('alpha','notice','x','typing',1,9999999999999)",
            "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms) VALUES('alpha','c','t',1,1,'p',1)",
            "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms,state) VALUES('alpha','c','t',1,1,'p',1,'delivering')",
            // Asked at `now`.
            "INSERT INTO bot_cards(bot,launch_key,reply,card,question,posted_ms,state,created_ms) VALUES('alpha','key',1,1,'?',1800000000000,'open',1)",
            "INSERT INTO bot_goals(bot,objective,state,step_limit,created_ms,updated_ms) VALUES('alpha','g','running',1,1,1)",
            "INSERT INTO bot_missions(bot,objective,interval_seconds,next_ms,attempt,report_due_ms,created_ms,updated_ms)
                VALUES('alpha','m',1,2,'attempt',3,1,1)",
            "INSERT INTO session_active_task VALUES('key',1,0,1)",
            // Launched at `now`.
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES(2,'h','c','helper','task','sent','help',1800000000000);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES(2,'key','H','easy','code','small')",
        ] {
            crate::bots::testing::at(&history, now, &crate::bots::Settings::default(), |ctx| {
                ctx.db.execute_batch("SAVEPOINT guard")?;
                ctx.db.execute_batch(guard)?;
                assert_eq!(advance(ctx)?, 0, "{guard}");
                ctx.db.execute_batch("ROLLBACK TO guard; RELEASE guard")
            });
        }

        // Once clear, cleanup enqueues on lowest-priority lane 8 (shifted from 7 when commit
        // 2fd09296d inserted STEER mid-turn triggers as lane 1).
        assert_eq!(tick(&history, now), 1);
        let cleanup_outbox: i64 = {
            let db = history.db().unwrap();
            let lane_query = format!(
                "SELECT id, ({}) FROM bot_outbox WHERE state='pending'",
                crate::bots::desk::lane_sql("bot_outbox")
            );
            let (id, lane): (i64, i64) = db
                .query_row(&lane_query, [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(lane, 8);
            id
        };

        // A waiting human message preempts and drops the pending cleanup without setting timestamp.
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms)
                 VALUES('alpha','c','t',1,1,'hi',?1)",
                [now + 1],
            )
            .unwrap();
        assert!(!delivery_ready(&history.db().unwrap(), cleanup_outbox).unwrap());
        assert_eq!(tick(&history, now + 2), 0);
        {
            let db = history.db().unwrap();
            let state: String = db
                .query_row(
                    "SELECT state FROM bot_outbox WHERE id=?1",
                    [cleanup_outbox],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(state, "dropped");
            assert_eq!(last_cleanup_ms(&db, "alpha").unwrap(), 0);
            db.execute("DELETE FROM person_pending", []).unwrap();
        }

        // Restart recovery updates todo_cleanup_ms only when journal confirms sent, not not_sent.
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO bot_todos(bot,title,status,source,created_ms,updated_ms)
                 VALUES('beta','Beta review','in_review','bot',1,1)",
                [],
            )
            .unwrap();
        assert_eq!(tick(&history, now + 10), 2);
        history
            .db()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO journal(id,core_id,agent,kind,state,text,at_ms) VALUES
                    (10,'c','alpha-1','task','sent','cleanup',{}),
                    (11,'c','beta-2','task','not_sent','cleanup',{});
                 UPDATE bot_outbox SET state='typing',task=CASE bot WHEN 'alpha' THEN 10 ELSE 11 END
                 WHERE state='pending'",
                now + 11,
                now + 11
            ))
            .unwrap();
        crate::bots::desk::recover_outbox(&history);
        let db = history.db().unwrap();
        assert!(last_cleanup_ms(&db, "alpha").unwrap() > 0);
        assert_eq!(last_cleanup_ms(&db, "beta").unwrap(), 0);
    }

    #[test]
    fn fleet_keeps_old_done_ancestors_and_deep_descendants() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let created = plan(
            &db,
            serde_json::json!([
                {"key":"parent","title":"Done parent"},
                {"key":"open","title":"Open root","parent":"parent"},
                {"key":"subgroup","title":"Done subgroup","parent":"open"},
                {"key":"leaf","title":"Done leaf","parent":"subgroup"}
            ]),
        ).unwrap();
        for key in ["parent", "subgroup", "leaf"] {
            transition(&db, "alpha", created.keys[key], "done", None, None, 2000)
                .unwrap().unwrap();
        }

        let fleet = collect_fleet(&db, 2001 + DONE_WINDOW_MS).unwrap();
        assert_eq!(
            fleet.into_iter().map(|todo| todo.id).collect::<HashSet<_>>(),
            created.keys.into_values().collect()
        );
    }

    #[test]
    fn grouped_queries_exclude_dismissed_parents_of_open_steps() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let created = plan(
            &db,
            serde_json::json!([
                {"key":"parent","title":"Dismissed parent"},
                {"key":"child","title":"Open child","parent":"parent"}
            ]),
        ).unwrap();
        transition(&db, "alpha", created.keys["parent"], "dismissed", None, None, 2000)
            .unwrap().unwrap();

        let bot = super::super::all(&db).unwrap().into_iter()
            .find(|bot| bot.id == "alpha").unwrap();
        let list = list_text(&db, &bot).unwrap();
        assert_eq!(list, format!("#todo-{} [ready] Open child", created.keys["child"]));
        let fleet = collect_fleet(&db, 2001).unwrap();
        assert_eq!(fleet.len(), 1);
        assert_eq!(fleet[0].id, created.keys["child"]);
    }

    #[test]
    fn visible_plan_completions_preserve_standalone_completion_budget() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let root = create(&db, "alpha", "Open plan", "queued", "user", None, 1000)
            .unwrap().unwrap();
        for i in 0..=DONE_PER_BOT_LIMIT {
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, parent_id, created_ms, updated_ms)
                 VALUES ('alpha', 'Standalone', 'done', 'bot', NULL, 1000, ?1),
                        ('alpha', 'Plan step', 'done', 'bot', ?2, 1000, ?1 + 100)",
                params![1000 + i, root.id],
            ).unwrap();
        }

        let fleet = collect_fleet(&db, 2000).unwrap();
        assert_eq!(fleet.iter().filter(|todo| todo.parent_id == Some(root.id)).count() as i64,
                   DONE_PER_BOT_LIMIT + 1);
        assert_eq!(fleet.iter().filter(|todo| todo.title == "Standalone").count() as i64,
                   DONE_PER_BOT_LIMIT);
    }

    #[test]
    fn todo_list_flags_in_progress_work_nobody_touched_for_a_day() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let now = crate::history::now();
        let day_old = now - STALE_IN_PROGRESS_MS - 60_000;
        let add = |title: &str, status: &str, at: i64| {
            create(&db, "alpha", title, status, "bot", None, at).unwrap().unwrap().id
        };
        let fresh = add("Fresh work", "in_progress", now);
        let old = add("Old work", "in_progress", day_old);
        let planned = add("Old plan", "queued", day_old);
        let bot = super::super::one(&db, "alpha").unwrap().unwrap();
        let list = list_text(&db, &bot).unwrap();
        let lines: Vec<&str> = list.lines().collect();
        assert!(lines.contains(&format!("#todo-{fresh} [in_progress] Fresh work").as_str()), "{list}");
        assert!(lines.contains(&format!("#todo-{old} [in_progress] Old work [untouched 1d]").as_str()), "{list}");
        assert!(lines.contains(&format!("#todo-{planned} [ready] Old plan").as_str()), "{list}");
        assert!(list.contains("1 in_progress for over 24 h without a change"), "{list}");
    }

    #[test]
    fn a_request_of_the_person_is_nudged_before_an_older_untouched_todo() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let old = create(&db, "alpha", "Old backlog", "in_progress", "bot", None, 1000).unwrap().unwrap();
        db.execute(
            "INSERT INTO bot_todos(bot, title, status, source, created_ms, updated_ms, sort_order, external_ref)
             VALUES ('alpha', 'Fix the login', 'in_progress', 'bot', 2000, 2000, 99, 'journal:7')",
            [],
        )
        .unwrap();
        let asked = db.last_insert_rowid();
        assert_eq!(head(&db, "alpha").unwrap(), Some(asked));
        transition(&db, "alpha", asked, "done", None, None, 3000).unwrap().unwrap().unwrap();
        assert_eq!(head(&db, "alpha").unwrap(), Some(old.id));
    }

    #[test]
    fn the_todo_of_a_message_that_was_never_sent_is_taken_back() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let ask = |text: &str, state: &str| -> i64 {
            let task: i64 = db
                .query_row(
                    "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, at_ms)
                     VALUES ('core', 't1', 42, 'alpha-1', 'task', ?1, ?2, 1000) RETURNING id",
                    params![state, text],
                    |r| r.get(0),
                )
                .unwrap();
            super::super::todo_autotrack::track_person_task(&db, "alpha", task, text, 1000).unwrap().unwrap().0
        };
        let expired = ask("Fix the login button in the Mac app", "not_sent");
        let waiting = ask("Send the invoice report to the accountant", "pending");
        let unsure = ask("Rename the beta channel", "start_not_observed");
        assert_eq!(drop_unsent_person_todos(&db).unwrap(), 1);
        assert!(one(&db, "alpha", expired).unwrap().is_none());
        for kept in [waiting, unsure] {
            assert_eq!(one(&db, "alpha", kept).unwrap().unwrap().status, "in_progress");
        }
        assert_eq!(drop_unsent_person_todos(&db).unwrap(), 0);
    }

    #[test]
    fn a_new_server_version_wakes_once_the_bots_whose_todos_it_may_settle() {
        const AT: i64 = 10 * 24 * 60 * 60 * 1_000;
        let (_dir, history) = setup();
        let set = crate::bots::Settings::default();
        let add = |bot: &str, title: &str| {
            create(&history.db().unwrap(), bot, title, "in_progress", "bot", None, AT).unwrap().unwrap().id
        };
        let shipped = add("alpha", "Footer fix is merged, waits for release 0.2.180");
        add("beta", "Write the minutes");
        let note = |version: &str| {
            crate::bots::testing::at(&history, AT, &set, |ctx| note_release(ctx, version))
        };
        assert_eq!(note("0.2.179"), 0, "the first version seen is only noted");
        assert_eq!(note("0.2.178"), 0, "an older server is no upgrade");
        let run = |now: i64| crate::bots::testing::at(&history, now, &set, |ctx| advance_as(ctx, "0.2.180"));
        let checks = || -> Vec<(i64, String, String)> {
            history
                .db()
                .unwrap()
                .prepare("SELECT id, bot, text FROM bot_outbox WHERE text LIKE '%Release check:%'")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        run(AT + 1_000);
        let told = checks();
        assert_eq!(told.len(), 1, "{told:?}");
        let (outbox, bot, text) = &told[0];
        assert_eq!(bot, "alpha");
        assert!(text.contains("upgraded from 0.2.179 to 0.2.180"), "{text}");
        assert!(text.contains(&format!("#todo-{shipped} [in_progress] Footer fix")), "{text}");
        assert!(delivery_ready_at(&history.db().unwrap(), *outbox, AT + 2_000).unwrap());

        crate::bots::testing::at(&history, AT + 3_000, &set, |ctx| crate::bots::rules::typed(ctx, *outbox));
        assert_eq!(saved_state(&history.db().unwrap(), &release_check_key("alpha")).unwrap(), None);
        run(AT + 10 * 60_000);
        assert_eq!(checks().len(), 1, "one check per upgrade");
    }

    #[test]
    fn release_words_and_versions_are_recognized_in_both_languages() {
        for text in ["Waits for the next release", "Czeka na wydanie", "Po wdrożeniu sprawdzić", "Shipped in 0.2.179?"] {
            assert!(mentions_release(text), "{text}");
        }
        for text in ["Write the minutes", "Call 192.168.1.20", "Meeting on 28.12.2026", "Version one"] {
            assert!(!mentions_release(text), "{text}");
        }
    }

    #[test]
    fn list_text_caps_rows_and_fleet_hydrates_dependencies_across_chunks() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let prerequisite = create(&db, "alpha", "Prerequisite", "queued", "user", None, 1000)
            .unwrap().unwrap();
        db.execute(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1)
             INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
             SELECT 'alpha', 'Queued work', 'queued', 'bot', 1000 + n, 1000 FROM seq",
            [FLEET_LIMIT],
        ).unwrap();
        db.execute(
            "INSERT INTO bot_todo_deps (todo_id, depends_on_id)
             SELECT id, ?1 FROM bot_todos WHERE id != ?1",
            [prerequisite.id],
        ).unwrap();

        let bot = super::super::all(&db).unwrap().into_iter()
            .find(|bot| bot.id == "alpha").unwrap();
        let list = list_text(&db, &bot).unwrap();
        assert_eq!(list.lines().count(), LIST_TEXT_LIMIT as usize + 1);
        assert!(list.ends_with(&format!("Todo list truncated to {LIST_TEXT_LIMIT} items.")));
        assert_eq!(list.matches("[blocked by").count(), LIST_TEXT_LIMIT as usize - 1);

        let fleet = collect_fleet(&db, 3000).unwrap();
        assert_eq!(fleet.len(), FLEET_LIMIT as usize);
        assert_eq!(fleet[0].id, prerequisite.id);
        for todo in &fleet[1..] {
            assert_eq!(todo.depends_on, [prerequisite.id]);
            assert_eq!(todo.blocked_by, [prerequisite.id]);
        }
    }

    #[test]
    fn legacy_max_sort_order_allows_automatic_ordering() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms, sort_order)
             VALUES ('alpha', 'Legacy todo', 'queued', 'user', 1000, 1000, ?1)",
            [i64::MAX],
        ).unwrap();
        let todo = create(&db, "alpha", "New todo", "queued", "user", None, 2000)
            .unwrap().unwrap();
        assert_eq!(todo.sort_order, i64::MAX);
    }

    #[test]
    fn waterfall_plan_validates_both_graphs_atomically() {
        use serde_json::json;
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let foreign = create(&db, "beta", "Foreign", "queued", "user", None, 1000)
            .unwrap()
            .unwrap()
            .id;
        let helper = create(&db, "alpha", "Helper", "queued", "helper", None, 1000)
            .unwrap()
            .unwrap()
            .id;
        for items in [
            json!([]),
            json!(vec![json!({"title":"Too many"}); 101]),
            json!([{"title":"Blank key","key":" "}]),
            json!([{"title":"First","key":"x"},{"title":"Duplicate","key":"x"}]),
            json!([{"title":"OK"},{"title":"Missing parent","parent":"missing"}]),
            json!([{"title":"OK"},{"title":"Missing prerequisite","depends_on":[99999]}]),
            json!([{"title":"Foreign parent","parent":foreign}]),
            json!([{"title":"Foreign prerequisite","depends_on":[foreign]}]),
            json!([{"title":"Helper parent","parent":helper}]),
            json!([{"title":"Helper prerequisite","depends_on":[helper]}]),
            json!([{"title":"Parent cycle","key":"x","parent":"y"},{"title":"Parent cycle","key":"y","parent":"x"}]),
            json!([{"title":"Self parent","key":"x","parent":"x"}]),
            json!([{"title":"Dep cycle","key":"x","depends_on":["y"]},{"title":"Dep cycle","key":"y","depends_on":["x"]}]),
            json!([{"title":"Self dep","key":"x","depends_on":["x"]}]),
            json!([{"title":"Root","key":"a"},{"title":"L2","key":"b","parent":"a"},
                   {"title":"L3","key":"c","parent":"b"},{"title":"L4","key":"d","parent":"c"},
                   {"title":"L5","key":"e","parent":"d"}]),
            json!([{"title":"Prerequisite","key":"a"},{"title":"Premature","depends_on":["a"],"status":"in_progress"}]),
        ] {
            assert!(plan(&db, items.clone()).is_err(), "{items}");
            assert!(open(&db, "alpha", false, -1).unwrap().is_empty(), "{items}");
            assert_eq!(
                db.query_row("SELECT count(*) FROM bot_todo_deps", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }

        let created = plan(&db, json!([
            {"key":"render","title":"Render","parent":"scene","depends_on":["voice","voice","stills"]},
            {"key":"scene","title":"Scene 1"},
            {"key":"voice","title":"Voice","parent":"scene"},
            {"key":"stills","title":"Stills","parent":"scene"},
            {"key":"nested","title":"Nested","parent":"voice"},
            {"title":"Fourth level","parent":"nested"}
        ])).unwrap();
        let k = &created.keys;
        assert_eq!(created.todos[0].depends_on, [k["voice"], k["stills"]]);
        assert_eq!(created.todos[0].blocked_by, created.todos[0].depends_on);
        assert!(created.todos[0].is_blocked());
        assert_eq!(created.todos[0].sort_order, 1);
        assert_eq!(created.todos[2].sort_order, 2);
        let existing = plan(
            &db,
            json!([{"title":"Another child","parent":k["scene"],"depends_on":[k["voice"]]}]),
        )
        .unwrap();
        assert_eq!(existing.todos[0].sort_order, 4);

        for (id, change) in [
            (
                k["scene"],
                TodoPatch {
                    parent_id: Some(Some(k["voice"])),
                    ..Default::default()
                },
            ),
            (
                k["voice"],
                TodoPatch {
                    depends_on: Some(vec![k["render"]]),
                    ..Default::default()
                },
            ),
            (
                k["scene"],
                TodoPatch {
                    parent_id: Some(Some(existing.todos[0].id)),
                    ..Default::default()
                },
            ),
        ] {
            assert!(patch(&db, "alpha", id, change, 1100).unwrap().is_err());
        }
        let other_root = plan(&db, json!([{"title":"Another root"}])).unwrap().todos[0].id;
        let too_deep = patch(
            &db,
            "alpha",
            k["scene"],
            TodoPatch {
                parent_id: Some(Some(other_root)),
                ..Default::default()
            },
            1200,
        )
        .unwrap();
        assert!(too_deep.err().unwrap().contains("4 levels"));
        assert_eq!(
            one(&db, "alpha", k["scene"]).unwrap().unwrap().parent_id,
            None
        );
        assert!(
            one(&db, "alpha", k["voice"])
                .unwrap()
                .unwrap()
                .depends_on
                .is_empty()
        );
    }

    #[test]
    fn waterfall_review_force_completion_and_fleet_progress() {
        use serde_json::json;
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let created = plan(
            &db,
            json!([
                {"key":"scene","title":"Scene"},
                {"key":"voice","title":"Voice","parent":"scene"},
                {"key":"stills","title":"Stills","parent":"scene"},
                {"key":"render","title":"Render","depends_on":["voice","stills"]}
            ]),
        )
        .unwrap();
        let k = &created.keys;
        let change = |key, status: &str, detail: Option<&str>, force| {
            patch(
                &db,
                "alpha",
                k[key],
                TodoPatch {
                    status: Some(status.into()),
                    detail: detail.map(str::to_owned),
                    force,
                    ..Default::default()
                },
                2000,
            )
            .unwrap()
        };
        let blocked = change("render", "in_progress", None, false).err().unwrap();
        assert!(blocked.contains(&format!("#todo-{} (Voice)", k["voice"])));
        assert!(blocked.contains(&format!("#todo-{} (Stills)", k["stills"])));
        assert!(blocked.contains("force=true"));
        assert_eq!(
            change("render", "in_progress", None, true)
                .unwrap()
                .unwrap()
                .todo
                .status,
            "in_progress"
        );
        change("render", "queued", None, false).unwrap();
        let review = change("voice", "in_review", Some("Approve the read"), false)
            .unwrap()
            .unwrap();
        assert_eq!(review.todo.status, "in_review");
        assert_eq!(review.todo.detail.as_deref(), Some("Approve the read"));
        assert!(
            change("voice", "done", None, false)
                .unwrap()
                .unwrap()
                .unblocked
                .is_empty()
        );
        let fleet = collect_fleet(&db, 2001 + DONE_WINDOW_MS).unwrap();
        assert!(
            fleet
                .iter()
                .any(|todo| todo.id == k["voice"] && todo.status == "done")
        );
        let still_blocked = fleet.iter().find(|todo| todo.id == k["render"]).unwrap();
        assert_eq!(still_blocked.blocked_by, [k["stills"]]);

        let finished = change("stills", "dismissed", None, false).unwrap().unwrap();
        assert_eq!(
            finished
                .unblocked
                .iter()
                .map(|todo| todo.id)
                .collect::<Vec<_>>(),
            [k["render"]]
        );
        assert_eq!(finished.parent_complete.unwrap().id, k["scene"]);
        assert!(
            change("stills", "dismissed", None, false)
                .unwrap()
                .unwrap()
                .unblocked
                .is_empty()
        );
        let active = plan(&db, json!([{"title":"Use the approved voice","status":"in_progress","depends_on":[k["voice"]]}])).unwrap();
        assert!(active.todos[0].blocked_by.is_empty());
    }

    #[test]
    fn extract_helper_title_strips_markdown_and_truncates_at_120_chars() {
        assert_eq!(
            extract_helper_title("\n\n### Task: Fix scroll jitter in chat view\nMore details below"),
            "Fix scroll jitter in chat view"
        );
        assert_eq!(
            extract_helper_title("- Build release   binary\nsecond line"),
            "Build release binary"
        );
        assert_eq!(extract_helper_title("🚀 Napraw błędy"), "🚀 Napraw błędy");
        assert_eq!(extract_helper_title("Żółć"), "Żółć");
        let long = "a".repeat(200);
        let extracted = extract_helper_title(&long);
        assert_eq!(extracted.chars().count(), HELPER_TITLE_MAX_CHARS);
        assert!(extracted.ends_with('…'));
        assert_eq!(extract_helper_title("   \n\t  "), "Helper task");
    }

    #[test]
    fn crud_transitions_and_sticky_failed_state() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let now_ms = 1_800_000_000_000_i64;

        let queued = create(&db, "alpha", "Ship auto todo queue", "queued", "bot", Some("~15m"), now_ms)
            .unwrap()
            .unwrap();
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.source, "bot");
        assert_eq!(queued.eta.as_deref(), Some("~15m"));
        assert_eq!(queued.completed_ms, None);

        let started = transition(&db, "alpha", queued.id, "in_progress", None, None, now_ms + 1000)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(started.status, "in_progress");
        assert_eq!(started.eta.as_deref(), Some("~15m"));

        let failed = transition(&db, "alpha", queued.id, "failed", Some("Tests timed out"), None, now_ms + 2000)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.detail.as_deref(), Some("Tests timed out"));
        assert_eq!(failed.completed_ms, None);

        // Failed items stay visible in open_for_bot and collect_fleet indefinitely until resolved or dismissed.
        let open_later = collect_fleet(&db, now_ms + 7 * DONE_WINDOW_MS).unwrap();
        assert_eq!(open_later.len(), 1);
        assert_eq!(open_later[0].id, queued.id);
        assert_eq!(open_later[0].status, "failed");

        // Cross-bot isolation: beta cannot transition alpha's todo.
        assert_eq!(
            transition(&db, "beta", queued.id, "done", None, None, now_ms + 3000)
                .unwrap()
                .unwrap(),
            None
        );

        let done = transition(&db, "alpha", queued.id, "done", None, None, now_ms + 3000)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(done.status, "done");
        assert_eq!(done.completed_ms, Some(now_ms + 3000));

        // Done within 24h is returned by collect_fleet, older than 24h is excluded.
        assert_eq!(collect_fleet(&db, now_ms + 4000).unwrap().len(), 1);
        assert!(collect_fleet(&db, now_ms + 3000 + DONE_WINDOW_MS + 1).unwrap().is_empty());

        // Dismissed is always excluded.
        let second = create(&db, "alpha", "Temporary note", "queued", "user", None, now_ms + 5000)
            .unwrap()
            .unwrap();
        let dismissed = transition(&db, "alpha", second.id, "dismissed", None, None, now_ms + 6000)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dismissed.status, "dismissed");
        assert!(!collect_fleet(&db, now_ms + 7000)
            .unwrap()
            .iter()
            .any(|t| t.id == second.id));
    }

    #[test]
    fn fleet_collection_caps_done_per_bot_at_50_and_excludes_removed_bots() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let now_ms = 1_800_000_000_000_i64;

        for i in 0..55 {
            let todo = create(
                &db,
                "alpha",
                &format!("Task {i}"),
                "queued",
                "bot",
                None,
                now_ms + i,
            )
            .unwrap()
            .unwrap();
            transition(&db, "alpha", todo.id, "done", None, None, now_ms + 100 + i)
                .unwrap()
                .unwrap();
        }
        // Removed bot todo directly inserted should be excluded.
        db.execute(
            "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
             VALUES ('gone', 'Ghost task', 'queued', 'user', ?1, ?1)",
            [now_ms],
        )
        .unwrap();

        let fleet = collect_fleet(&db, now_ms + 500).unwrap();
        assert_eq!(fleet.len(), 50);
        assert!(
            fleet
                .iter()
                .all(|t| t.bot_id == "alpha" && t.status == "done")
        );
        // Newest 50 kept (Task 54 down to Task 5).
        assert_eq!(fleet[0].title, "Task 54");
        assert_eq!(fleet[49].title, "Task 5");
    }

    #[test]
    fn helper_todos_look_up_journal_entries_by_launch_id() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let mut plan = db.prepare(&format!("EXPLAIN QUERY PLAN {HELPER_TODO_CANDIDATES}")).unwrap();
        let steps = plan
            .query_map(["core"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(steps.iter().any(|s| s.contains("SEARCH j USING INTEGER PRIMARY KEY")), "{steps:?}");
    }

    #[test]
    fn todo_tick_queries_use_indexed_plans_without_outbox_or_todo_scans() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        let recent_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {RECENT_TODO_NUDGES_SQL}"))
            .unwrap()
            .query_map([1_000_i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            recent_steps
                .first()
                .is_some_and(|s| s.contains("todo_nudges_time")),
            "recent todo nudges must drive from todo_nudges_time: {recent_steps:?}"
        );
        assert!(
            !recent_steps.iter().any(|s| s.contains("bot_outbox_by_state")),
            "recent todo nudges must never scan bot_outbox_by_state: {recent_steps:?}"
        );

        let unsent_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {DROP_UNSENT_PERSON_TODOS_SQL}"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            unsent_steps.iter().any(|s| s.contains("bot_todos_unsent_person")),
            "drop_unsent_person_todos must use partial index bot_todos_unsent_person: {unsent_steps:?}"
        );

        let failed_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {SWEEP_FAILED_HELPERS_SQL}"))
            .unwrap()
            .query_map([1_000_i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            failed_steps.iter().any(|s| s.contains("bot_todos_failed_helpers")),
            "sweep_failed_helpers must use partial index bot_todos_failed_helpers: {failed_steps:?}"
        );

        let avail_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {BOT_AVAILABLE_SQL}"))
            .unwrap()
            .query_map(params!["alpha", Option::<i64>::None, 1_000_i64, 1_000_i64], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            avail_steps.iter().any(|s| s.contains("bot_todos_helper_launch_open")),
            "available() must drive open helper todos from bot_todos_helper_launch_open: {avail_steps:?}"
        );
        assert!(
            avail_steps
                .iter()
                .filter(|s| s.contains("COVERING INDEX journal_tasks_by_time_session"))
                .count()
                >= 2,
            "available() must drive recent helper candidates from covering index journal_tasks_by_time_session: {avail_steps:?}"
        );
        assert!(
            avail_steps.iter().any(|s| s.contains("journal_session_launches")),
            "available() must resolve recent session launches via journal_session_launches: {avail_steps:?}"
        );
        assert!(
            !avail_steps.iter().any(|s| s.contains("by_kind")),
            "available() must never fall back to scanning journal by_kind: {avail_steps:?}"
        );

        let progress_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {BOT_PROGRESS}"))
            .unwrap()
            .query_map(["alpha"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            progress_steps
                .iter()
                .any(|s| s.contains("COVERING INDEX journal_agent_launches")),
            "progress() must read agent launches from covering index journal_agent_launches: {progress_steps:?}"
        );

        let wait_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {}", crate::bots::todo_waits::BRING_BACK_ENDED_SQL))
            .unwrap()
            .query_map([1_000_i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            wait_steps.first().is_some_and(|s| s.contains("SCAN w")),
            "todo_waits::bring_back must drive from bot_todo_waits instead of scanning bot_todos: {wait_steps:?}"
        );

        let text_q_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {}", crate::bots::text_question::PERSON_WROTE_SQL))
            .unwrap()
            .query_map(params!["alpha-1", 0_i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            text_q_steps
                .iter()
                .any(|s| s.contains("COVERING INDEX journal_agent_launches")),
            "text_question::person_wrote must resolve launches from covering index journal_agent_launches: {text_q_steps:?}"
        );

        let used_up_steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {USED_UP_TODOS_SQL}"))
            .unwrap()
            .query_map(params!["alpha", WAKES_PER_TODO], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            used_up_steps
                .first()
                .is_some_and(|s| s.contains("todo_nudges_bot")),
            "used_up() must drive from todo_nudges_bot: {used_up_steps:?}"
        );
    }

    #[test]
    fn available_holds_bot_for_followup_task_sent_to_older_helper_session() {
        const NOW: i64 = 1_800_000_000_000;
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let old = NOW - 3 * HELPER_HOLD_MS;
        // Helper launched 3 days ago and answered back then, then received a follow-up task 1 minute ago
        // in the same session (no open helper todo). Must still hold the parent bot until answered.
        db.execute_batch(&format!(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (1,'parent','c','p1',1,'alpha-1','task','sent','work',1),
                (2,'helper-k','c','h1',2,'helper','task','sent','initial',{old});
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                VALUES(2,'parent','H','easy','code','small');
             INSERT INTO journal(id,reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (3,'helper-k','c','h1',2,'helper','reply','received','first answer',{old});
             INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (4,'c','h1',2,'helper','task','sent','followup', {});",
            NOW - 60_000
        ))
        .unwrap();
        assert!(!available(&db, "alpha", None, NOW, false).unwrap());
        // Once the follow-up is answered, the bot is available again.
        db.execute(
            "INSERT INTO journal(id,reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(5,'helper-k','c','h1',2,'helper','reply','received','followup answer',?1)",
            [NOW - 1_000],
        )
        .unwrap();
        assert!(available(&db, "alpha", None, NOW, false).unwrap());
    }

    #[test]
    fn helper_todos_use_the_latest_boundary_when_an_older_answer_replays() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES
                (10,'parent-key','core','alpha-1','task','sent','parent',1),
                (11,'helper-key','core','helper','task','sent','assignment',2);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                VALUES(11,'parent-key','helper','easy','code','small');"
        ).unwrap();
        on_helper_started(&db, "parent-key", 11, "helper", "assignment", 3).unwrap().unwrap();
        db.execute(
            "INSERT INTO journal(id,reply_for,core_id,agent,kind,state,text,detail,at_ms) VALUES
                (12,'helper-key','core','helper','reply','received','stopped',?1,4),
                (13,'helper-key','core','helper','reply','received','older','Codex',5)",
            [crate::helpers::STOPPED_SOURCE],
        ).unwrap();
        db.execute("INSERT INTO journal_reply_boundaries VALUES(13,11)", []).unwrap();
        assert_eq!(reconcile_gone_helpers(&db, vec![(11, "helper-key".into())], &[], 6).unwrap(), 1);
        let status: String = db.query_row(
            "SELECT status FROM bot_todos WHERE helper_launch=11", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(status, "failed");
    }

    #[test]
    fn a_collected_todo_keeps_naming_its_results_when_it_is_started() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let (id, _) = add_passive_todo(&db, "alpha", "Check 2 results", "Results are in /x.md.", 1000, |_| "b".into()).unwrap();
        for status in ["in_progress", "queued", "in_progress"] {
            let todo = transition(&db, "alpha", id, status, None, None, 2000).unwrap().unwrap().unwrap();
            assert_eq!(todo.detail.as_deref(), Some("Results are in /x.md."), "{status}");
        }
        let done = transition(&db, "alpha", id, "done", None, None, 3000).unwrap().unwrap().unwrap();
        assert_eq!(done.detail, None);
    }

    #[test]
    fn a_todo_reopened_after_the_helpers_answer_is_not_settled_by_that_answer_again() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES
                (10,'parent-key','core','alpha-1','task','sent','parent',1000),
                (11,'wt-key','core','wt','task','sent','Fix it',2000),
                (12,'plain-key','core','plain','task','sent','Look it up',2000);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                (11,'parent-key','wt','hard','code','big'),
                (12,'parent-key','plain','easy','code','small');
             INSERT INTO helper_worktrees(launch,repo,dir,branch,created_ms)
                VALUES(11,'/repo','wt-aaa','feat/x',2000);",
        ).unwrap();
        let wt = on_helper_started(&db, "parent-key", 11, "wt", "Fix it", 2000).unwrap().unwrap();
        let plain = on_helper_started(&db, "parent-key", 12, "plain", "Look it up", 2000).unwrap().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,reply_for,core_id,agent,kind,state,text,detail,at_ms) VALUES
                (13,'wt-key','core','wt','reply','received','Done','Codex',3000),
                (14,'plain-key','core','plain','reply','received','Found','Codex',3000);
             INSERT INTO journal_reply_boundaries VALUES(13,11),(14,12);",
        ).unwrap();
        let sweep = |at| {
            reconcile_gone_helpers(&db, vec![(11, "wt-key".into()), (12, "plain-key".into())], &[], at).unwrap()
        };
        let state = |id| {
            let t = one(&db, "alpha", id).unwrap().unwrap();
            (t.status, t.detail.unwrap_or_default())
        };

        // A missed answer is still settled, as before.
        assert_eq!(sweep(4000), 2);
        assert_eq!(state(wt), ("in_review".into(), REVIEW_AWAITING_DETAIL.into()));
        assert_eq!(state(plain).0, "done");

        // Opened again afterwards: the same old answer settles neither, however often it runs.
        db.execute(
            "UPDATE bot_todos SET status='in_progress', detail=?1, updated_ms=5000, completed_ms=NULL",
            [REVIEW_CONCERNS_DETAIL],
        ).unwrap();
        for at in [6000, 7000] {
            assert_eq!(sweep(at), 0);
        }
        assert_eq!(state(wt), ("in_progress".into(), REVIEW_CONCERNS_DETAIL.into()));
        assert_eq!(state(plain).0, "in_progress");

        // Rows an earlier version already put back: only the untouched one is opened again.
        db.execute(
            "INSERT INTO bot_todo_status_cleanups(todo_id,batch,prev_status,new_status,prev_detail,prev_updated_ms,reason,cleaned_ms)
             VALUES(?1,'b','in_review','in_progress',?2,3000,'review_concerns',5000)",
            params![wt, REVIEW_CONCERNS_DETAIL],
        ).unwrap();
        db.execute(
            "UPDATE bot_todos SET status='in_review', detail=?2, updated_ms=5020 WHERE id=?1",
            params![wt, REVIEW_AWAITING_DETAIL],
        ).unwrap();
        assert!(cleanup_helper_restore_reopened(&db, "other", 8000).unwrap().is_empty());
        assert_eq!(cleanup_helper_restore_reopened(&db, "b", 8000).unwrap(), vec![wt]);
        assert_eq!(state(wt), ("in_progress".into(), REVIEW_CONCERNS_DETAIL.into()));
        assert!(cleanup_helper_restore_reopened(&db, "b", 8001).unwrap().is_empty());
        assert_eq!(sweep(9000), 0);
        assert_eq!(state(wt).0, "in_progress");
        // The batch can still be undone for it.
        assert_eq!(cleanup_helper_in_review_undo(&db, "b").unwrap().restored, 1);
        assert_eq!(state(wt).0, "in_review");
    }

    #[test]
    fn helper_todos_only_reconcile_launches_visible_before_the_terminal_snapshot() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms) VALUES
                (10,'parent-key','core','alpha-1','task','sent','parent',1),
                (11,'lost-key','core','lost','task','unconfirmed','lost',2),
                (12,'new-key','core','new','task','pending','new',3),
                (13,'live-key','core','live','task','unconfirmed','live',4);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                (11,'parent-key','lost','easy','code','small'),
                (12,'parent-key','new','easy','code','small'),
                (13,'parent-key','live','easy','code','small');"
        ).unwrap();
        for (launch, name) in [(11, "lost"), (12, "new"), (13, "live")] {
            on_helper_started(&db, "parent-key", launch, name, name, 5).unwrap().unwrap();
        }
        let agents = [serde_json::from_value(serde_json::json!({
            "address":"t3", "created_ms":3, "state":"live", "labels":{"swarmhub.launch":"live-key"}
        })).unwrap()];
        let candidates = helper_todo_candidates(&db, "core").unwrap();
        // The second helper gets its receipt after Core snapshots its list.
        db.execute("UPDATE journal SET address='t2',created_ms=2,state='sent' WHERE id=12", []).unwrap();
        reconcile_gone_helpers(&db, candidates, &agents, 10).unwrap();
        let status = |id: i64| db.query_row(
            "SELECT status FROM bot_todos WHERE helper_launch=?1", [id], |r| r.get::<_, String>(0),
        ).unwrap();
        assert_eq!((status(11), status(12), status(13)),
                   ("failed".into(), "in_progress".into(), "in_progress".into()));
    }

    #[test]
    fn helper_auto_tracking_transitions_done_vs_sticky_failed() {
        let (_dir, history) = setup();
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (10, 'parent-key', 'core', 't1', 100, 'alpha-1', 'task', 'sent', 'parent', 1000),
                        (11, 'helper-ok', 'core', 't2', 200, 'fix-ok-t1', 'task', 'sent', 'Fix login bug', 2000),
                        (12, 'helper-fail', 'core', 't3', 300, 'fix-fail-t1', 'task', 'sent', 'Run flaky suite', 3000);
                 INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
                 VALUES (11, 'parent-key', 'fix-ok', 'easy', 'code', 'small'),
                        (12, 'parent-key', 'fix-fail', 'hard', 'code', 'big');",
            )
            .unwrap();
            let id_ok = on_helper_started(&db, "parent-key", 11, "fix-ok", "Fix login bug", 2000)
                .unwrap()
                .unwrap();
            let id_fail = on_helper_started(&db, "parent-key", 12, "fix-fail", "Run flaky suite", 3000)
                .unwrap()
                .unwrap();
            assert_ne!(id_ok, id_fail);
            // Duplicate call is idempotent.
            assert_eq!(
                on_helper_started(&db, "parent-key", 11, "fix-ok", "Fix login bug", 2500).unwrap(),
                Some(id_ok)
            );
        }

        // Clean reply via publish_reply auto-marks helper-ok as done!
        assert!(crate::history::publish_reply(history.file(), "helper-ok", "Codex", "Fixed!", None).unwrap());
        // Timeout/close failure marks helper-fail as sticky failed!
        {
            let db = history.db().unwrap();
            assert!(on_helper_failed_by_key(&db, "helper-fail", &timeout_failure_detail(1800), 5000).unwrap());
            // A subsequent clean reply check won't silently overwrite failed state.
            assert!(!on_helper_replied(&db, "helper-fail", "Late reply", 6000).unwrap());

            assert!(collect_fleet(&db, 7000).unwrap().is_empty());
            let failed = open_for_bot(&db, "alpha").unwrap().pop().unwrap();
            assert_eq!(failed.status, "failed");
            assert_eq!(failed.detail.as_deref(), Some("Timed out after 30m without answering"));
            let completed: Option<i64> = db.query_row(
                "SELECT completed_ms FROM bot_todos WHERE helper_launch = 11 AND status = 'done'",
                [], |row| row.get(0),
            ).unwrap();
            assert!(completed.is_some());
        }
    }

    #[test]
    fn parse_review_verdict_handles_plain_markdown_and_verdict_prefix() {
        assert_eq!(parse_review_verdict("PASS\nLooks clean."), Some(ReviewVerdict::Pass));
        assert_eq!(parse_review_verdict("\n  **PASS** — safe to merge"), Some(ReviewVerdict::Pass));
        assert_eq!(parse_review_verdict("## CONCERNS\n1. Check edge case"), Some(ReviewVerdict::Concerns));
        assert_eq!(parse_review_verdict("Verdict: FAIL\nBroken test at foo.rs:12"), Some(ReviewVerdict::Fail));
        assert_eq!(parse_review_verdict("fail: sql injection"), Some(ReviewVerdict::Fail));
        assert_eq!(parse_review_verdict("Looking at the diff now..."), None);
        assert_eq!(parse_review_verdict("   \n\t "), None);
    }

    #[test]
    fn worktree_helper_enters_in_review_and_linked_review_verdicts_drive_signoff() {
        let (_dir, history) = setup();
        let repo = "/Users/dev/swarmhub";
        let wt_pass_dir = "fix-scroll-aaa111";
        let wt_concerns_dir = "fix-cache-bbb222";
        let wt_fail_dir = "fix-auth-ccc333";
        let wt_other_bot_dir = "beta-task-ddd444";

        let (todo_pass, todo_concerns, todo_fail, todo_beta);
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (10, 'alpha-parent', 'core', 't1', 100, 'alpha-1', 'task', 'sent', 'parent', 1000),
                        (11, 'wt-pass', 'core', 't2', 200, 'fix-scroll-t1', 'task', 'sent', 'Fix smooth scroll', 2000),
                        (12, 'wt-concerns', 'core', 't3', 300, 'fix-cache-t1', 'task', 'sent', 'Fix cache invalidation', 3000),
                        (13, 'wt-fail', 'core', 't4', 400, 'fix-auth-t1', 'task', 'sent', 'Fix auth redirect', 4000),
                        (14, 'rev-pass', 'core', 't5', 500, 'rev-pass-t1', 'task', 'sent', 'Review diff', 5000),
                        (15, 'rev-concerns', 'core', 't6', 600, 'rev-concerns-t1', 'task', 'sent', 'Review diff', 6000),
                        (16, 'rev-fail', 'core', 't7', 700, 'rev-fail-t1', 'task', 'sent', 'Review diff', 7000),
                        (17, 'rev-fail-retry', 'core', 't10', 750, 'rev-fail-retry-t1', 'task', 'sent', 'Review diff retry', 7500),
                        (20, 'beta-parent', 'core', 't8', 800, 'beta-2', 'task', 'sent', 'parent', 8000),
                        (21, 'wt-beta', 'core', 't9', 900, 'beta-task-t8', 'task', 'sent', 'Beta worktree task', 9000);
                 INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
                 VALUES (11, 'alpha-parent', 'fix-scroll', 'medium', 'code', 'big'),
                        (12, 'alpha-parent', 'fix-cache', 'medium', 'code', 'big'),
                        (13, 'alpha-parent', 'fix-auth', 'hard', 'code', 'big'),
                        (14, 'alpha-parent', 'rev-pass', 'easy', 'code', 'small'),
                        (15, 'alpha-parent', 'rev-concerns', 'easy', 'code', 'small'),
                        (16, 'alpha-parent', 'rev-fail', 'easy', 'code', 'small'),
                        (17, 'alpha-parent', 'rev-fail-retry', 'easy', 'code', 'small'),
                        (21, 'beta-parent', 'beta-task', 'medium', 'code', 'big');",
            )
            .unwrap();

            for (launch, dir, branch) in [
                (11, wt_pass_dir, "feat/fix-scroll"),
                (12, wt_concerns_dir, "feat/fix-cache"),
                (13, wt_fail_dir, "feat/fix-auth"),
                (21, wt_other_bot_dir, "feat/fix-scroll"),
            ] {
                db.execute(
                    "INSERT INTO helper_worktrees (launch, repo, dir, branch, created_ms)
                     VALUES (?1, ?2, ?3, ?4, 1000)",
                    params![launch, repo, dir, branch],
                )
                .unwrap();
            }

            // Register review metadata (review_helper + review_check + review_dir) in bot_state.
            for (key, fp, folder) in [
                (
                    "rev-pass",
                    "v2 head=abc123 ref=refs/heads/feat/fix-scroll tree=00ff",
                    format!("{repo}/.swarmhub-worktrees/{wt_pass_dir}"),
                ),
                (
                    "rev-concerns",
                    "v2 head=def456 ref=refs/heads/feat/fix-cache tree=11ee",
                    // Matches via repo top + branch ref!
                    repo.to_owned(),
                ),
                (
                    "rev-fail",
                    "v2 head=ghi789 ref=refs/heads/feat/fix-auth tree=22dd",
                    format!("{repo}/.swarmhub-worktrees/{wt_fail_dir}/HerdrWorkspace"),
                ),
                (
                    "rev-fail-retry",
                    "v2 head=jkl012 ref=refs/heads/feat/fix-auth tree=33cc",
                    format!("{repo}/.swarmhub-worktrees/{wt_fail_dir}"),
                ),
            ] {
                db.execute(
                    "INSERT INTO bot_state (key, value) VALUES (?1, '1')",
                    [format!("review_helper:{key}")],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO bot_state (key, value) VALUES (?1, ?2)",
                    params![format!("review_check:{key}"), fp],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO bot_state (key, value) VALUES (?1, ?2)",
                    params![format!("review_dir:{key}"), folder],
                )
                .unwrap();
            }

            todo_pass = on_helper_started(&db, "alpha-parent", 11, "fix-scroll", "Fix smooth scroll", 2000)
                .unwrap()
                .unwrap();
            todo_concerns = on_helper_started(&db, "alpha-parent", 12, "fix-cache", "Fix cache invalidation", 3000)
                .unwrap()
                .unwrap();
            todo_fail = on_helper_started(&db, "alpha-parent", 13, "fix-auth", "Fix auth redirect", 4000)
                .unwrap()
                .unwrap();
            todo_beta = on_helper_started(&db, "beta-parent", 21, "beta-task", "Beta worktree task", 9000)
                .unwrap()
                .unwrap();
        }

        // 1. Worktree helpers finishing cleanly move to `in_review` ("Awaiting review"), NOT `done`.
        for key in ["wt-pass", "wt-concerns", "wt-fail", "wt-beta"] {
            assert!(crate::history::publish_reply(history.file(), key, "Codex", "Committed fix.", None).unwrap());
        }
        {
            let db = history.db().unwrap();
            for (bot, id) in [
                ("alpha", todo_pass),
                ("alpha", todo_concerns),
                ("alpha", todo_fail),
                ("beta", todo_beta),
            ] {
                let todo = one(&db, bot, id).unwrap().unwrap();
                assert_eq!(todo.status, "in_review");
                assert_eq!(todo.detail.as_deref(), Some("Awaiting review"));
                assert_eq!(todo.completed_ms, None);
            }
        }

        // 2. Linked --review PASS auto-closes alpha's todo_pass to `done` (and never touches beta's todo!).
        assert!(crate::history::publish_reply(
            history.file(),
            "rev-pass",
            "Claude",
            "PASS\nClean diff, tests pass.",
            None
        )
        .unwrap());

        // 3. Linked --review CONCERNS keeps alpha's todo_concerns in `in_review` with detail.
        assert!(crate::history::publish_reply(
            history.file(),
            "rev-concerns",
            "Claude",
            "**CONCERNS**\nMissing null check at cache.rs:42",
            None
        )
        .unwrap());

        // 4. Linked --review FAIL transitions alpha's todo_fail to sticky `failed`.
        assert!(crate::history::publish_reply(
            history.file(),
            "rev-fail",
            "Claude",
            "FAIL\nAuth bypass at auth.rs:19",
            None
        )
        .unwrap());

        {
            let db = history.db().unwrap();
            let pass = one(&db, "alpha", todo_pass).unwrap().unwrap();
            assert_eq!(pass.status, "done");
            assert_eq!(pass.detail.as_deref(), Some("Verified by review (PASS)"));
            assert!(pass.completed_ms.is_some());

            let concerns = one(&db, "alpha", todo_concerns).unwrap().unwrap();
            assert_eq!(concerns.status, "in_progress");
            assert_eq!(concerns.detail.as_deref(), Some("Review CONCERNS — fix & verify"));
            assert_eq!(concerns.completed_ms, None);

            let fail = one(&db, "alpha", todo_fail).unwrap().unwrap();
            assert_eq!(fail.status, "failed");
            assert_eq!(fail.detail.as_deref(), Some("Review FAIL — needs fixes"));
            assert_eq!(fail.completed_ms, None);

            // Cross-bot isolation: beta's worktree todo is untouched by alpha's review.
            let beta = one(&db, "beta", todo_beta).unwrap().unwrap();
            assert_eq!(beta.status, "in_review");
            assert_eq!(beta.detail.as_deref(), Some("Awaiting review"));

            // Priority order in open_for_bot for alpha: failed -> in_progress.
            let alpha_open = open_for_bot(&db, "alpha").unwrap();
            assert_eq!(alpha_open.len(), 2);
            assert_eq!(alpha_open[0].status, "failed");
            assert_eq!(alpha_open[1].status, "in_progress");

            // Parent bot or user can still explicitly close `in_review` with `done` anytime;
            // clearing stale prior detail when no new explicit detail is supplied.
            let closed = transition(&db, "alpha", todo_concerns, "done", None, None, 20_000)
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(closed.status, "done");
            assert_eq!(closed.detail, None);
            assert_eq!(closed.completed_ms, Some(20_000));

            // Sending a follow-up to an `in_review` helper reopens it to `in_progress`.
            assert!(on_helper_reopened(&db, "wt-beta", 21_000).unwrap());
            let reopened = one(&db, "beta", todo_beta).unwrap().unwrap();
            assert_eq!(reopened.status, "in_progress");
            assert_eq!(reopened.detail, None);
        }

        // 5. Re-reviewing the fixed FAIL branch with PASS auto-closes the review-failed todo to `done`.
        assert!(crate::history::publish_reply(
            history.file(),
            "rev-fail-retry",
            "Claude",
            "PASS\nAuth redirect issue fixed.",
            None
        )
        .unwrap());
        {
            let db = history.db().unwrap();
            let retried = one(&db, "alpha", todo_fail).unwrap().unwrap();
            assert_eq!(retried.status, "done");
            assert_eq!(retried.detail.as_deref(), Some("Verified by review (PASS)"));
            assert!(retried.completed_ms.is_some());
        }
    }

    #[test]
    fn extract_helper_title_masks_secrets() {
        let secret = concat!("gh", "p_", "123456789012345678901234567890123456");
        let extracted = extract_helper_title(&format!("Fix auth using {secret} now"));
        assert!(!extracted.contains(secret));
        assert!(extracted.contains("[secret hidden:"));
    }

    #[test]
    fn create_rejects_unknown_or_removed_bot_without_orphan_row() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let err = create(&db, "missing-bot", "Orphan check", "queued", "user", None, 1000)
            .unwrap()
            .unwrap_err();
        assert_eq!(err, "This bot is no longer registered.");
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM bot_todos WHERE bot = 'missing-bot'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn transition_to_done_or_dismissed_clears_stale_detail_unless_explicit() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let created = create(&db, "alpha", "Verify fix", "queued", "user", None, 1000)
            .unwrap()
            .unwrap();
        let failed = transition(&db, "alpha", created.id, "failed", Some("Tests failed"), None, 2000)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(failed.detail.as_deref(), Some("Tests failed"));

        let done = transition(&db, "alpha", created.id, "done", None, None, 3000)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(done.detail, None);

        let failed_again = transition(&db, "alpha", created.id, "failed", Some("Flaky"), None, 4000)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(failed_again.detail.as_deref(), Some("Flaky"));

        let dismissed = transition(&db, "alpha", created.id, "dismissed", None, None, 5000)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dismissed.detail, None);
    }

    #[test]
    fn apply_review_verdict_does_not_match_unrelated_repo_checkout_by_branch_alone() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal (id, launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES (10, 'alpha-parent', 'core', 't1', 100, 'alpha-1', 'task', 'sent', 'parent', 1000),
                    (11, 'wt-alpha', 'core', 't2', 200, 'fix-t1', 'task', 'sent', 'Fix bug', 2000),
                    (12, 'rev-other-repo', 'core', 't3', 300, 'rev-t1', 'task', 'sent', 'Review other', 3000);
             INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (11, 'alpha-parent', 'fix-bug', 'medium', 'code', 'big'),
                    (12, 'alpha-parent', 'rev-other', 'easy', 'code', 'small');
             INSERT INTO helper_worktrees (launch, repo, dir, branch, created_ms)
             VALUES (11, '/Users/dev/repo-a', 'fix-bug-aaa', 'feat/shared-name', 1000);
             INSERT INTO bot_state (key, value)
             VALUES ('review_helper:rev-other-repo', '1'),
                    ('review_check:rev-other-repo', 'v2 head=abc ref=refs/heads/feat/shared-name tree=00ff'),
                    ('review_dir:rev-other-repo', '/Users/dev/repo-b');",
        )
        .unwrap();

        let todo_id = on_helper_started(&db, "alpha-parent", 11, "fix-bug", "Fix bug", 2000)
            .unwrap()
            .unwrap();
        assert!(on_helper_replied(&db, "wt-alpha", "Done", 3000).unwrap());
        assert!(!on_helper_replied(&db, "rev-other-repo", "PASS\nLooks good.", 4000).unwrap());

        let todo = one(&db, "alpha", todo_id).unwrap().unwrap();
        assert_eq!(todo.status, "in_review");
        assert_eq!(todo.detail.as_deref(), Some("Awaiting review"));
    }

    #[test]
    fn handoff_accept_auto_creates_in_progress_todo_with_sender_summary_and_truncation() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let secret = concat!("gh", "p_", "123456789012345678901234567890123456");
        let long_tail = "x".repeat(260);
        let task = format!(
            "\n# Task: Fix Browser Box login with {secret} and {long_tail}\nSecond line details."
        );

        let created = on_handoff_accepted(&db, "alpha", 42, "Jarvis", &task, 10_000)
            .unwrap()
            .expect("handoff accept should auto-create a todo");
        assert_eq!(created.bot_id, "alpha");
        assert_eq!(created.status, "in_progress");
        assert_eq!(created.source, "bot");
        assert!(created.title.starts_with("Handoff #42 (Jarvis): Fix Browser Box login"));
        assert!(created.title.chars().count() <= HANDOFF_TITLE_MAX_CHARS);
        assert!(!created.title.contains(secret));
        let detail = created.detail.as_deref().expect("detail should carry handoff marker");
        assert!(detail.contains("handoff_id=42"));
        assert!(!detail.contains(secret));

        let open_items = open(&db, "alpha", false, 50).unwrap();
        assert_eq!(open_items.len(), 1);
        assert_eq!(open_items[0].id, created.id);
        let fleet = collect_fleet(&db, 10_000).unwrap();
        assert!(fleet.iter().any(|t| t.id == created.id && t.status == "in_progress"));
    }

    #[test]
    fn handoff_accept_dedups_and_promotes_existing_open_todo_without_false_matches() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        // Unrelated todos that contain bare #42, non-handoff prefixes, URL fragments, user todos, or #420.
        let pr = create(&db, "alpha", "Fix PR #42 build", "queued", "bot", None, 1000)
            .unwrap()
            .unwrap();
        let todo_ref = create(&db, "alpha", "Check #todo-42 status", "queued", "bot", None, 1001)
            .unwrap()
            .unwrap();
        let other_id = create(&db, "alpha", "Handoff #420 (Jarvis): Other work", "queued", "bot", None, 1002)
            .unwrap()
            .unwrap();
        let priority = create(&db, "alpha", "Priority #42", "queued", "user", None, 1003)
            .unwrap()
            .unwrap();
        let multi_issue = create(&db, "alpha", "Fix issues #42 and #43", "queued", "user", None, 1004)
            .unwrap()
            .unwrap();
        let url_frag = create(&db, "alpha", "Check docs", "queued", "user", None, 1005)
            .unwrap()
            .unwrap();
        patch(
            &db,
            "alpha",
            url_frag.id,
            TodoPatch {
                detail: Some("See https://example.com/page#42 and https://example.com/handoff#42".into()),
                ..TodoPatch::default()
            },
            1006,
        )
        .unwrap()
        .unwrap();
        let bare_handle = create(&db, "alpha", "Handle #42 Browser Box", "queued", "bot", None, 1007)
            .unwrap()
            .unwrap();

        let auto = on_handoff_accepted(&db, "alpha", 42, "Jarvis", "Verify OAuth flow", 2000)
            .unwrap()
            .unwrap();
        for unrelated in [pr.id, todo_ref.id, other_id.id, priority.id, multi_issue.id, url_frag.id, bare_handle.id] {
            assert_ne!(auto.id, unrelated);
        }
        assert_eq!(auto.status, "in_progress");

        // Pre-existing queued todo explicitly referencing `handoff #55` is promoted in-place without duplicating.
        let existing = create(&db, "alpha", "Handle handoff #55 Browser Box", "queued", "bot", None, 3000)
            .unwrap()
            .unwrap();
        let linked = on_handoff_accepted(&db, "alpha", 55, "Jarvis", "Browser Box check", 4000)
            .unwrap()
            .unwrap();
        assert_eq!(linked.id, existing.id);
        assert_eq!(linked.status, "in_progress");
        assert!(linked.detail.as_deref().is_some_and(|d| d.contains("handoff_id=55")));

        // Explicit `hand-off #56` (case-insensitive) is also adopted cleanly.
        let hyphenated = create(&db, "alpha", "Track HAND-OFF #56 rollout", "queued", "bot", None, 4100)
            .unwrap()
            .unwrap();
        let linked_56 = on_handoff_accepted(&db, "alpha", 56, "Jarvis", "Rollout", 4200)
            .unwrap()
            .unwrap();
        assert_eq!(linked_56.id, hyphenated.id);
        assert_eq!(linked_56.status, "in_progress");
        assert!(linked_56.detail.as_deref().is_some_and(|d| d.contains("handoff_id=56")));

        // Calling on_handoff_accepted again for #55 is an idempotent no-op.
        let again = on_handoff_accepted(&db, "alpha", 55, "Jarvis", "Browser Box check", 5000)
            .unwrap()
            .unwrap();
        assert_eq!(again.id, existing.id);
        let alpha_open = open(&db, "alpha", false, 50).unwrap();
        assert_eq!(
            alpha_open.iter().filter(|t| t.id == existing.id || t.title.contains("#55")).count(),
            1
        );
    }

    #[test]
    fn handoff_reply_closes_only_linked_todo_and_isolates_other_bots_and_unrelated() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        let linked = on_handoff_accepted(&db, "alpha", 77, "Beta", "Deploy hotfix", 1000)
            .unwrap()
            .unwrap();
        let unrelated_pr = create(&db, "alpha", "Fix PR #77", "in_progress", "bot", None, 1100)
            .unwrap()
            .unwrap();
        let manual_followup = create(
            &db,
            "alpha",
            "Follow up after handoff #77",
            "queued",
            "bot",
            None,
            1200,
        )
        .unwrap()
        .unwrap();
        let other_bot_todo = create(
            &db,
            "beta",
            "Handoff #77 (Alpha): Waiting on reply",
            "in_progress",
            "bot",
            None,
            1300,
        )
        .unwrap()
        .unwrap();

        let closed = on_handoff_replied(&db, "alpha", 77, 2000).unwrap();
        assert_eq!(closed, 1);

        let linked_after = one(&db, "alpha", linked.id).unwrap().unwrap();
        assert_eq!(linked_after.status, "done");
        assert_eq!(linked_after.completed_ms, Some(2000));

        assert_eq!(one(&db, "alpha", unrelated_pr.id).unwrap().unwrap().status, "in_progress");
        assert_eq!(one(&db, "alpha", manual_followup.id).unwrap().unwrap().status, "queued");
        assert_eq!(one(&db, "beta", other_bot_todo.id).unwrap().unwrap().status, "in_progress");
    }

    #[test]
    fn handoff_decline_dismisses_linked_todo_even_after_manual_fail_overwrites_detail() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        let linked = on_handoff_accepted(&db, "alpha", 88, "Beta", "Check Browser Box", 1000)
            .unwrap()
            .unwrap();
        // Bot marks the auto-tracked todo failed with a blocker reason (overwrites detail).
        let failed = transition(
            &db,
            "alpha",
            linked.id,
            "failed",
            Some("Blocked on Browser Box CAPTCHA"),
            None,
            1500,
        )
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(
            failed.detail.as_deref(),
            Some("Blocked on Browser Box CAPTCHA · handoff_id=88")
        );

        // Declining the handoff still dismisses the linked todo.
        let closed = on_handoff_declined(&db, "alpha", 88, 2000).unwrap();
        assert_eq!(closed, 1);
        let dismissed = one(&db, "alpha", linked.id).unwrap().unwrap();
        assert_eq!(dismissed.status, "dismissed");
        assert_eq!(dismissed.completed_ms, None);
    }

    #[test]
    fn handoff_accept_never_adopts_todo_already_linked_to_different_handoff() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        // Todo linked to handoff #10 via auto-title AND handoff_id=10, whose text mentions handoff #11.
        let h10 = on_handoff_accepted(
            &db,
            "alpha",
            10,
            "Jarvis",
            "Coordinate follow-up with handoff #11",
            1000,
        )
        .unwrap()
        .unwrap();
        // Custom-titled todo already linked to handoff #12 via marker, mentioning handoff #11.
        let _h12_pre = create(&db, "alpha", "Track handoff #12 and handoff #11", "queued", "bot", None, 1100)
            .unwrap()
            .unwrap();
        let h12 = on_handoff_accepted(&db, "alpha", 12, "Jarvis", "Work #12", 1200)
            .unwrap()
            .unwrap();
        assert!(h12.detail.as_deref().is_some_and(|d| d.contains("handoff_id=12")));

        // Accepting handoff #11 must create a distinct todo, never hijacking #10 or #12.
        let h11 = on_handoff_accepted(&db, "alpha", 11, "Jarvis", "Separate task", 2000)
            .unwrap()
            .unwrap();
        assert_ne!(h11.id, h10.id);
        assert_ne!(h11.id, h12.id);
        assert!(h11.detail.as_deref().is_some_and(|d| d.contains("handoff_id=11")));
    }

    #[test]
    fn handoff_marker_preserved_across_fail_review_patch_truncation_and_force_close() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        // Adopt a custom-titled todo (no `Handoff #<id>` prefix!) so linkage relies solely on `handoff_id=89`.
        let custom = create(&db, "alpha", "Investigate staging handoff #89", "queued", "bot", None, 1000)
            .unwrap()
            .unwrap();
        let linked = on_handoff_accepted(&db, "alpha", 89, "Beta", "Staging outage", 1100)
            .unwrap()
            .unwrap();
        assert_eq!(linked.id, custom.id);
        assert!(linked.detail.as_deref().is_some_and(|d| d.contains("handoff_id=89")));

        // Overwriting detail via `in_review`, `failed`, and plain `patch` (including >500-char detail)
        // must preserve `handoff_id=89` within `DETAIL_MAX_CHARS`.
        let reviewed = patch(
            &db,
            "alpha",
            linked.id,
            TodoPatch {
                status: Some("in_review".into()),
                detail: Some("Awaiting Konrad verification".into()),
                ..TodoPatch::default()
            },
            1200,
        )
        .unwrap()
        .unwrap()
        .unwrap()
        .todo;
        assert!(reviewed.detail.as_deref().is_some_and(|d| d.contains("handoff_id=89")));

        let long_reason = "x".repeat(DETAIL_MAX_CHARS + 120);
        let failed = patch(
            &db,
            "alpha",
            linked.id,
            TodoPatch {
                status: Some("failed".into()),
                detail: Some(long_reason),
                ..TodoPatch::default()
            },
            1300,
        )
        .unwrap()
        .unwrap()
        .unwrap()
        .todo;
        let fail_detail = failed.detail.as_deref().unwrap();
        assert!(fail_detail.chars().count() <= DETAIL_MAX_CHARS);
        assert!(fail_detail.contains("handoff_id=89"), "detail lost marker: {fail_detail}");

        // Overwriting detail directly via patch without status change also preserves marker even when >500 chars.
        let patched_detail = format!("{} handoff_id=89", "y".repeat(DETAIL_MAX_CHARS + 50));
        let updated = patch(
            &db,
            "alpha",
            linked.id,
            TodoPatch {
                detail: Some(patched_detail),
                ..TodoPatch::default()
            },
            1350,
        )
        .unwrap()
        .unwrap()
        .unwrap()
        .todo;
        let updated_detail = updated.detail.as_deref().unwrap();
        assert!(updated_detail.chars().count() <= DETAIL_MAX_CHARS);
        assert!(updated_detail.contains("handoff_id=89"));

        // Add an open child under `linked` (so `linked` is a parent todo in `failed` state) and reply.
        let child = create_one(
            &db,
            "alpha",
            PlanItem {
                title: "Sub-step".into(),
                status: Some("queued".into()),
                parent: Some(KeyOrId::Id(linked.id)),
                ..PlanItem::default()
            },
            "bot",
            1400,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(child.parent_id, Some(linked.id));

        assert_eq!(on_handoff_replied(&db, "alpha", 89, 1500).unwrap(), 1);
        assert_eq!(one(&db, "alpha", linked.id).unwrap().unwrap().status, "done");

        // Queued handoff todo also closes cleanly on decline.
        let queued_h = on_handoff_accepted(&db, "alpha", 90, "Beta", "Check worker", 1600)
            .unwrap()
            .unwrap();
        transition(&db, "alpha", queued_h.id, "queued", None, None, 1650)
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            one(&db, "alpha", queued_h.id)
                .unwrap()
                .unwrap()
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("handoff_id=90"))
        );
        assert_eq!(on_handoff_declined(&db, "alpha", 90, 1700).unwrap(), 1);
        assert_eq!(one(&db, "alpha", queued_h.id).unwrap().unwrap().status, "dismissed");
    }

    #[test]
    fn handoff_reply_and_decline_are_idempotent_after_manual_close() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        let t1 = on_handoff_accepted(&db, "alpha", 91, "Beta", "Audit DNS", 1000)
            .unwrap()
            .unwrap();
        transition(&db, "alpha", t1.id, "done", None, None, 1500)
            .unwrap()
            .unwrap();
        assert_eq!(on_handoff_replied(&db, "alpha", 91, 2000).unwrap(), 0);
        let t1_after = one(&db, "alpha", t1.id).unwrap().unwrap();
        assert_eq!(t1_after.status, "done");
        assert_eq!(t1_after.completed_ms, Some(1500));

        let t2 = on_handoff_accepted(&db, "alpha", 92, "Beta", "Check SSL", 1000)
            .unwrap()
            .unwrap();
        transition(&db, "alpha", t2.id, "dismissed", None, None, 1600)
            .unwrap()
            .unwrap();
        assert_eq!(on_handoff_declined(&db, "alpha", 92, 2000).unwrap(), 0);
        assert_eq!(one(&db, "alpha", t2.id).unwrap().unwrap().status, "dismissed");
    }

    #[test]
    fn external_upsert_is_idempotent_isolated_per_bot_and_supports_prune_and_nesting() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        // Initial batch for alpha with parent_external_ref (child listed before parent!),
        // status alias "review" -> "in_review", priority alias -> sort_order, and source_url.
        let req1: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "source_prefix": "dmt:",
            "items": [
                {
                    "external_ref": "dmt:goal-1:step-a",
                    "title": "Draft Q2 roadmap",
                    "detail": "Mirrored from DMT Goal Tracker",
                    "status": "review",
                    "source_url": "https://dmt.local/goals/1#step-a",
                    "priority": 10,
                    "parent_external_ref": "dmt:goal-1"
                },
                {
                    "external_ref": "dmt:goal-1",
                    "title": "Q2 Growth Goal",
                    "status": "in_progress",
                    "source_url": "https://dmt.local/goals/1"
                },
                {
                    "external_ref": "dmt:goal-2",
                    "title": "Ship onboarding video",
                    "status": "queued"
                }
            ]
        }))
        .unwrap();
        let res1 = upsert_external(&db, "alpha", req1.clone(), 10_000).unwrap().unwrap();
        assert_eq!((res1.created, res1.updated, res1.unchanged, res1.pruned), (3, 0, 0, 0));
        assert_eq!(res1.items.len(), 3);
        let parent = &res1.items[1];
        let child = &res1.items[0];
        assert_eq!(parent.source, "external");
        assert_eq!(parent.external_ref.as_deref(), Some("dmt:goal-1"));
        assert_eq!(parent.source_url.as_deref(), Some("https://dmt.local/goals/1"));
        assert_eq!(child.status, "in_review");
        assert_eq!(child.sort_order, 10);
        assert_eq!(child.parent_id, Some(parent.id));

        // Repeat exact same PUT later: strict no-op, updated_ms unchanged!
        let res2 = upsert_external(&db, "alpha", req1, 20_000).unwrap().unwrap();
        assert_eq!((res2.created, res2.updated, res2.unchanged, res2.pruned), (0, 0, 3, 0));
        assert_eq!(res2.items[0].updated_ms, 10_000);
        assert_eq!(res2.items[1].updated_ms, 10_000);

        // Add a second namespace (deastro:) on alpha + same external_ref on beta (cross-bot isolation).
        let deastro_req: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "source_prefix": "deastro:boppy:",
            "items": [
                {"external_ref": "deastro:boppy:task-9", "title": "Deastro mirror item", "status": "queued"}
            ]
        }))
        .unwrap();
        let deastro_res = upsert_external(&db, "alpha", deastro_req, 25_000).unwrap().unwrap();
        assert_eq!(deastro_res.created, 1);

        let beta_req: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "items": [
                {"external_ref": "dmt:goal-1", "title": "Beta's own dmt:goal-1", "status": "queued"}
            ]
        }))
        .unwrap();
        let beta_res = upsert_external(&db, "beta", beta_req, 26_000).unwrap().unwrap();
        assert_eq!(beta_res.created, 1);
        assert_ne!(beta_res.items[0].id, parent.id);

        // Update dmt:goal-1 to done and prune missing dmt:* items (dmt:goal-2 & dmt:goal-1:step-a),
        // verifying deastro:boppy:task-9 on alpha and dmt:goal-1 on beta are UNTOUCHED!
        let prune_req: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "source_prefix": "dmt:",
            "prune_missing": true,
            "items": [
                {
                    "external_ref": "dmt:goal-1",
                    "title": "Q2 Growth Goal",
                    "status": "done",
                    "source_url": "https://dmt.local/goals/1"
                }
            ]
        }))
        .unwrap();
        let res3 = upsert_external(&db, "alpha", prune_req.clone(), 30_000).unwrap().unwrap();
        assert_eq!((res3.created, res3.updated, res3.unchanged, res3.pruned), (0, 1, 0, 2));
        assert_eq!(res3.items[0].status, "done");
        assert_eq!(res3.items[0].completed_ms, Some(30_000));
        assert_eq!(one(&db, "alpha", deastro_res.items[0].id).unwrap().unwrap().status, "queued");
        assert_eq!(one(&db, "beta", beta_res.items[0].id).unwrap().unwrap().status, "queued");

        // Repeat prune_req: already done and already dismissed -> strict idempotent no-op!
        let res4 = upsert_external(&db, "alpha", prune_req, 40_000).unwrap().unwrap();
        assert_eq!((res4.created, res4.updated, res4.unchanged, res4.pruned), (0, 0, 1, 0));

        // Local patch cannot mutate read-only external todos.
        let patch_err = patch(
            &db,
            "alpha",
            deastro_res.items[0].id,
            TodoPatch {
                status: Some("done".into()),
                ..TodoPatch::default()
            },
            41_000,
        )
        .unwrap();
        assert!(patch_err.is_err());

        // Visible in list_text (clearly marked external) and collect_fleet!
        let bot = super::super::one(&db, "alpha").unwrap().unwrap();
        let text = list_text(&db, &bot).unwrap();
        assert!(text.contains("[external/queued] Deastro mirror item [ref deastro:boppy:task-9]"), "{text}");
        let fleet = collect_fleet(&db, 40_000).unwrap();
        assert!(fleet.iter().any(|t| t.external_ref.as_deref() == Some("deastro:boppy:task-9")));
        assert!(fleet.iter().any(|t| t.external_ref.as_deref() == Some("dmt:goal-1") && t.status == "done"));
    }

    #[test]
    fn external_todos_never_trigger_user_wake_advance_or_cleanup_even_after_local_done() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        // Populate alpha with passive external todos in every open status (queued, in_progress, in_review, failed).
        let req: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "items": [
                {"external_ref": "dmt:1", "title": "External active", "status": "in_progress"},
                {"external_ref": "dmt:2", "title": "External queued", "status": "queued"},
                {"external_ref": "dmt:3", "title": "External review", "status": "in_review"},
                {"external_ref": "dmt:4", "title": "External failed", "status": "failed"}
            ]
        }))
        .unwrap();
        let synced = upsert_external(&db, "alpha", req, 1_000).unwrap().unwrap();
        assert_eq!(synced.created, 4);
        assert!(synced.items.iter().all(|t| !actionable(t)));
        assert_eq!(head(&db, "alpha").unwrap(), None);
        assert_eq!(head_any(&db, "alpha").unwrap(), None);
        assert!(!has_open_non_helper_todos(&db, "alpha").unwrap());

        // Calling user_wake when only external todos exist must NOT insert a bot_todo_wakes row.
        drop(db);
        let settings = crate::bots::Settings::default();
        crate::bots::testing::at(&history, 2_000, &settings, |ctx| {
            user_wake(ctx, "alpha").map(|()| 0usize)
        });
        let db = history.db().unwrap();
        let wakes: i64 = db
            .query_row("SELECT count(*) FROM bot_todo_wakes WHERE bot='alpha'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(wakes, 0);

        // Even well past CLEANUP_INTERVAL_MS (24h+), advance() must post 0 outbox nudges (neither work nor cleanup!).
        drop(db);
        assert_eq!(tick(&history, CLEANUP_INTERVAL_MS + 100_000), 0);
        let db = history.db().unwrap();
        let outbox_count: i64 = db
            .query_row("SELECT count(*) FROM bot_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(outbox_count, 0);

        // Now add ONE local todo, run advance -> wakes once for the local todo.
        let local = create(&db, "alpha", "Local work", "queued", "user", None, CLEANUP_INTERVAL_MS + 101_000)
            .unwrap()
            .unwrap();
        assert_eq!(head(&db, "alpha").unwrap(), Some(local.id));
        drop(db);
        assert_eq!(tick(&history, CLEANUP_INTERVAL_MS + 200_000), 1);

        // Complete the local todo -> only external todos remain -> advance must post ZERO further wakes!
        let db = history.db().unwrap();
        finish_wake(&db);
        transition(&db, "alpha", local.id, "done", None, None, CLEANUP_INTERVAL_MS + 201_000)
            .unwrap()
            .unwrap();
        assert_eq!(head(&db, "alpha").unwrap(), None);
        drop(db);
        assert_eq!(tick(&history, CLEANUP_INTERVAL_MS * 3), 0);
        let db = history.db().unwrap();
        let total_outbox: i64 = db
            .query_row("SELECT count(*) FROM bot_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_outbox, 1);
    }

    #[test]
    fn external_upsert_rejects_invalid_inputs_and_rolls_back_atomically() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        // Duplicate external_ref in batch
        let dup: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "items": [
                {"external_ref": "dmt:1", "title": "First"},
                {"external_ref": "dmt:1", "title": "Second"}
            ]
        }))
        .unwrap();
        assert!(upsert_external(&db, "alpha", dup, 1_000).unwrap().is_err());

        // source_prefix mismatch
        let bad_prefix: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "source_prefix": "dmt:",
            "items": [{"external_ref": "deastro:1", "title": "Wrong prefix"}]
        }))
        .unwrap();
        assert!(upsert_external(&db, "alpha", bad_prefix, 1_000).unwrap().is_err());

        // Non-http(s) source_url rejected
        let bad_url: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "items": [{"external_ref": "dmt:1", "title": "Bad URL", "source_url": "javascript:alert(1)"}]
        }))
        .unwrap();
        assert!(upsert_external(&db, "alpha", bad_url, 1_000).unwrap().is_err());

        // Parent cycle rolls back entire batch atomically
        let cycle: ExternalTodoUpsertRequest = serde_json::from_value(serde_json::json!({
            "items": [
                {"external_ref": "dmt:a", "title": "A", "parent_external_ref": "dmt:b"},
                {"external_ref": "dmt:b", "title": "B", "parent_external_ref": "dmt:a"}
            ]
        }))
        .unwrap();
        assert!(upsert_external(&db, "alpha", cycle, 1_000).unwrap().is_err());

        // Nothing persisted from any rejected batch
        let count: i64 = db
            .query_row("SELECT count(*) FROM bot_todos", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn todo_nudges_and_cleanup_prompts_carry_swarmhub_system_prefix() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let todo = create(&db, "alpha", "Fix CarMemory sync", "in_progress", "bot", None, 1_000)
            .unwrap()
            .unwrap();

        let nudge = prompt(&db, &todo, false).unwrap();
        assert!(nudge.starts_with("[From SwarmHub] Continue #todo-"));
        assert!(nudge.contains(&format!("#todo-{} [in_progress] Fix CarMemory sync", todo.id)));
        assert!(!is_cleanup_prompt(&nudge));

        let combined = prompt(&db, &todo, true).unwrap();
        assert!(combined.starts_with("[From SwarmHub] Daily Todo cleanup:"));
        assert!(combined.contains(&format!("\n\nContinue #todo-{} [in_progress] Fix CarMemory sync", todo.id)));
        assert!(is_cleanup_prompt(&combined));

        assert!(CLEANUP_PROMPT.starts_with("[From SwarmHub] Daily Todo cleanup:"));
        assert!(is_cleanup_prompt(CLEANUP_PROMPT));
        // Legacy untagged cleanup prompts are still recognized by is_cleanup_prompt.
        assert!(is_cleanup_prompt(
            "Daily Todo cleanup: audit todo_list against verified reality (repo, commits, live state)."
        ));
        assert!(!is_cleanup_prompt("Continue #todo-42 [in_progress] Fix sync"));

        // A stale pre-upgrade untagged pending nudge is dropped by delivery_ready_at so the
        // next tick enqueues the [From SwarmHub]-tagged version.
        db.execute(
            "INSERT INTO bot_outbox(id, bot, cause, text, state, created_ms, give_up_ms)
             VALUES(9001, 'alpha', 'notice', ?1, 'pending', 1000, 9999999999)",
            params![format!("Continue #todo-{} [in_progress] Fix CarMemory sync", todo.id)],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_todo_nudges(outbox, bot, todo_id, seen_updated_ms, last_nudged_ms, nudge_count)
             VALUES(9001, 'alpha', ?1, ?2, 1000, 1)",
            params![todo.id, todo.updated_ms],
        )
        .unwrap();
        assert!(!delivery_ready_at(&db, 9001, 2_000).unwrap());

        // Delivering an already in-flight legacy untagged cleanup still records todo_cleanup_ms.
        db.execute(
            "INSERT INTO bot_outbox(id, bot, cause, text, state, created_ms, typed_ms, give_up_ms)
             VALUES(9002, 'alpha', 'notice', 'Daily Todo cleanup: audit todo_list', 'typed', 1000, 5000, 9999999999)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_todo_nudges(outbox, bot, todo_id, seen_updated_ms, last_nudged_ms, nudge_count)
             VALUES(9002, 'alpha', ?1, ?2, 1000, 1)",
            params![todo.id, todo.updated_ms],
        )
        .unwrap();
        delivered(&db, 9002).unwrap();
        assert_eq!(last_cleanup_ms(&db, "alpha").unwrap(), 5_000);
    }

    #[test]
    fn a_reviewer_is_read_from_text_with_letters_of_several_bytes() {
        for detail in ["Sprawdź żółty przycisk", "12345678ż dalej", "12345678🙂", "ż", "", "Reviewer"] {
            assert_eq!(extract_explicit_reviewer(detail), None, "{detail}");
        }
        assert_eq!(extract_explicit_reviewer("REVIEWER: Żaneta — sprawdź"), Some("Żaneta"));
        assert_eq!(extract_explicit_reviewer("reviewer:"), Some(""));
    }

    #[test]
    fn todo_review_requires_named_agent_reviewer_and_legacy_queue_does_not_get_stuck() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();

        // Add a removed bot and both a coding helper (is_review=0) and review helper (is_review=1).
        db.execute_batch(
            "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms,removed_ms) VALUES
                ('retired','RetiredBot','retired-1',1,1,50);
             INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (900,'p','c','t0',1,'alpha-1','task','sent','root',1),
                (901,'h-code','c','t1',1,'helper','task','sent','code',1),
                (902,'h-rev','c','t2',2,'helper','task','sent','review',2);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review) VALUES
                (901,'p','worker-code','easy','code','m',0),
                (902,'p','diff-checker','easy','code','m',1);",
        )
        .unwrap();

        // Reject missing reviewer, person-approval targets, unknown names, self-review,
        // removed bots, non-review coding helpers, and details that merely contain "helper".
        assert!(format_review_request(&db, "alpha", None, None).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("person"), None).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("Human"), Some("check")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("Alex"), Some("check")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("UnknownBot"), Some("check")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("Alpha"), Some("self review")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("RetiredBot"), Some("check")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("helper"), Some("check")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("worker-code"), Some("check")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", Some("Jarvis"), Some("awaiting person approval")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", None, Some("Awaiting person approval")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", None, Some("Approve deploy")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", None, Some("Fixed the helper function")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", None, Some("Waiting on helper to wrap up")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", None, Some("Reviewer: Unknown — check this")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", None, Some("Reviewer: Alex — check this")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", None, Some("Reviewer: helper — check this")).unwrap().is_err());
        assert!(format_review_request(&db, "alpha", None, Some("Alpha please check this")).unwrap().is_err());

        // Accept explicit reviewer (Jarvis, active peer bot, generic review helper, or real is_review helper)
        // and detail naming one.
        let (label, detail) = format_review_request(&db, "alpha", Some("Jarvis"), Some("Verify rollout"))
            .unwrap()
            .unwrap();
        assert_eq!(label, "Jarvis");
        assert_eq!(detail, "Reviewer: Jarvis — Verify rollout");

        let (label_peer, detail_peer) = format_review_request(&db, "alpha", Some("beta"), Some("Check schema"))
            .unwrap()
            .unwrap();
        assert_eq!(label_peer, "Beta");
        assert_eq!(detail_peer, "Reviewer: Beta — Check schema");

        let (label2, detail2) = format_review_request(&db, "alpha", None, Some("Beta please verify schema"))
            .unwrap()
            .unwrap();
        assert_eq!(label2, "Beta");
        assert_eq!(detail2, "Beta please verify schema");

        let (label3, detail3) = format_review_request(&db, "alpha", Some("review helper"), None)
            .unwrap()
            .unwrap();
        assert_eq!(label3, "review helper");
        assert_eq!(detail3, "Reviewer: review helper");

        let (label4, detail4) = format_review_request(&db, "alpha", Some("diff-checker"), Some("Check diff"))
            .unwrap()
            .unwrap();
        assert_eq!(label4, "diff-checker");
        assert_eq!(detail4, "Reviewer: diff-checker — Check diff");

        let (label5, detail5) = format_review_request(&db, "alpha", None, Some("Ask review helper to verify"))
            .unwrap()
            .unwrap();
        assert_eq!(label5, "review helper");
        assert_eq!(detail5, "Ask review helper to verify");

        // Legacy in_review queue items (without a valid named reviewer, including one that merely
        // contains the word "helper") blocking a downstream task: list_text surfaces the legacy
        // hint, and todo_done unblocks the dependent task cleanly.
        let ids = plan(
            &db,
            serde_json::json!([
                {"key": "legacy", "title": "Legacy review step"},
                {"key": "next", "title": "Follow-up step", "depends_on": ["legacy"]}
            ]),
        )
        .unwrap()
        .keys;
        db.execute(
            "UPDATE bot_todos SET status='in_review', detail='Updated helper script' WHERE id=?1",
            [ids["legacy"]],
        )
        .unwrap();
        let alpha = db
            .query_row(
                &format!("SELECT {} FROM bots WHERE id = 'alpha'", crate::bots::BOT),
                [],
                crate::bots::read_bot,
            )
            .unwrap();
        let listed = list_text(&db, &alpha).unwrap();
        assert!(
            listed.contains("legacy in_review: no person Approve button"),
            "{listed}"
        );

        // Prompt & cleanup prompt never instruct person approval.
        assert!(!CLEANUP_PROMPT.contains("todo_review for person approval"));
        assert!(CLEANUP_PROMPT.contains("legacy in_review"));
        let next_todo = one(&db, "alpha", ids["next"]).unwrap().unwrap();
        let nudge = prompt(&db, &next_todo, false).unwrap();
        assert!(!nudge.contains("todo_review for person approval"));
        assert!(nudge.contains("never for person approval"));

        // Closing the legacy in_review todo unblocks the dependent queued todo.
        let changed = patch(
            &db,
            "alpha",
            ids["legacy"],
            TodoPatch {
                status: Some("done".into()),
                ..TodoPatch::default()
            },
            50_000,
        )
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(changed.todo.status, "done");
        assert_eq!(changed.unblocked.len(), 1);
        assert_eq!(changed.unblocked[0].id, ids["next"]);
    }

    #[test]
    fn helper_in_review_reply_hook_dismisses_absorbed_and_reopens_concerns_or_fail_without_blocking_dependents() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (10,'parent-k','c','t0',100,'alpha-1','task','sent','root',100),
                (11,'h-close','c','t1',101,'helper','task','sent','work 1',101),
                (12,'h-reopen','c','t2',102,'helper','task','sent','work 2',102),
                (13,'h-flag','c','t3',103,'helper','task','sent','work 3',103),
                (14,'h-unreplied','c','t4',104,'helper','task','sent','work 4',104),
                (15,'h-chain-pass','c','t5',105,'helper','task','sent','work 5',105),
                (16,'h-chain-pass-rev','c','t6',106,'helper','task','sent','review 5',106),
                (17,'h-failed-deliv','c','t7',107,'helper','task','sent','work 7',107),
                (18,'h-flag-samems','c','t8',108,'helper','task','sent','work 8',108),
                (19,'h-chain-pending','c','t9',109,'helper','task','sent','work 9',109),
                (20,'h-newer-unreplied','c','t10',110,'helper','task','sent','work 10a',110),
                (21,'h-newer-unreplied-2','c','t11',111,'helper','task','sent','work 10b',111),
                (22,'h-chain-concerns','c','t12',112,'helper','task','sent','work 12',112),
                (23,'h-chain-concerns-rev','c','t13',113,'helper','task','sent','review 12',113),
                (24,'h-chain-fail','c','t14',114,'helper','task','sent','work 14',114),
                (25,'h-chain-fail-rev','c','t15',115,'helper','task','sent','review 14',115);
             INSERT INTO journal(id,reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (31,'h-chain-pass-rev','c','t6',116,'helper','reply','saved','PASS\nLooks clean.',116),
                (32,'h-chain-concerns-rev','c','t13',117,'helper','reply','saved','CONCERNS\nCheck null case.',117),
                (33,'h-chain-fail-rev','c','t15',118,'helper','reply','saved','FAIL\nBroken migration.',118);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review) VALUES
                (11,'parent-k','w1','easy','code','m',0),
                (12,'parent-k','w2','easy','code','m',0),
                (13,'parent-k','w3','easy','code','m',0),
                (14,'parent-k','w4','easy','code','m',0),
                (15,'parent-k','w5','easy','code','m',0),
                (16,'parent-k','r5','easy','code','m',1),
                (17,'parent-k','w7','easy','code','m',0),
                (18,'parent-k','w8','easy','code','m',0),
                (19,'parent-k','w9','easy','code','m',0),
                (20,'parent-k','w10','easy','code','m',0),
                (22,'parent-k','w12','easy','code','m',0),
                (23,'parent-k','r12','easy','code','m',1),
                (24,'parent-k','w14','easy','code','m',0),
                (25,'parent-k','r14','easy','code','m',1);
             INSERT INTO bot_todos(id,bot,title,status,source,helper_launch,helper_name,detail,created_ms,updated_ms,parent_id) VALUES
                (100,'alpha','Parent Task','queued','bot',NULL,NULL,NULL,900,900,NULL),
                (101,'alpha','Work 1','in_review','helper',11,'w1','Awaiting review',1000,1000,100),
                (102,'alpha','Work 2','in_review','helper',12,'w2','Awaiting review',1000,1000,NULL),
                (103,'alpha','Work 3','in_review','helper',13,'w3','Awaiting review',1000,1000,NULL),
                (104,'alpha','Work 4','in_review','helper',14,'w4','Awaiting review',1000,1000,NULL),
                (105,'alpha','Work 5 PASS','in_review','helper',15,'w5','Awaiting review',1000,1000,NULL),
                (106,'alpha','Downstream Dependent','queued','bot',NULL,NULL,NULL,1000,1000,NULL),
                (107,'alpha','Work 7','in_review','helper',17,'w7','Awaiting review',1000,1000,NULL),
                (108,'alpha','Work 8','in_review','helper',18,'w8','Awaiting review',1000,1000,NULL),
                (109,'alpha','Work 9','in_review','helper',19,'w9','Awaiting review',1000,1000,NULL),
                (110,'alpha','Work 10','in_review','helper',20,'w10','Awaiting review',1000,1000,NULL),
                (112,'alpha','Work 12 CONCERNS','in_review','helper',22,'w12','Awaiting review',1000,1000,NULL),
                (114,'alpha','Work 14 FAIL','in_review','helper',24,'w14','Awaiting review',1000,1000,NULL);
             INSERT INTO bot_todo_deps(todo_id, depends_on_id) VALUES (106, 101);
             INSERT INTO bot_outbox(id,bot,cause,text,state,outcome,created_ms,typed_ms,give_up_ms) VALUES
                (201,'alpha','outcome','w1 done','typed','replied',1100,1200,999999),
                (202,'alpha','outcome','w2 done','typed','replied',1100,1200,999999),
                (203,'alpha','outcome','w3 done','typed','replied',1100,1200,999999),
                (204,'alpha','outcome','w4 done','typed',NULL,1100,1200,999999),
                (205,'alpha','outcome','w5+r5 done','typed','replied',1100,1200,999999),
                (207,'alpha','outcome','w7 failed','failed',NULL,1100,NULL,999999),
                (208,'alpha','outcome','w8 done','typed','replied',1100,1200,999999),
                (209,'alpha','outcome','w9 done','typed','replied',1100,1200,999999),
                (210,'alpha','outcome','w10a done','typed','replied',1100,1200,999999),
                (211,'alpha','outcome','w10b pending','typed',NULL,1250,1260,999999),
                (212,'alpha','outcome','w12+r12 concerns','typed','replied',1100,1200,999999),
                (214,'alpha','outcome','w14+r14 fail','typed','replied',1100,1200,999999);
             INSERT INTO helper_followups(task,launch,bot,instruction,outbox,cancelled) VALUES
                (11,11,'alpha','',201,0),
                (12,12,'alpha','',202,0),
                (13,13,'alpha','',203,0),
                (14,14,'alpha','',204,0),
                (16,16,'alpha','',205,0),
                (17,17,'alpha','',207,0),
                (18,18,'alpha','',208,0),
                (19,19,'alpha','',209,0),
                (20,20,'alpha','',210,0),
                (21,20,'alpha','',211,0),
                (23,23,'alpha','',212,0),
                (25,25,'alpha','',214,0);
             INSERT INTO helper_review_chains(source_launch,source_task,bot,base,source_name,source_summary,instruction,review_launch,review_name,state,created_ms) VALUES
                (15,15,'alpha','main','w5','summary','',16,'r5','completed',1050),
                (19,19,'alpha','main','w9','summary','',NULL,NULL,'running',1050),
                (22,22,'alpha','main','w12','summary','',23,'r12','completed',1050),
                (24,24,'alpha','main','w14','summary','',25,'r14','completed',1050);",
        )
        .unwrap();

        // Dependent task 106 is initially blocked by helper todo 101.
        assert!(one(&db, "alpha", 106).unwrap().unwrap().is_blocked());

        // Parent reopens todo 102 during turn (t=1250 > typed_ms 1200).
        assert!(on_helper_reopened(&db, "h-reopen", 1250).unwrap());
        // Parent explicitly flags todo 103 in_review during turn (t=1250 > typed_ms 1200).
        transition(
            &db,
            "alpha",
            103,
            "in_review",
            Some("Reviewer: Jarvis — check edge case"),
            None,
            1250,
        )
        .unwrap()
        .unwrap();
        // Parent flags todo 108 at the exact same ms as typed_ms (t=1200).
        transition(
            &db,
            "alpha",
            108,
            "in_review",
            Some("Reviewer: Beta — verify"),
            None,
            1200,
        )
        .unwrap()
        .unwrap();

        assert_eq!(on_helper_followup_replied(&db, 201, 1300).unwrap(), 1);
        assert_eq!(on_helper_followup_replied(&db, 202, 1300).unwrap(), 0);
        assert_eq!(on_helper_followup_replied(&db, 203, 1300).unwrap(), 0);
        assert_eq!(on_helper_followup_replied(&db, 204, 1300).unwrap(), 0);
        assert_eq!(on_helper_followup_replied(&db, 205, 1300).unwrap(), 1);
        assert_eq!(on_helper_followup_replied(&db, 207, 1300).unwrap(), 0);
        assert_eq!(on_helper_followup_replied(&db, 208, 1300).unwrap(), 0);
        assert_eq!(on_helper_followup_replied(&db, 209, 1300).unwrap(), 0);
        assert_eq!(on_helper_followup_replied(&db, 210, 1300).unwrap(), 0);
        assert_eq!(on_helper_followup_replied(&db, 212, 1300).unwrap(), 1);
        assert_eq!(on_helper_followup_replied(&db, 214, 1300).unwrap(), 1);

        let status = |id: i64| -> String {
            db.query_row("SELECT status FROM bot_todos WHERE id=?1", [id], |r| r.get(0))
                .unwrap()
        };
        let detail = |id: i64| -> Option<String> {
            db.query_row("SELECT detail FROM bot_todos WHERE id=?1", [id], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(status(101), "dismissed", "direct replied helper closes as dismissed");
        assert_eq!(detail(101).as_deref(), Some(ABSORBED_BY_PARENT_REASON));
        assert_eq!(status(102), "in_progress", "reopened todo stays in_progress");
        assert_eq!(status(103), "in_review", "parent-flagged todo stays in_review");
        assert_eq!(status(104), "in_review", "parent never replied stays in_review");
        assert_eq!(status(105), "dismissed", "chained PASS replied helper closes as dismissed");
        assert_eq!(detail(105).as_deref(), Some(ABSORBED_BY_PARENT_REASON));
        assert_eq!(status(107), "in_review", "failed delivery stays in_review");
        assert_eq!(status(108), "in_review", "same-ms flagged todo stays in_review");
        assert_eq!(status(109), "in_review", "running review chain stays in_review");
        assert_eq!(status(110), "in_review", "newer unreplied followup keeps todo in_review");

        // Stored CONCERNS and FAIL review verdicts NEVER close automatically even when detail was
        // still "Awaiting review"; they reopen to in_progress back to the owning bot.
        assert_eq!(status(112), "in_progress", "stored CONCERNS verdict reopens to owning bot");
        assert_eq!(detail(112).as_deref(), Some(REVIEW_CONCERNS_DETAIL));
        assert_eq!(status(114), "in_progress", "stored FAIL verdict reopens to owning bot");
        assert_eq!(detail(114).as_deref(), Some(REVIEW_FAIL_DETAIL));

        // Dismissed helper todo unblocks dependent queued task and keeps parent open & actionable.
        let dep = one(&db, "alpha", 106).unwrap().unwrap();
        assert_eq!(dep.status, "queued", "dependent task is not cancelled");
        assert!(!dep.is_blocked(), "dismissed dependency unblocks dependent task");
        let parent = one(&db, "alpha", 100).unwrap().unwrap();
        assert_eq!(parent.status, "queued", "parent task stays open and is not cancelled");
        assert!(actionable(&parent), "parent task becomes actionable after child is dismissed");
    }

    #[test]
    fn sweep_48h_and_standalone_cleanup_command_backup_id_file_undo_and_no_startup_mutation() {
        let (dir, history) = setup();
        // A connection of its own: the sweep below locks the shared one.
        let db = Connection::open(history.file()).unwrap();
        let now = 500 * 3_600_000_i64;
        let old = now - 50 * 3_600_000;
        let fresh = now - 10 * 3_600_000;

        db.execute_batch(&format!(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (20,'p','c','t0',1,'alpha-1','task','sent','root',1),
                (21,'s-old-replied','c','t1',2,'helper','task','sent','a',2),
                (22,'s-fresh-replied','c','t2',3,'helper','task','sent','b',3),
                (23,'s-old-unreplied','c','t3',4,'helper','task','sent','c',4),
                (24,'s-old-concerns-detail','c','t4',5,'helper','task','sent','d',5),
                (25,'s-old-chain-pass','c','t5',6,'helper','task','sent','e',6),
                (26,'s-old-chain-pass-rev','c','t6',7,'helper','task','sent','f',7),
                (27,'s-old-failed','c','t7',8,'helper','task','sent','g',8),
                (28,'s-old-newer-unreplied','c','t8',9,'helper','task','sent','h1',9),
                (29,'s-old-newer-unreplied-2','c','t9',10,'helper','task','sent','h2',10),
                (30,'s-old-recent-reply','c','t10',11,'helper','task','sent','i',11),
                (31,'s-old-chain-fail','c','t11',12,'helper','task','sent','j',12),
                (32,'s-old-chain-fail-rev','c','t12',13,'helper','task','sent','k',13),
                (33,'s-old-flagged-peer','c','t13',14,'helper','task','sent','l',14);
             INSERT INTO journal(id,reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                (40,'s-old-chain-pass-rev','c','t6',15,'helper','reply','saved','PASS\nClean.',15),
                (41,'s-old-chain-fail-rev','c','t12',16,'helper','reply','saved','FAIL\nSecurity issue.',16);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review) VALUES
                (21,'p','a','easy','code','m',0),
                (22,'p','b','easy','code','m',0),
                (23,'p','c','easy','code','m',0),
                (24,'p','d','easy','code','m',0),
                (25,'p','e','easy','code','m',0),
                (26,'p','f','easy','code','m',1),
                (27,'p','g','easy','code','m',0),
                (28,'p','h','easy','code','m',0),
                (30,'p','i','easy','code','m',0),
                (31,'p','j','easy','code','m',0),
                (32,'p','k','easy','code','m',1),
                (33,'p','l','easy','code','m',0);
             INSERT INTO bot_todos(id,bot,title,status,source,helper_launch,helper_name,detail,created_ms,updated_ms) VALUES
                (201,'alpha','Old replied','in_review','helper',21,'a','Awaiting review',{old},{old}),
                (202,'alpha','Fresh replied','in_review','helper',22,'b','Awaiting review',{fresh},{fresh}),
                (203,'alpha','Old unreplied','in_review','helper',23,'c','Awaiting review',{old},{old}),
                (204,'alpha','Old CONCERNS detail','in_review','helper',24,'d','Review CONCERNS — fix & verify',{old},{old} + 5000),
                (205,'alpha','Old chain PASS replied','in_review','helper',25,'e','Awaiting review',{old},{old}),
                (206,'alpha','Non-helper in_review','in_review','bot',NULL,NULL,'Reviewer: Jarvis',{old},{old}),
                (207,'alpha','Old failed delivery','in_review','helper',27,'g','Awaiting review',{old},{old}),
                (208,'alpha','Old replied then newer unreplied','in_review','helper',28,'h','Awaiting review',{old},{old}),
                (209,'alpha','Old todo but fresh parent reply','in_review','helper',30,'i','Awaiting review',{old},{old}),
                (210,'alpha','Old chain FAIL (detail Awaiting review)','in_review','helper',31,'j','Awaiting review',{old},{old}),
                (211,'alpha','Old flagged for peer after reply','in_review','helper',33,'l','Reviewer: Beta — verify',{old},{old} + 5000);
             INSERT INTO bot_outbox(id,bot,cause,text,state,outcome,created_ms,typed_ms,give_up_ms) VALUES
                (301,'alpha','outcome','a','typed','replied',{old}+100,{old}+200,{now}),
                (302,'alpha','outcome','b','typed','replied',{fresh}+100,{fresh}+200,{now}),
                (303,'alpha','outcome','c','typed',NULL,{old}+100,{old}+200,{now}),
                (304,'alpha','outcome','d','typed','replied',{old}+100,{old}+200,{now}),
                (305,'alpha','outcome','e+f','typed','replied',{old}+100,{old}+200,{now}),
                (307,'alpha','outcome','g','failed',NULL,{old}+100,NULL,{now}),
                (308,'alpha','outcome','h1','typed','replied',{old}+100,{old}+200,{now}),
                (309,'alpha','outcome','h2','typed',NULL,{old}+300,{old}+400,{now}),
                (310,'alpha','outcome','i','typed','replied',{fresh}+100,{fresh}+200,{now}),
                (311,'alpha','outcome','j+k','typed','replied',{old}+100,{old}+200,{now}),
                (312,'alpha','outcome','l','typed','replied',{old}+100,{old}+200,{now});
             INSERT INTO helper_followups(task,launch,bot,instruction,outbox,cancelled) VALUES
                (21,21,'alpha','',301,0),
                (22,22,'alpha','',302,0),
                (23,23,'alpha','',303,0),
                (24,24,'alpha','',304,0),
                (26,26,'alpha','',305,0),
                (27,27,'alpha','',307,0),
                (28,28,'alpha','',308,0),
                (29,28,'alpha','',309,0),
                (30,30,'alpha','',310,0),
                (32,32,'alpha','',311,0),
                (33,33,'alpha','',312,0);
             INSERT INTO helper_review_chains(source_launch,source_task,bot,base,source_name,source_summary,instruction,review_launch,review_name,state,created_ms) VALUES
                (25,25,'alpha','main','e','sum','',26,'f','completed',{old}+50),
                (31,31,'alpha','main','j','sum','',32,'k','completed',{old}+50);"
        ))
        .unwrap();

        let status = |id: i64| -> String {
            db.query_row("SELECT status FROM bot_todos WHERE id=?1", [id], |r| r.get(0))
                .unwrap()
        };
        let detail = |id: i64| -> Option<String> {
            db.query_row("SELECT detail FROM bot_todos WHERE id=?1", [id], |r| r.get(0))
                .unwrap()
        };

        // 0. Running migration SQL again must NOT automatically mutate any rows at startup/migration.
        db.execute_batch(include_str!("../migrate-helper-in-review-cleanup.sql"))
            .unwrap();
        assert_eq!(status(201), "in_review", "migration must not run cleanup automatically");
        assert_eq!(status(204), "in_review", "migration must not run cleanup automatically");

        // Tasks from before the feature are never swept; only the manual command handles them.
        db.execute("UPDATE bot_todo_sweep_start SET after_todo_id = 211", []).unwrap();
        assert_eq!(sweep_stale_helper_in_review(&db, now).unwrap(), 0);
        assert_eq!(status(201), "in_review", "older tasks wait for the manual command");
        db.execute_batch(include_str!("../migrate-helper-in-review-cleanup.sql")).unwrap();
        let start: i64 = db
            .query_row("SELECT after_todo_id FROM bot_todo_sweep_start", [], |r| r.get(0))
            .unwrap();
        assert_eq!(start, 211, "a restart must not move the starting point");
        db.execute("UPDATE bot_todo_sweep_start SET after_todo_id = 0", []).unwrap();

        // 1. Test 48h sweep via todos::advance (verifies scheduled tick wiring).
        let _ = crate::bots::testing::at(&history, now, &Default::default(), advance);
        assert_eq!(status(201), "dismissed", "old replied dismisses as absorbed by parent");
        assert_eq!(detail(201).as_deref(), Some(ABSORBED_BY_PARENT_REASON));
        assert_eq!(status(202), "in_review", "<48h not swept");
        assert_eq!(status(203), "dismissed", "unreplied moves to the collecting Todo");
        assert_eq!(status(204), "in_progress", "old CONCERNS reopens to owning bot, never closed");
        assert_eq!(status(205), "dismissed", "old chain PASS dismisses as absorbed by parent");
        assert_eq!(status(206), "in_review", "non-helper not swept");
        assert_eq!(status(207), "dismissed", "failed delivery moves to the collecting Todo");
        assert_eq!(status(208), "dismissed", "newer unreplied followup moves to the collecting Todo");
        assert_eq!(status(209), "in_review", "reply <48h ago not swept");
        assert_eq!(status(210), "in_progress", "stored chain FAIL verdict reopens to owning bot, never closed");
        assert_eq!(detail(210).as_deref(), Some(REVIEW_FAIL_DETAIL));
        assert_eq!(status(211), "in_review", "flagged for peer reviewer after reply not swept");

        // Second sweep run must be a no-op and never overwrite saved old values even if 201 is reset.
        let saved_before: (String, Option<String>, i64, i64) = db
            .query_row(
                "SELECT batch, prev_detail, prev_updated_ms, cleaned_ms FROM bot_todo_status_cleanups WHERE todo_id=201",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        db.execute("UPDATE bot_todos SET status='in_review', updated_ms=?1 WHERE id=201", [old])
            .unwrap();
        assert_eq!(sweep_stale_helper_in_review(&db, now + 10_000).unwrap(), 0);
        let saved_after: (String, Option<String>, i64, i64) = db
            .query_row(
                "SELECT batch, prev_detail, prev_updated_ms, cleaned_ms FROM bot_todo_status_cleanups WHERE todo_id=201",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(saved_after, saved_before, "second sweep must never overwrite saved old values");

        db.execute("UPDATE bot_todos SET status='dismissed', updated_ms=?1 WHERE id=201", [now])
            .unwrap();
        // 2. Undo sweep cleanly, then test the standalone cleanup command (dry-run, apply twice,
        // backup + id file verification, and undo).
        let undone_sweep = cleanup_helper_in_review_undo(&db, SWEEP_HELPER_BATCH).unwrap();
        assert_eq!(undone_sweep.restored, 4);
        let leftovers: String = db
            .query_row("SELECT batch FROM bot_todo_cleanup_added", [], |r| r.get(0))
            .unwrap();
        let undone_leftovers = cleanup_helper_in_review_undo(&db, &leftovers).unwrap();
        assert_eq!((undone_leftovers.restored, undone_leftovers.removed_added), (3, 1));
        assert_eq!(undone_sweep.removed_added, 0);
        assert_eq!(status(201), "in_review");
        assert_eq!(detail(201).as_deref(), Some("Awaiting review"));
        assert_eq!(status(204), "in_review");
        assert_eq!(status(205), "in_review");
        assert_eq!(status(210), "in_review");
        assert_eq!(detail(210).as_deref(), Some("Awaiting review"));

        // Dry run lists affected IDs per outcome without mutating the DB (default 7d cutoff:
        // 204 is 72h old >= cutoff so it reopens).
        let cutoff_7d = now - CLEANUP_CONCERNS_CUTOFF_MS;
        let dry = cleanup_helper_in_review_dry_run(&db, cutoff_7d, now).unwrap();
        assert_eq!(dry.cutoff_ms, cutoff_7d);
        assert_eq!(dry.total_helper_in_review, 10);
        assert_eq!(dry.row_updated_ms.get(&201), Some(&old));
        assert_eq!(dry.row_updated_ms.get(&204), Some(&(old + 5000)));
        assert_eq!(
            dry.outcomes.get("dismiss_absorbed_by_parent:parent_followup_replied"),
            Some(&vec![201, 202, 209])
        );
        assert_eq!(
            dry.outcomes.get("dismiss_absorbed_by_parent:parent_chain_review_replied"),
            Some(&vec![205])
        );
        assert_eq!(
            dry.outcomes.get("reopen_to_bot:review_concerns"),
            Some(&vec![204])
        );
        assert_eq!(
            dry.outcomes.get("reopen_to_bot:review_fail"),
            Some(&vec![210])
        );
        assert_eq!(
            dry.outcomes.get("leave_open:parent_never_replied"),
            Some(&vec![203, 208])
        );
        assert_eq!(
            dry.outcomes.get("leave_open:delivery_failed_or_dropped"),
            Some(&vec![207])
        );
        assert_eq!(
            dry.outcomes.get("leave_open:updated_or_flagged_after_reply"),
            Some(&vec![211])
        );
        assert_eq!(status(201), "in_review", "dry run must not write");

        // Apply creates backup first, writes ID list JSON, and applies transitions.
        let backup1 = dir.path().join("backup-1.sqlite3");
        let ids1 = dir.path().join("ids-1.json");
        let applied1 = cleanup_helper_in_review_apply(
            history.file(),
            &backup1,
            &ids1,
            CLEANUP_HELPER_BATCH,
            Some(cutoff_7d),
            None,
            now + 1,
        )
        .unwrap();
        assert!(backup1.exists() && std::fs::metadata(&backup1).unwrap().len() > 0);
        assert!(ids1.exists());
        assert_eq!(applied1.changed, 6);
        assert!(applied1.added_todos.is_empty());
        assert!(applied1.skipped_ids.is_empty());
        let ids_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ids1).unwrap()).unwrap();
        assert_eq!(
            ids_json["report"]["outcomes"]["dismiss_absorbed_by_parent:parent_followup_replied"],
            serde_json::json!([201, 202, 209])
        );
        assert_eq!(
            ids_json["report"]["outcomes"]["reopen_to_bot:review_fail"],
            serde_json::json!([210])
        );

        // Verify backup captured the pre-cleanup in_review state.
        let backup_db = Connection::open(&backup1).unwrap();
        let backup_status_201: String = backup_db
            .query_row("SELECT status FROM bot_todos WHERE id=201", [], |r| r.get(0))
            .unwrap();
        assert_eq!(backup_status_201, "in_review", "backup must be taken before writes");

        // Verify live DB rows after apply.
        let total_rows: i64 = db
            .query_row("SELECT count(*) FROM bot_todos WHERE id BETWEEN 201 AND 211", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_rows, 11, "cleanup must never delete rows");
        assert_eq!(status(201), "dismissed");
        assert_eq!(detail(201).as_deref(), Some(ABSORBED_BY_PARENT_REASON));
        assert_eq!(status(202), "dismissed");
        assert_eq!(status(203), "in_review");
        assert_eq!(status(204), "in_progress");
        assert_eq!(status(205), "dismissed");
        assert_eq!(status(206), "in_review");
        assert_eq!(status(207), "in_review");
        assert_eq!(status(208), "in_review");
        assert_eq!(status(209), "dismissed");
        assert_eq!(status(210), "in_progress");
        assert_eq!(detail(210).as_deref(), Some(REVIEW_FAIL_DETAIL));
        assert_eq!(status(211), "in_review");

        // Second apply run (even if 201 is manually reset to in_review) is a no-op and never
        // overwrites saved old values.
        db.execute("UPDATE bot_todos SET status='in_review', updated_ms=?1 WHERE id=201", [old + 1])
            .unwrap();
        let backup2 = dir.path().join("backup-2.sqlite3");
        let ids2 = dir.path().join("ids-2.json");
        let applied2 = cleanup_helper_in_review_apply(
            history.file(),
            &backup2,
            &ids2,
            CLEANUP_HELPER_BATCH,
            Some(cutoff_7d),
            None,
            now + 2,
        )
        .unwrap();
        assert_eq!(applied2.changed, 0, "second apply must not re-touch tracked rows");
        let preserved_prev: (i64, Option<String>) = db
            .query_row(
                "SELECT prev_updated_ms, prev_detail FROM bot_todo_status_cleanups WHERE todo_id=201",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(preserved_prev, (old, Some("Awaiting review".into())));

        // Undo restores the 5 untouched rows; one the bot finished meanwhile keeps its new state.
        db.execute("UPDATE bot_todos SET status='dismissed', updated_ms=?1 WHERE id=201", [now + 1])
            .unwrap();
        db.execute("UPDATE bot_todos SET status='done', updated_ms=?1 WHERE id=204", [now + 5])
            .unwrap();
        let undone = cleanup_helper_in_review_undo(&db, CLEANUP_HELPER_BATCH).unwrap();
        assert_eq!(undone.restored, 5);
        assert_eq!(undone.removed_added, 0);
        assert_eq!(status(204), "done", "undo must not overwrite later work");
        for id in [201, 202, 205, 209, 210] {
            assert_eq!(status(id), "in_review", "undo restored #{id}");
        }
        assert_eq!(detail(201).as_deref(), Some("Awaiting review"));
        assert_eq!(detail(210).as_deref(), Some("Awaiting review"));
        let restored_201: (i64, Option<i64>) = db
            .query_row(
                "SELECT updated_ms, completed_ms FROM bot_todos WHERE id=201",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(restored_201, (old, None));

        // Rollback check: user_version stayed at latest_version() (176).
        let uv: usize = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(uv, crate::history::latest_version());
    }

    fn seed_helper_review_case(
        db: &Connection,
        todo_id: i64,
        launch_id: i64,
        outbox_id: i64,
        bot: &str,
        title: &str,
        detail: &str,
        updated_ms: i64,
        reply_ts: i64,
        chain_reply_text: Option<&str>,
    ) {
        db.execute(
            "INSERT OR IGNORE INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES (1,'root-p','c','t0',1,'alpha-1','task','sent','root',1)",
            [],
        )
        .unwrap();
        let key = format!("h-{launch_id}");
        let addr = format!("t-{launch_id}");
        let name = format!("w{launch_id}");
        db.execute(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES (?1,?2,'c',?3,?4,'helper','task','sent',?5,?4)",
            params![launch_id, key, addr, updated_ms, title],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review)
             VALUES (?1,'root-p',?2,'easy','code','m',0)",
            params![launch_id, name],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_todos(id,bot,title,status,source,helper_launch,helper_name,detail,created_ms,updated_ms)
             VALUES (?1,?2,?3,'in_review','helper',?4,?5,?6,?7,?8)",
            params![todo_id, bot, title, launch_id, name, detail, updated_ms, updated_ms],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_outbox(id,bot,cause,text,state,outcome,created_ms,typed_ms,give_up_ms)
             VALUES (?1,?2,'outcome','done','typed','replied',?3,?4,?5)",
            params![outbox_id, bot, reply_ts - 100, reply_ts, reply_ts + 1000],
        )
        .unwrap();
        if let Some(reply_text) = chain_reply_text {
            let rev_launch = launch_id + 100_000;
            let rev_key = format!("rev-{rev_launch}");
            let rev_addr = format!("tr-{rev_launch}");
            db.execute(
                "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES (?1,?2,'c',?3,?4,'helper','task','sent','review',?4)",
                params![rev_launch, rev_key, rev_addr, updated_ms + 10],
            )
            .unwrap();
            db.execute(
                "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review)
                 VALUES (?1,'root-p',?2,'easy','code','m',1)",
                params![rev_launch, format!("r{rev_launch}")],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(id,reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES (?1,?2,'c',?3,?4,'helper','reply','saved',?5,?4)",
                params![rev_launch + 100_000, rev_key, rev_addr, updated_ms + 20, reply_text],
            )
            .unwrap();
            db.execute(
                "INSERT INTO helper_followups(task,launch,bot,instruction,outbox,cancelled)
                 VALUES (?1,?1,?2,'',?3,0)",
                params![rev_launch, bot, outbox_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO helper_review_chains(source_launch,source_task,bot,base,source_name,source_summary,instruction,review_launch,review_name,state,created_ms)
                 VALUES (?1,?1,?2,'main','s','sum','',?3,'r','completed',?4)",
                params![launch_id, bot, rev_launch, updated_ms + 5],
            )
            .unwrap();
        } else {
            db.execute(
                "INSERT INTO helper_followups(task,launch,bot,instruction,outbox,cancelled)
                 VALUES (?1,?1,?2,'',?3,0)",
                params![launch_id, bot, outbox_id],
            )
            .unwrap();
        }
    }

    #[test]
    fn one_time_cleanup_policy_rules_rollup_second_apply_and_undo() {
        let (dir, history) = setup();
        // Fixed run timestamp: 2026-12-24T12:00:00Z
        let now: i64 = chrono::DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let cutoff = now - CLEANUP_CONCERNS_CUTOFF_MS;
        let older = cutoff - 60_000;
        let exact = cutoff;
        let newer = cutoff + 60_000;

        {
            let db = history.db().unwrap();
            // Alpha:
            // 1001: old FAIL -> always reopen
            seed_helper_review_case(
                &db, 1001, 1001, 2001, "alpha", "Old FAIL", "Awaiting review",
                older, older + 500, Some("FAIL\nBroken auth"),
            );
            // 1002: CONCERNS updated exactly at cutoff -> reopen
            seed_helper_review_case(
                &db, 1002, 1002, 2002, "alpha", "Boundary CONCERNS", "Review CONCERNS — fix",
                exact, exact + 500, None,
            );
            // 1003: CONCERNS updated after cutoff -> reopen
            seed_helper_review_case(
                &db, 1003, 1003, 2003, "alpha", "Fresh CONCERNS", "Awaiting review",
                newer, newer + 500, Some("CONCERNS\nNeeds follow-up"),
            );
            // 1004 & 1005: old CONCERNS -> dismiss by age + 1 rollup todo for alpha
            seed_helper_review_case(
                &db, 1004, 1004, 2004, "alpha", "Old CONCERNS 1", "Review CONCERNS — old",
                older - 10_000, older - 9_000, None,
            );
            seed_helper_review_case(
                &db, 1005, 1005, 2005, "alpha", "Old CONCERNS 2", "Awaiting review",
                older - 5_000, older - 4_000, Some("CONCERNS\nMinor race"),
            );
            // 1006: absorbed PASS -> unchanged absorbed dismissal
            seed_helper_review_case(
                &db, 1006, 1006, 2006, "alpha", "Old PASS", "Awaiting review",
                older, older + 500, Some("PASS\nLooks good"),
            );
            // Beta: 100 old CONCERNS to test real DETAIL_MAX_CHARS overflow handling
            for i in 0..100i64 {
                let id = 1100 + i;
                seed_helper_review_case(
                    &db, id, id, 2100 + i, "beta", &format!("Beta old concerns {i}"),
                    "Review CONCERNS — old", older - (i * 1000), older - (i * 1000) + 200, None,
                );
            }
        }

        // Dry run uses the exact same classification code and prints cutoff_ms + updated_ms per id.
        let dry = {
            let db = history.db().unwrap();
            cleanup_helper_in_review_dry_run(&db, cutoff, now).unwrap()
        };
        assert_eq!(dry.cutoff_ms, cutoff);
        assert_eq!(dry.total_helper_in_review, 106);
        assert_eq!(dry.outcomes.get("reopen_to_bot:review_fail"), Some(&vec![1001]));
        assert_eq!(dry.outcomes.get("reopen_to_bot:review_concerns"), Some(&vec![1002, 1003]));
        assert_eq!(
            dry.outcomes.get("dismiss_absorbed_by_parent:parent_chain_review_replied"),
            Some(&vec![1006])
        );
        let age_ids = dry.outcomes.get("dismiss_by_age:review_concerns").unwrap();
        assert_eq!(age_ids.len(), 102);
        assert!(age_ids.contains(&1004) && age_ids.contains(&1005));
        assert_eq!(dry.row_updated_ms.len(), 106);
        assert_eq!(dry.row_updated_ms.get(&1004), Some(&(older - 10_000)));

        // Apply once
        let backup1 = dir.path().join("b1.sqlite3");
        let ids1 = dir.path().join("ids1.json");
        let res1 = cleanup_helper_in_review_apply(
            history.file(),
            &backup1,
            &ids1,
            CLEANUP_HELPER_BATCH,
            Some(cutoff),
            None,
            now,
        )
        .unwrap();
        assert_eq!(res1.changed, 106);
        assert_eq!(res1.added_todos.len(), 2);

        {
            let db = history.db().unwrap();
            let row = |id: i64| -> (String, Option<String>) {
                db.query_row("SELECT status, detail FROM bot_todos WHERE id=?1", [id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap()
            };
            assert_eq!(row(1001).0, "in_progress");
            assert_eq!(row(1002).0, "in_progress");
            assert_eq!(row(1003).0, "in_progress");
            assert_eq!(
                row(1004),
                ("dismissed".into(), Some("review CONCERNS, closed by age 2026-12-24, fix not verified".into()))
            );
            assert_eq!(
                row(1005),
                ("dismissed".into(), Some("review CONCERNS, closed by age 2026-12-24, fix not verified".into()))
            );
            assert_eq!(row(1006), ("dismissed".into(), Some(ABSORBED_BY_PARENT_REASON.into())));

            // Audit reason for rule 3 must NEVER say "absorbed by parent".
            let audit_1004: String = db
                .query_row("SELECT reason FROM bot_todo_status_cleanups WHERE todo_id=1004", [], |r| r.get(0))
                .unwrap();
            assert!(!audit_1004.contains(ABSORBED_BY_PARENT_REASON));

            // Alpha's rollup todo fits all ids cleanly.
            let alpha_added = res1.added_todos.iter().find(|a| a.bot == "alpha").unwrap();
            let alpha_todo = one(&db, "alpha", alpha_added.todo_id).unwrap().unwrap();
            assert_eq!(alpha_todo.status, "queued");
            assert_eq!(alpha_todo.title, "Check 2 old review findings");
            assert_eq!(
                alpha_todo.detail.as_deref(),
                Some("ids #1004, #1005; start with security, payments and production; reopen what is still broken")
            );

            // Beta's rollup todo overflows DETAIL_MAX_CHARS -> capped at real limit and names ids file.
            let beta_added = res1.added_todos.iter().find(|a| a.bot == "beta").unwrap();
            let beta_todo = one(&db, "beta", beta_added.todo_id).unwrap().unwrap();
            assert_eq!(beta_todo.status, "queued");
            assert_eq!(beta_todo.title, "Check 100 old review findings");
            let beta_detail = beta_todo.detail.as_deref().unwrap();
            assert!(beta_detail.chars().count() <= DETAIL_MAX_CHARS);
            assert!(beta_detail.contains("more in "));
            assert!(beta_detail.contains("ids1.json"));
            assert!(beta_detail.ends_with(ROLLUP_DETAIL_SUFFIX));

            // All 100 beta ids are preserved in ids1.json (no id lost silently).
            let ids_file_json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&ids1).unwrap()).unwrap();
            let beta_recorded = ids_file_json["added_todos"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["bot"] == "beta")
                .unwrap()["dismissed_ids"]
                .as_array()
                .unwrap();
            assert_eq!(beta_recorded.len(), 100);
        }

        // Second apply must not re-touch rows or add a second rollup todo.
        let backup2 = dir.path().join("b2.sqlite3");
        let ids2 = dir.path().join("ids2.json");
        let res2 = cleanup_helper_in_review_apply(
            history.file(),
            &backup2,
            &ids2,
            CLEANUP_HELPER_BATCH,
            Some(cutoff),
            None,
            now + 1000,
        )
        .unwrap();
        assert_eq!(res2.changed, 0);
        assert!(res2.added_todos.is_empty());

        // Touch beta's rollup todo; leave alpha's untouched. Undo must remove alpha's and keep beta's.
        let alpha_added_id = res1.added_todos.iter().find(|a| a.bot == "alpha").unwrap().todo_id;
        let beta_added_id = res1.added_todos.iter().find(|a| a.bot == "beta").unwrap().todo_id;
        {
            let db = history.db().unwrap();
            transition(&db, "beta", beta_added_id, "in_progress", None, None, now + 5_000)
                .unwrap()
                .unwrap();
            let undone = cleanup_helper_in_review_undo(&db, CLEANUP_HELPER_BATCH).unwrap();
            assert_eq!(undone.restored, 106);
            assert_eq!(undone.removed_added, 1);
            assert_eq!(undone.kept_added, 1);
            assert!(one(&db, "alpha", alpha_added_id).unwrap().is_none());
            assert_eq!(one(&db, "beta", beta_added_id).unwrap().unwrap().status, "in_progress");
            let status_1004: String = db
                .query_row("SELECT status FROM bot_todos WHERE id=1004", [], |r| r.get(0))
                .unwrap();
            assert_eq!(status_1004, "in_review");
        }
    }

    #[test]
    fn one_time_cleanup_triggers_no_wake_and_surfaces_on_next_turn() {
        let (dir, history) = setup();
        // Daytime timestamp (12:00 UTC) so quiet-hours gate does not mask wakes.
        let now: i64 = chrono::DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let cutoff = now - CLEANUP_CONCERNS_CUTOFF_MS;
        let older = cutoff - 60_000;
        let newer = cutoff + 60_000;
        let backoff_until = now + 48 * 3_600_000;

        {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "UPDATE bots SET takes_initiative = 1, takes_messages = 1 WHERE id IN ('alpha', 'beta');
                 INSERT INTO bot_missions(bot,objective,state,interval_seconds,next_ms,report_due_ms,created_ms,updated_ms,wake_mode,consecutive_low_value,backoff_until_ms)
                 VALUES
                   ('alpha','Chief patrol','active',3600,{now},{now}+86400000,{older},{older},'self_timer',0,NULL),
                   ('beta','Worker mission','active',3600,{now},{now}+86400000,{older},{older},'main_directed',2,{backoff_until});
                 INSERT INTO bot_todos(id,bot,title,status,source,created_ms,updated_ms)
                 VALUES (5000,'beta','Parent task waiting on child','in_review','bot',{older},{older});"
            ))
            .unwrap();
            // Alpha (main): old CONCERNS (adds rollup todo) + FAIL (reopens)
            seed_helper_review_case(
                &db, 5001, 5001, 6001, "alpha", "Alpha old concerns", "Review CONCERNS — old",
                older, older + 500, None,
            );
            seed_helper_review_case(
                &db, 5002, 5002, 6002, "alpha", "Alpha FAIL review", "Awaiting review",
                older, older + 500, Some("FAIL\nRegression"),
            );
            // Beta (worker): fresh CONCERNS (reopens), old CONCERNS (adds rollup todo),
            // and absorbed row with parent_id=5000 (tests unblock-after-dismissal does not reset backoff).
            seed_helper_review_case(
                &db, 5003, 5003, 6003, "beta", "Beta fresh concerns", "Review CONCERNS — recent",
                newer, newer + 500, None,
            );
            seed_helper_review_case(
                &db, 5004, 5004, 6004, "beta", "Beta old concerns", "Review CONCERNS — old",
                older, older + 500, None,
            );
            seed_helper_review_case(
                &db, 5005, 5005, 6005, "beta", "Beta absorbed child", "Awaiting review",
                older, older + 500, None,
            );
            db.execute("UPDATE bot_todos SET parent_id = 5000 WHERE id = 5005", []).unwrap();
            // Put beta's parent in queued state so if notify_dismissal_unblocks ran it would reset backoff.
            db.execute("UPDATE bot_todos SET status = 'queued' WHERE id = 5000", []).unwrap();
            // Also make beta's parent depend on a still-open dummy? Actually keep 5000 done-blocked?
            // Wait: 5000 itself is queued so to isolate beta wakes, put 5000 as blocked by an open todo?
            // Better: keep 5000 as 'done' is not actionable; put 5000 as 'in_review' with a child?
            // Wait: actionable(&p) requires status queued/in_progress; to test notify_dismissal_unblocks
            // without 5000 itself causing a todo nudge, set beta's parent 5000 to queued ONLY for
            // backoff check, OR test a separate bot? Even cleaner: remove 5000 after verifying backoff!
        }

        // First verify apply itself does NOT reset beta's mission backoff via notify_dismissal_unblocks.
        let backup = dir.path().join("nw-backup.sqlite3");
        let ids_out = dir.path().join("nw-ids.json");
        let res = cleanup_helper_in_review_apply(
            history.file(),
            &backup,
            &ids_out,
            CLEANUP_HELPER_BATCH,
            Some(cutoff),
            None,
            now,
        )
        .unwrap();
        assert_eq!(res.changed, 5);
        assert_eq!(res.added_todos.len(), 2);

        {
            let db = history.db().unwrap();
            // Path 5: unblocks after dismissal must NOT have reset beta's backoff.
            let beta_backoff: Option<i64> = db
                .query_row("SELECT backoff_until_ms FROM bot_missions WHERE bot='beta'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(beta_backoff, Some(backoff_until), "apply must not reset mission backoff on dismissal");
            // Mark helper test parent 5000 done so it doesn't count as an unrelated user/bot todo.
            db.execute("UPDATE bot_todos SET status='done', updated_ms=?1 WHERE id=5000", [older]).unwrap();
        }

        // Path 1 & 2: Todo nudges & daily cleanup (immediately and +2h later) -> 0 wakes.
        assert_eq!(tick(&history, now + 120_000), 0, "no todo nudge or daily cleanup right after apply");
        assert_eq!(tick(&history, now + 2 * 3_600_000), 0, "no todo nudge or daily cleanup 2h later");

        // Path 3 & 4: Mission digest, backoff reset, all-quiet skip, and stalled todos (>24h later -> +30h).
        let later = now + 30 * 3_600_000;
        {
            let db = history.db().unwrap();
            let digest = super::super::missions::fleet_digest(&db, "alpha", later).unwrap();
            assert_eq!(digest.main_ready_todos, 0, "passive rollup & reopened rows must not count as main_ready_todos");
            assert_eq!(digest.main_stale_todos, 0, "passive rollup & reopened rows must not count as main_stale_todos");
            assert_eq!(digest.cleanup_due_count, 0, "passive rollup & reopened rows must not trigger cleanup_due");
            assert_eq!(digest.eligible_count, 0, "backed-off worker must remain skipped");
            let beta_entry = digest.entries.iter().find(|e| e.bot == "Beta").unwrap();
            assert_eq!(beta_entry.ready_todos, 0);
            assert_eq!(beta_entry.stale_todos, 0);
            assert_eq!(beta_entry.new_delta.todos_new, 0);
            assert!(!beta_entry.cleanup_due);
        }

        // Run missions::advance on main bot (alpha) — must skip as all_quiet and enqueue 0 outbox items.
        let admitted = crate::bots::testing::at(&history, later, &crate::bots::Settings::default(), |ctx| {
            super::super::missions::advance(ctx, Some(&[]), false)
        });
        assert_eq!(admitted, 0, "main mission must skip all-quiet, not wake");

        {
            let db = history.db().unwrap();
            let pending_outbox: i64 = db
                .query_row("SELECT count(*) FROM bot_outbox WHERE state='pending'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(pending_outbox, 0, "no outbox wakes may be queued by apply");
            let beta_backoff_after: Option<i64> = db
                .query_row("SELECT backoff_until_ms FROM bot_missions WHERE bot='beta'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(beta_backoff_after, Some(backoff_until), "mission backoff must remain intact");

            // Visibility on next normal turn: BOTH reopened rows AND the new queued rollup todos
            // appear in notes::todo_context (Turn-1 / with_live_todos) and list_text (todo_list).
            let alpha_ctx = super::super::notes::todo_context(&db, "alpha").unwrap();
            assert!(alpha_ctx.contains("Alpha FAIL review"), "reopened FAIL must appear on next turn: {alpha_ctx}");
            assert!(alpha_ctx.contains("Check 1 old review findings"), "rollup todo must appear on next turn: {alpha_ctx}");

            let beta_ctx = super::super::notes::todo_context(&db, "beta").unwrap();
            assert!(beta_ctx.contains("Beta fresh concerns"), "reopened fresh CONCERNS must appear on next turn: {beta_ctx}");
            assert!(beta_ctx.contains("Check 1 old review findings"), "rollup todo must appear on next turn: {beta_ctx}");

            let alpha_bot = super::super::one(&db, "alpha").unwrap().unwrap();
            let alpha_list = list_text(&db, &alpha_bot).unwrap();
            assert!(alpha_list.contains("Alpha FAIL review") && alpha_list.contains("Check 1 old review findings"));
        }
    }

    #[test]
    fn one_time_cleanup_expect_file_skips_changed_and_polish_review_text() {
        let (dir, history) = setup();
        let now: i64 = chrono::DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let cutoff = now - CLEANUP_CONCERNS_CUTOFF_MS;
        let older = cutoff - 60_000;

        {
            let db = history.db().unwrap();
            // Polish review texts including multi-byte chars crossing byte 8.
            seed_helper_review_case(
                &db, 7001, 7001, 8001, "alpha", "Płatności — stary przegląd", "Awaiting review",
                older, older + 500, Some("CONCERNS\nBłąd w płatnościach: żółć gęślą jaźń"),
            );
            seed_helper_review_case(
                &db, 7002, 7002, 8002, "alpha", "Bezpieczeństwo — awaria", "Awaiting review",
                older, older + 500, Some("FAIL\nKrytyczny błąd w żądaniu — ążśźęćńół"),
            );
            seed_helper_review_case(
                &db, 7003, 7003, 8003, "alpha", "Zwykły tekst po polsku", "Awaiting review",
                older, older + 500, Some("Żółć gęślą jaźń — brak słowa werdyktu"),
            );
            seed_helper_review_case(
                &db, 7004, 7004, 8004, "alpha", "Row that will change updated_ms", "Review CONCERNS — old",
                older, older + 500, None,
            );
            seed_helper_review_case(
                &db, 7005, 7005, 8005, "alpha", "Row that will move to done", "Awaiting review",
                older, older + 500, None,
            );
        }

        // Freeze dry-run report to expect.json.
        let expect_path = dir.path().join("expect.json");
        {
            let db = history.db().unwrap();
            let dry = cleanup_helper_in_review_dry_run(&db, cutoff, now).unwrap();
            assert_eq!(dry.outcomes.get("dismiss_by_age:review_concerns"), Some(&vec![7001, 7004]));
            assert_eq!(dry.outcomes.get("reopen_to_bot:review_fail"), Some(&vec![7002]));
            assert_eq!(
                dry.outcomes.get("dismiss_absorbed_by_parent:parent_chain_review_replied"),
                Some(&vec![7003])
            );
            std::fs::write(&expect_path, serde_json::to_string_pretty(&dry).unwrap()).unwrap();

            // Mutate DB after dry-run:
            // - 7004 changes updated_ms
            db.execute("UPDATE bot_todos SET updated_ms = ?1 WHERE id = 7004", [older + 123]).unwrap();
            // - 7005 moves out of in_review
            db.execute("UPDATE bot_todos SET status = 'done', updated_ms = ?1 WHERE id = 7005", [now - 10]).unwrap();
            // - 7006 is a brand-new row missing from expect.json
            seed_helper_review_case(
                &db, 7006, 7006, 8006, "alpha", "Brand new after dry run", "Review CONCERNS — old",
                older, older + 500, None,
            );
        }

        let backup = dir.path().join("exp-backup.sqlite3");
        let ids_out = dir.path().join("exp-ids.json");
        let res = cleanup_helper_in_review_apply(
            history.file(),
            &backup,
            &ids_out,
            CLEANUP_HELPER_BATCH,
            None, // derived from expect_path
            Some(&expect_path),
            now,
        )
        .unwrap();

        assert_eq!(res.cutoff_ms, cutoff);
        assert_eq!(res.skipped_ids, vec![7004, 7005, 7006]);
        assert_eq!(res.changed, 3); // 7001, 7002, 7003
        assert_eq!(res.added_todos.len(), 1);
        assert_eq!(res.added_todos[0].dismissed_ids, vec![7001]);

        let db = history.db().unwrap();
        let status = |id: i64| -> String {
            db.query_row("SELECT status FROM bot_todos WHERE id=?1", [id], |r| r.get(0)).unwrap()
        };
        assert_eq!(status(7001), "dismissed");
        assert_eq!(status(7002), "in_progress");
        assert_eq!(status(7003), "dismissed");
        assert_eq!(status(7004), "in_review", "changed updated_ms must be skipped");
        assert_eq!(status(7005), "done", "moved row stays done");
        assert_eq!(status(7006), "in_review", "row missing from expect-file must be skipped");
    }

    #[test]
    fn one_time_cleanup_synthetic_800_rows_dry_run_and_apply() {
        let (dir, history) = setup();
        let now: i64 = chrono::DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let cutoff = now - CLEANUP_CONCERNS_CUTOFF_MS;
        let older = cutoff - 86_400_000;
        let newer = cutoff + 86_400_000;

        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bots (id, name, agent_name, main, created_ms, updated_ms)
                 VALUES ('gamma', 'Gamma', 'gamma-3', 0, 1000, 1000),
                        ('delta', 'Delta', 'delta-4', 0, 1000, 1000);",
            )
            .unwrap();
            let tx = rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate).unwrap();
            let bots = ["alpha", "beta", "gamma", "delta"];
            // Seed 800 synthetic helper in_review rows:
            // - 0..240: old CONCERNS (60 per bot -> triggers detail overflow on every bot!)
            // - 240..320: fresh CONCERNS (reopen)
            // - 320..360: old FAIL (reopen)
            // - 360..720: absorbed direct replied (dismiss_absorbed_by_parent)
            // - 720..800: unreplied (leave_open)
            for i in 0..800i64 {
                let id = 10_000 + i;
                let bot = bots[(i as usize) % bots.len()];
                if i < 240 {
                    seed_helper_review_case(
                        &tx, id, id, 20_000 + i, bot, &format!("Old concerns #{i}"),
                        "Review CONCERNS — old", older - i * 100, older - i * 100 + 50, None,
                    );
                } else if i < 320 {
                    seed_helper_review_case(
                        &tx, id, id, 20_000 + i, bot, &format!("Fresh concerns #{i}"),
                        "Review CONCERNS — fresh", newer + i * 100, newer + i * 100 + 50, None,
                    );
                } else if i < 360 {
                    seed_helper_review_case(
                        &tx, id, id, 20_000 + i, bot, &format!("Fail #{i}"),
                        "Awaiting review", older - i * 100, older - i * 100 + 50,
                        Some("FAIL\nCheck failed"),
                    );
                } else if i < 720 {
                    seed_helper_review_case(
                        &tx, id, id, 20_000 + i, bot, &format!("Absorbed #{i}"),
                        "Awaiting review", older - i * 100, older - i * 100 + 50, None,
                    );
                } else {
                    // Unreplied followup -> leave_open:parent_never_replied
                    let key = format!("h-{id}");
                    let addr = format!("t-{id}");
                    tx.execute(
                        "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
                         VALUES (?1,?2,'c',?3,?4,'helper','task','sent','open',?4)",
                        params![id, key, addr, older],
                    ).unwrap();
                    tx.execute(
                        "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review)
                         VALUES (?1,'root-p',?2,'easy','code','m',0)",
                        params![id, format!("w{id}")],
                    ).unwrap();
                    tx.execute(
                        "INSERT INTO bot_todos(id,bot,title,status,source,helper_launch,helper_name,detail,created_ms,updated_ms)
                         VALUES (?1,?2,?3,'in_review','helper',?4,'w','Awaiting review',?5,?5)",
                        params![id, bot, format!("Open #{i}"), id, older],
                    ).unwrap();
                    tx.execute(
                        "INSERT INTO bot_outbox(id,bot,cause,text,state,outcome,created_ms,typed_ms,give_up_ms)
                         VALUES (?1,?2,'outcome','u','typed',NULL,?3,?4,?5)",
                        params![20_000 + i, bot, older + 10, older + 20, now],
                    ).unwrap();
                    tx.execute(
                        "INSERT INTO helper_followups(task,launch,bot,instruction,outbox,cancelled)
                         VALUES (?1,?1,?2,'',?3,0)",
                        params![id, bot, 20_000 + i],
                    ).unwrap();
                }
            }
            tx.commit().unwrap();
        }

        let expect_path = dir.path().join("dry-800.json");
        let dry = {
            let db = history.db().unwrap();
            cleanup_helper_in_review_dry_run(&db, cutoff, now).unwrap()
        };
        assert_eq!(dry.total_helper_in_review, 800);
        assert_eq!(dry.counts.get("dismiss_by_age:review_concerns"), Some(&240));
        assert_eq!(dry.counts.get("reopen_to_bot:review_concerns"), Some(&80));
        assert_eq!(dry.counts.get("reopen_to_bot:review_fail"), Some(&40));
        assert_eq!(dry.counts.get("dismiss_absorbed_by_parent:parent_followup_replied"), Some(&360));
        assert_eq!(dry.counts.get("leave_open:parent_never_replied"), Some(&80));
        assert_eq!(dry.row_updated_ms.len(), 800);
        std::fs::write(&expect_path, serde_json::to_string_pretty(&dry).unwrap()).unwrap();

        let backup = dir.path().join("backup-800.sqlite3");
        let ids_out = dir.path().join("ids-800.json");
        let applied = cleanup_helper_in_review_apply(
            history.file(),
            &backup,
            &ids_out,
            CLEANUP_HELPER_BATCH,
            None,
            Some(&expect_path),
            now,
        )
        .unwrap();
        assert_eq!(applied.changed, 720);
        assert_eq!(applied.skipped_ids.len(), 0);
        assert_eq!(applied.added_todos.len(), 4);
        {
            let db = history.db().unwrap();
            for added in &applied.added_todos {
                assert_eq!(added.count, 60);
                let todo = one(&db, &added.bot, added.todo_id).unwrap().unwrap();
                assert_eq!(todo.title, "Check 60 old review findings");
                let det = todo.detail.as_deref().unwrap();
                assert!(det.chars().count() <= DETAIL_MAX_CHARS);
                assert!(det.contains("ids-800.json"));
            }
            let undone = cleanup_helper_in_review_undo(&db, CLEANUP_HELPER_BATCH).unwrap();
            assert_eq!(undone.restored, 720);
            assert_eq!(undone.removed_added, 4);
            assert_eq!(undone.kept_added, 0);
        }
    }

    const HOUR: i64 = 3_600_000;
    const LEFTOVER_NOW: i64 = 1_000 * HOUR;

    /// A finished helper of `bot` whose answer the bot never replied to.
    fn seed_leftover(db: &Connection, id: i64, bot: &str, updated_ms: i64) {
        seed_helper_review_case(
            db, id, id, id + 10_000, bot, &format!("Secret task {id}"), "Awaiting review",
            updated_ms, updated_ms, None,
        );
        db.execute("UPDATE bot_outbox SET outcome = NULL WHERE id = ?1", [id + 10_000]).unwrap();
    }

    fn seed_answer(db: &Connection, id: i64, source: &str, text: &str) {
        db.execute(
            "INSERT INTO journal(id,reply_for,core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
             SELECT ?1 + 50000, launch_key, core_id, address, created_ms, agent, 'reply', 'saved', ?2, ?3, at_ms
             FROM journal WHERE id = ?1",
            params![id, text, source],
        )
        .unwrap();
    }

    /// One row for every outcome: 1-3 are leftovers, 4-9 must stay.
    fn seed_every_reason(db: &Connection, base: i64, bot: &str, at: i64) {
        for n in 1..=9 {
            seed_leftover(db, base + n, bot, at);
        }
        let run = |sql: &str, n: i64| assert_eq!(db.execute(sql, [n]).unwrap(), 1, "{sql}");
        run("UPDATE helper_followups SET cancelled = 1 WHERE launch = ?1", base + 2);
        run("UPDATE bot_outbox SET state = 'failed' WHERE id = ?1", base + 10_003);
        run("UPDATE bot_outbox SET state = 'deferred', typed_ms = NULL WHERE id = ?1", base + 10_004);
        run("UPDATE bot_outbox SET state = 'pending', typed_ms = NULL WHERE id = ?1", base + 10_005);
        run("UPDATE bot_outbox SET outcome = 'replied', typed_ms = 1 WHERE id = ?1", base + 10_006);
        run(
            "INSERT INTO helper_review_chains(source_launch,source_task,bot,base,source_name,source_summary,instruction,state,created_ms)
             SELECT launch,launch,bot,'main','s','sum','','running',1 FROM helper_followups WHERE launch = ?1",
            base + 7,
        );
        run("UPDATE bot_todos SET helper_launch = NULL WHERE id = ?1", base + 8);
        // Old Todo, but the bot got the answer only an hour ago.
        db.execute("UPDATE bot_outbox SET typed_ms = ?2 WHERE id = ?1", params![base + 10_009, LEFTOVER_NOW - HOUR])
            .unwrap();
    }

    fn todo_state(db: &Connection, id: i64) -> (String, Option<String>, i64) {
        db.query_row("SELECT status, detail, updated_ms FROM bot_todos WHERE id = ?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
    }

    fn in_review(db: &Connection) -> Vec<i64> {
        db.prepare("SELECT id FROM bot_todos WHERE status = 'in_review' ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn count(db: &Connection, from: &str) -> i64 {
        db.query_row(&format!("SELECT count(*) FROM {from}"), [], |r| r.get(0)).unwrap()
    }

    struct Move {
        dir: tempfile::TempDir,
        history: History,
    }

    impl Move {
        fn new() -> Self {
            let (dir, history) = setup();
            Self { dir, history }
        }

        fn files(&self) -> std::path::PathBuf {
            self.dir.path().join("private").join("results")
        }

        fn run_with(
            &self,
            batch: &str,
            dry_run: bool,
            meanwhile: impl FnOnce(&Connection) -> rusqlite::Result<()>,
        ) -> Result<MoveLeftoversResult, String> {
            move_leftovers_with(
                &MoveLeftovers {
                    db_path: self.history.file(),
                    files_dir: &self.files(),
                    backup_path: &self.dir.path().join(format!("{batch}.sqlite3")),
                    batch,
                    older_than_hours: LEFTOVER_DEFAULT_HOURS,
                    dry_run,
                    now_ms: LEFTOVER_NOW,
                },
                meanwhile,
            )
            .map_err(|e| e.to_string())
        }

        fn run(&self, batch: &str) -> Result<MoveLeftoversResult, String> {
            self.run_with(batch, false, |_| Ok(()))
        }
    }

    #[test]
    fn leftovers_move_once_per_reason_and_age_without_waking_anyone() {
        use std::os::unix::fs::PermissionsExt;
        let m = Move::new();
        let old = LEFTOVER_NOW - 24 * HOUR;
        {
            let db = m.history.db().unwrap();
            seed_every_reason(&db, 100, "alpha", old);
            seed_leftover(&db, 120, "alpha", old + 1); // one millisecond too young
            seed_leftover(&db, 130, "beta", old);
            seed_leftover(&db, 140, "gone", old);
            seed_answer(&db, 101, "Codex", "Found ```a``` hole\n# Not a heading");
            seed_answer(&db, 102, crate::helpers::STOPPED_SOURCE, "half done");
            // A FAIL verdict nobody answered moves too, and the file says so.
            db.execute("UPDATE bot_todos SET detail = 'Review FAIL — needs fixes' WHERE id = 103", []).unwrap();
        }
        let left = BTreeMap::from([("bot_removed", vec![140])]);

        let dry = m.run_with("one", true, |_| panic!("a dry run writes nothing")).unwrap();
        assert_eq!((dry.moved, &dry.backup_path, &dry.left_ids), (4, &None, &left));
        assert_eq!(dry.bots[0], MovedForBot { bot: "alpha".into(), todo_id: None, count: 3, ids: vec![101, 102, 103] });
        assert!(!m.files().exists() && !m.dir.path().join("one.sqlite3").exists());
        assert_eq!(in_review(&m.history.db().unwrap()).len(), 12);

        let done = m.run("one").unwrap();
        assert_eq!((done.moved, &done.left_ids), (4, &left));
        assert!(done.changed_meanwhile_ids.is_empty());
        let printed = serde_json::to_string(&done).unwrap();
        assert!(!printed.contains("Secret") && !printed.contains("hole"), "{printed}");

        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let file = m.files().join("leftover-helper-results-Alpha.md");
        assert_eq!((mode(&m.files()), mode(&file)), (0o700, 0o600));
        assert_eq!(mode(&m.dir.path().join("one.sqlite3")), 0o600);
        let text = std::fs::read_to_string(&file).unwrap();
        for part in [
            "#todo-101: w101", "Waiting since: 1970-02-10", "Secret task 101", "Last stored answer",
            "````text\nFound ```a``` hole\n# Not a heading\n````", "#todo-102: w102",
            "No final answer is stored; the helper ended first.", "half done",
            "Review verdict: Fail", "No answer is stored for this helper.",
        ] {
            assert!(text.contains(part), "{part}\n{text}");
        }
        assert!(!text.contains("#todo-104"));

        let db = m.history.db().unwrap();
        let backup = Connection::open(m.dir.path().join("one.sqlite3")).unwrap();
        assert_eq!(in_review(&backup).len(), 12, "the backup comes first");
        assert_eq!(in_review(&db), [104, 105, 106, 107, 108, 109, 120, 140]);
        let id = done.bots[0].todo_id.unwrap();
        for moved in [101, 102, 103] {
            let (status, detail, at) = todo_state(&db, moved);
            assert_eq!((status.as_str(), at), ("dismissed", LEFTOVER_NOW));
            assert_eq!(detail.unwrap(), format!("Leftover, moved to #todo-{id}, result not verified"));
        }
        let todo = one(&db, "alpha", id).unwrap().unwrap();
        assert_eq!(
            todo.title,
            "Check 3 leftover helper results: finish or reopen what still matters, dismiss the rest with a reason"
        );
        assert_eq!((todo.status.as_str(), todo.source.as_str()), ("queued", "bot"));
        let detail = todo.detail.unwrap();
        assert!(detail.contains(file.to_str().unwrap()), "{detail}");
        assert!(detail.contains("Security, payments and production first"));

        // Nothing is woken: not by the scheduler hours later, nor by a person's own wake request.
        let sent = count(&db, "bot_outbox");
        assert_eq!(head(&db, "alpha").unwrap(), None);
        assert_eq!(count(&db, "bot_todo_wakes"), 0);
        drop(db);
        for hours in [0, 1, 30] {
            assert_eq!(tick(&m.history, LEFTOVER_NOW + hours * HOUR), 0);
        }
        crate::bots::testing::at(&m.history, LEFTOVER_NOW, &Default::default(), |ctx| user_wake(ctx, "alpha"));
        let db = m.history.db().unwrap();
        assert_eq!((count(&db, "bot_outbox"), count(&db, "bot_todo_wakes")), (sent, 0));

        // Once the bot changes it, it is ordinary work and the scheduler does start it.
        db.execute("UPDATE bot_todos SET updated_ms = updated_ms + 1 WHERE id = ?1", [id]).unwrap();
        assert_eq!(head(&db, "alpha").unwrap(), Some(id));
    }

    #[test]
    fn leftovers_second_run_and_undo_with_touched_and_untouched_todos() {
        let m = Move::new();
        let old = LEFTOVER_NOW - 72 * HOUR;
        for (id, bot) in [(1, "alpha"), (2, "alpha"), (3, "beta"), (4, "beta")] {
            seed_leftover(&m.history.db().unwrap(), 200 + id, bot, old);
        }
        let done = m.run("one").unwrap();
        assert_eq!(done.moved, 4);
        let todos = count(&m.history.db().unwrap(), "bot_todos");
        assert!(m.run("one").unwrap_err().contains("exists already"));
        for reserved in ["", SWEEP_HELPER_BATCH, CLEANUP_HELPER_BATCH, "sweep_48h_leftovers:7"] {
            assert!(m.run(reserved).unwrap_err().contains("reserved"), "{reserved}");
        }
        let again = m.run("two").unwrap();
        assert_eq!((again.moved, again.bots.len(), again.backup_path), (0, 0, None));

        let db = m.history.db().unwrap();
        assert_eq!(count(&db, "bot_todos"), todos, "a second run adds nothing");
        // Beta started its Todo and took one result up again.
        let (alpha, beta) = (done.bots[0].todo_id.unwrap(), done.bots[1].todo_id.unwrap());
        transition(&db, "beta", beta, "in_progress", None, None, LEFTOVER_NOW + 1).unwrap().unwrap();
        transition(&db, "beta", 204, "in_progress", None, None, LEFTOVER_NOW + 1).unwrap().unwrap();
        let undone = cleanup_helper_in_review_undo(&db, "one").unwrap();
        assert_eq!(undone, HelperCleanupUndoResult { restored: 3, removed_added: 1, kept_added: 1 });
        for id in [201, 202, 203] {
            assert_eq!(todo_state(&db, id), ("in_review".into(), Some("Awaiting review".into()), old));
        }
        assert_eq!(todo_state(&db, 204).0, "in_progress");
        assert!(one(&db, "alpha", alpha).unwrap().is_none());
        assert_eq!(todo_state(&db, beta).0, "in_progress");
        drop(db);
        // The files of the undone run are never overwritten.
        assert!(m.run("three").unwrap_err().contains("exists already"));
        assert_eq!(in_review(&m.history.db().unwrap()), [201, 202, 203]);
    }

    #[test]
    fn leftovers_changed_meanwhile_are_skipped_and_a_failed_step_leaves_nothing() {
        let m = Move::new();
        let old = LEFTOVER_NOW - 72 * HOUR;
        for (id, bot) in [(1, "alpha"), (2, "alpha"), (3, "alpha"), (4, "beta")] {
            seed_leftover(&m.history.db().unwrap(), 300 + id, bot, old);
        }
        let before = count(&m.history.db().unwrap(), "bot_todos");

        // The transaction cannot finish: Alpha's part is already done when Beta's fails.
        let broken = m.run_with("broken", false, |db| {
            db.execute_batch(
                "CREATE TRIGGER stop BEFORE UPDATE ON bot_todos WHEN OLD.id = 304
                 BEGIN SELECT raise(ABORT, 'disk full'); END;",
            )
        });
        assert!(broken.unwrap_err().contains("disk full"));
        {
            let db = m.history.db().unwrap();
            db.execute_batch("DROP TRIGGER stop").unwrap();
            assert_eq!(in_review(&db), [301, 302, 303, 304]);
            assert_eq!(count(&db, "bot_todos"), before);
            assert_eq!(count(&db, "bot_todo_status_cleanups") + count(&db, "bot_todo_cleanup_added"), 0);
        }
        assert!(!m.files().exists(), "its files are gone too");

        // 301 is taken up, 302 gets a new answer, and Beta's only row is finished.
        let done = m
            .run_with("one", false, |db| {
                seed_answer(db, 302, "Codex", "late answer");
                db.execute("UPDATE bot_todos SET status = 'in_progress', updated_ms = 5 WHERE id = 301", [])?;
                db.execute("UPDATE bot_todos SET status = 'done', updated_ms = 5 WHERE id = 304", [])?;
                Ok(())
            })
            .unwrap();
        assert_eq!((done.moved, done.changed_meanwhile_ids), (1, vec![301, 302, 304]));
        assert_eq!(done.bots.len(), 1);
        let files: Vec<_> = std::fs::read_dir(m.files()).unwrap().map(|f| f.unwrap().path()).collect();
        assert_eq!(files.len(), 1, "no file for a bot with nothing left");
        let text = std::fs::read_to_string(&files[0]).unwrap();
        assert!(text.contains("1 result,") && text.contains("#todo-303") && !text.contains("#todo-302"));
        let db = m.history.db().unwrap();
        assert_eq!(todo_state(&db, 301).0, "in_progress");
        assert_eq!(todo_state(&db, 302).0, "in_review");
        assert_eq!(todo_state(&db, 304).0, "done");
    }

    #[test]
    fn leftover_files_get_safe_distinct_names_and_a_private_folder() {
        use std::os::unix::fs::PermissionsExt;
        let m = Move::new();
        {
            let db = m.history.db().unwrap();
            for (n, name) in ["../Ops / Team", "ops team", "Żółć", "Üé"].iter().enumerate() {
                let bot = format!("b{n}");
                db.execute(
                    "INSERT INTO bots (id, name, agent_name, main, created_ms, updated_ms) VALUES (?1, ?2, ?1, 0, 1, 1)",
                    params![bot, name],
                )
                .unwrap();
                seed_leftover(&db, 400 + n as i64, &bot, 1000);
            }
        }
        std::fs::create_dir_all(m.files()).unwrap();
        std::fs::set_permissions(m.files(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(m.run("one").unwrap_err().contains("0700"));
        std::fs::set_permissions(m.files(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(m.run("one").unwrap().moved, 4);
        let mut names: Vec<_> = std::fs::read_dir(m.files())
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["Ops-Team", "bot-2", "bot", "ops-team-2"].map(|n| format!("leftover-helper-results-{n}.md"))
        );
    }

    #[test]
    fn leftover_command_reads_its_options_and_prints_only_ids() {
        let m = Move::new();
        seed_leftover(&m.history.db().unwrap(), 501, "alpha", 1000);
        let call = |line: &[&str]| {
            let mut args: Vec<String> = line.iter().map(|a| (*a).to_owned()).collect();
            args.extend(["--db".into(), m.history.file().to_str().unwrap().into()]);
            cleanup_run(&args).map_err(|e| e.to_string())
        };
        let files = m.files();
        let files = files.to_str().unwrap();
        assert!(call(&["--move-leftovers", "--files-dir", files]).unwrap_err().contains("--batch"));
        assert!(call(&["--move-leftovers", "--batch", "x"]).unwrap_err().contains("--files-dir"));
        assert!(call(&["--move-leftovers", "--batch", "x", "--undo"]).unwrap_err().contains("combined"));
        assert!(call(&["--dry-run", "--files-dir", files]).unwrap_err().contains("need --move-leftovers"));
        assert!(call(&["--move-leftovers", "--older-than-hours", "-1"]).unwrap_err().contains("Invalid"));

        let run = ["--move-leftovers", "--batch", "x", "--files-dir", files];
        let too_young = call(&[&run[..], &["--older-than-hours", "4294967295", "--dry-run"]].concat()).unwrap();
        assert!(too_young.contains("\"moved\": 0"), "{too_young}");
        assert!(call(&[&run[..], &["--dry-run"]].concat()).unwrap().contains("\"todo_id\": null"));
        assert_eq!(in_review(&m.history.db().unwrap()), [501]);
        let printed = call(&run).unwrap();
        assert!(printed.contains("501") && !printed.contains("Secret"), "{printed}");
        assert!(call(&["--undo", "--batch", "x"]).unwrap().contains("\"restored\": 1"));
        assert_eq!(in_review(&m.history.db().unwrap()), [501]);
    }

    #[test]
    fn sweep_collects_unanswered_results_into_one_untouched_todo_per_bot() {
        let (_dir, history) = setup();
        let old = LEFTOVER_NOW - 48 * HOUR;
        {
            let db = history.db().unwrap();
            seed_leftover(&db, 590, "alpha", old); // from before the sweep existed
            db.execute("UPDATE bot_todo_sweep_start SET after_todo_id = 590", []).unwrap();
            seed_every_reason(&db, 600, "alpha", old);
            seed_leftover(&db, 620, "alpha", old + 1);
            seed_leftover(&db, 630, "beta", old);
            for (id, note) in [(640, "Review CONCERNS — fix"), (641, "Review FAIL — fix")] {
                seed_leftover(&db, id, "alpha", old);
                db.execute("UPDATE bot_todos SET detail = ?2 WHERE id = ?1", params![id, note]).unwrap();
            }
        }
        let collected = |bot: &str| -> Vec<BotTodo> {
            open_local(&history.db().unwrap(), bot, 200).unwrap()
        };
        let sent = count(&history.db().unwrap(), "bot_outbox");
        assert_eq!(tick(&history, LEFTOVER_NOW), 0);
        // 606 was answered long ago and flagged afterwards, 640 and 641 carry findings: all stay.
        assert_eq!(
            in_review(&history.db().unwrap()),
            [590, 604, 605, 606, 607, 608, 609, 620, 640, 641]
        );
        let first = collected("alpha").remove(0);
        assert!(first.title.starts_with("Check 3 leftover helper results: finish or reopen"));
        assert_eq!(
            first.detail.as_deref().unwrap(),
            "Security, payments and production first. Read a result with `swarmhub-herdr helper read NAME`: w601, w602, w603"
        );
        assert!(collected("beta")[0].title.starts_with("Check 1 leftover helper result:"));
        assert!(todo_state(&history.db().unwrap(), 601).1.unwrap().contains(&format!("#todo-{}", first.id)));

        // The next sweep finds one more and adds it (609 reached its bot too recently); the one after that changes nothing.
        for hours in [1, 2] {
            assert_eq!(tick(&history, LEFTOVER_NOW + hours * HOUR), 0);
            let todos = collected("alpha");
            assert_eq!(todos.len(), 1);
            assert_eq!((todos[0].id, todos[0].updated_ms), (first.id, first.created_ms));
            assert!(todos[0].title.starts_with("Check 4 leftover"), "{}", todos[0].title);
            assert!(todos[0].detail.as_deref().unwrap().ends_with("w602, w603, w620"));
        }
        assert_eq!(count(&history.db().unwrap(), "bot_outbox"), sent, "nobody was woken");
        assert_eq!(count(&history.db().unwrap(), "bot_todo_wakes"), 0);

        // Once the bot has started it, later results get a Todo of their own.
        let later = LEFTOVER_NOW + 3 * HOUR;
        {
            let db = history.db().unwrap();
            transition(&db, "alpha", first.id, "in_progress", None, None, later).unwrap().unwrap();
            seed_leftover(&db, 650, "alpha", later - 48 * HOUR);
            assert_eq!(sweep_stale_helper_in_review(&db, later).unwrap(), 1);
            assert_eq!(sweep_stale_helper_in_review(&db, later).unwrap(), 0);
        }
        let todos = collected("alpha");
        assert_eq!(todos.len(), 2);
        let second = todos.iter().find(|t| t.id != first.id).unwrap();
        assert!(second.title.starts_with("Check 1 leftover"));

        let db = history.db().unwrap();
        let undo = |id| cleanup_helper_in_review_undo(&db, &format!("{SWEEP_LEFTOVER_BATCH_PREFIX}{id}")).unwrap();
        assert_eq!(undo(second.id), HelperCleanupUndoResult { restored: 1, removed_added: 1, kept_added: 0 });
        assert_eq!(undo(first.id), HelperCleanupUndoResult { restored: 4, removed_added: 0, kept_added: 1 });
        assert_eq!(todo_state(&db, 601), ("in_review".into(), Some("Awaiting review".into()), old));
    }

    #[test]
    fn sweep_detail_names_thirty_helpers_at_most_and_marks_reused_names() {
        let names: Vec<String> = (0..30).map(|n| format!("h{n}")).collect();
        let detail = sweep_leftover_detail(&names, 45);
        assert!(detail.ends_with("h29, +15 more"), "{detail}");
        let long: Vec<String> = (0..30).map(|n| format!("a-helper-name-of-{n:03}")).collect();
        let detail = sweep_leftover_detail(&long, 30);
        assert!(detail.chars().count() <= DETAIL_MAX_CHARS && detail.ends_with(" more"), "{detail}");

        let (_dir, history) = setup();
        let db = history.db().unwrap();
        db.execute("UPDATE bot_todo_sweep_start SET after_todo_id = 0", []).unwrap();
        for id in [701, 702] {
            seed_leftover(&db, id, "alpha", 1000);
            db.execute("UPDATE helpers SET name = 'easy-1' WHERE launch = ?1", [id]).unwrap();
            db.execute("UPDATE bot_todos SET helper_name = 'easy-1' WHERE id = ?1", [id]).unwrap();
        }
        assert_eq!(sweep_stale_helper_in_review(&db, LEFTOVER_NOW).unwrap(), 2);
        let detail = open_local(&db, "alpha", 9).unwrap()[0].detail.clone().unwrap();
        assert!(detail.ends_with("NAME`: easy-1 (older one, #todo-701), easy-1"), "{detail}");
    }

    #[test]
    fn sweep_dismisses_failed_helper_todos_after_seven_days_but_never_a_failed_review() {
        let (_dir, history) = setup();
        let old = LEFTOVER_NOW - FAILED_HELPER_KEEP_MS;
        {
            let db = history.db().unwrap();
            // The start mark of the in_review sweep does not hold these back.
            db.execute("UPDATE bot_todo_sweep_start SET after_todo_id = 10000", []).unwrap();
            for id in 901..=907 {
                seed_leftover(&db, id, "alpha", old);
            }
            // Its review said FAIL, and the reason it failed for later does not repeat that.
            seed_helper_review_case(
                &db, 908, 908, 10_908, "alpha", "Failed by its review", "Timed out after 30m without answering",
                old, old, Some("FAIL\nBroken."),
            );
            db.execute("UPDATE bot_todos SET status = 'failed', detail = 'Timed out after 30m without answering'", [])
                .unwrap();
            for sql in [
                "UPDATE bot_todos SET detail = NULL WHERE id = 902".to_owned(),
                format!("UPDATE bot_todos SET detail = '{REVIEW_FAIL_DETAIL}' WHERE id = 903"),
                format!("UPDATE bot_todos SET updated_ms = {} WHERE id = 904", old + 1),
                "UPDATE bot_todos SET source = 'bot', helper_launch = NULL WHERE id = 905".to_owned(),
                "INSERT INTO bot_todos(id,bot,title,status,source,created_ms,updated_ms)
                 VALUES(950,'alpha','Waits for 906','queued','bot',1,1)".to_owned(),
                "INSERT INTO bot_todo_deps(todo_id,depends_on_id) VALUES(950,906)".to_owned(),
                "INSERT INTO bot_todo_status_cleanups VALUES(907,'other','in_review','in_progress',NULL,1,NULL,'r',2)".to_owned(),
            ] {
                assert_eq!(db.execute(&sql, []).unwrap(), 1, "{sql}");
            }
        }
        let progress_before = progress(&history.db().unwrap(), "alpha").unwrap();
        let _ = tick(&history, LEFTOVER_NOW);
        let db = history.db().unwrap();
        let why = "Timed out after 30m without answering";
        assert_eq!(
            todo_state(&db, 901),
            ("dismissed".into(), Some(format!("Failed, closed by age after 7 days: {why}")), LEFTOVER_NOW)
        );
        assert_eq!(
            todo_state(&db, 902).1.as_deref(),
            Some("Failed, closed by age after 7 days: no reason recorded")
        );
        for (id, stays) in [
            (903, "a failed review"), (904, "younger than 7 days"), (905, "a Todo of the bot itself"),
            (906, "another Todo waits for it"), (907, "tracked by another batch"), (908, "a failed chained review"),
        ] {
            assert_eq!(todo_state(&db, id).0, "failed", "{stays}");
        }
        assert_eq!(progress(&db, "alpha").unwrap(), progress_before, "closing by age is no progress of the bot");
        let reason: String = db
            .query_row("SELECT reason FROM bot_todo_status_cleanups WHERE todo_id = 901", [], |r| r.get(0))
            .unwrap();
        assert_eq!(reason, "dismissed by age (failed_helper)");

        assert_eq!(sweep_stale_helper_in_review(&db, LEFTOVER_NOW).unwrap(), 0, "a second run changes nothing");
        let undone = cleanup_helper_in_review_undo(&db, SWEEP_FAILED_HELPER_BATCH).unwrap();
        assert_eq!(undone, HelperCleanupUndoResult { restored: 2, removed_added: 0, kept_added: 0 });
        assert_eq!(todo_state(&db, 901), ("failed".into(), Some(why.into()), old));
    }

    #[test]
    fn idle_review_findings_move_to_a_todo_that_wakes_the_bot() {
        let (_dir, history) = setup();
        let old = LEFTOVER_NOW - STALE_IN_PROGRESS_MS;
        {
            let db = history.db().unwrap();
            // From before the start mark of the in_review sweep, as the oldest live ones are.
            db.execute("UPDATE bot_todo_sweep_start SET after_todo_id = 10000", []).unwrap();
            for id in 921..=928 {
                seed_leftover(&db, id, "alpha", old);
                seed_answer(&db, id, "Codex", "Finished.");
            }
            // The verdict is only in the answer of the chained review.
            seed_helper_review_case(
                &db, 929, 929, 10_929, "alpha", "Chained work", "", old, old, Some("FAIL\nBroken."),
            );
            seed_answer(&db, 929, "Codex", "Finished.");
            db.execute("UPDATE bot_todos SET status = 'in_progress', detail = ?1", [REVIEW_CONCERNS_DETAIL]).unwrap();
            for sql in [
                "UPDATE bot_todos SET detail = NULL WHERE id IN (922, 929)".to_owned(),
                format!("UPDATE bot_todos SET updated_ms = {} WHERE id = 923", old + 1),
                "DELETE FROM journal WHERE reply_for = 'h-924'".to_owned(),
                // A newer task of the same helper has no answer yet.
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                 SELECT core_id,address,created_ms,agent,'task','sent','Fix it',at_ms FROM journal WHERE id = 925".to_owned(),
                "INSERT INTO helper_review_chains(source_launch,source_task,bot,base,source_name,source_summary,instruction,state,created_ms)
                 VALUES(926,926,'alpha','main','s','sum','','running',1)".to_owned(),
                "UPDATE bot_todos SET bot = 'gone' WHERE id = 927".to_owned(),
                // An earlier sweep opened this one again and keeps its undo.
                format!("INSERT INTO bot_todo_status_cleanups
                         VALUES(928,'{SWEEP_HELPER_BATCH}','in_review','in_progress',NULL,1,NULL,'reopened',{old})"),
            ] {
                assert!(db.execute(&sql, []).unwrap() > 0, "{sql}");
            }
        }

        assert_eq!(tick(&history, LEFTOVER_NOW), 0, "924 and 925 are still at work and hold the bot");
        let db = history.db().unwrap();
        for (id, stays) in [
            (922, "no findings"), (923, "changed less than a day ago"), (924, "the helper never answered"),
            (925, "the helper has a newer task"), (926, "its review still runs"), (927, "the bot was removed"),
        ] {
            assert_eq!(todo_state(&db, id).0, "in_progress", "{stays}");
        }
        let added = open_local(&db, "alpha", 200).unwrap();
        assert_eq!(added.len(), 3);
        for (todo, (from, read, verdict)) in added.iter().zip([
            (921, "w921", REVIEW_CONCERNS_DETAIL), (928, "w928", REVIEW_CONCERNS_DETAIL), (929, "r", REVIEW_FAIL_DETAIL),
        ]) {
            assert_eq!((todo.status.as_str(), todo.source.as_str()), ("queued", "bot"));
            assert!(todo.title.starts_with("Settle the review findings: "), "{}", todo.title);
            let detail = todo.detail.as_deref().unwrap();
            assert!(detail.contains(&format!("(#todo-{from})")) && detail.ends_with(verdict), "{detail}");
            assert!(detail.contains(&format!("helper read {read}`")), "{detail}");
            assert_eq!(
                todo_state(&db, from),
                ("dismissed".into(), Some(format!("Review findings moved to #todo-{}", todo.id)), LEFTOVER_NOW)
            );
        }
        // Every finding moves once, and the undo of the earlier sweep keeps what it saved.
        assert_eq!(sweep_stale_helper_in_review(&db, LEFTOVER_NOW).unwrap(), 0);
        let batch: String = db
            .query_row("SELECT batch FROM bot_todo_status_cleanups WHERE todo_id = 928", [], |r| r.get(0))
            .unwrap();
        assert_eq!(batch, SWEEP_HELPER_BATCH);

        db.execute("UPDATE bot_todos SET status = 'done' WHERE id IN (924, 925)", []).unwrap();
        drop(db);
        assert_eq!(tick(&history, LEFTOVER_NOW + 1_000), 1, "the bot is woken for the first of them");
        let text: String = history
            .db()
            .unwrap()
            .query_row("SELECT text FROM bot_outbox WHERE state = 'pending'", [], |r| r.get(0))
            .unwrap();
        assert!(text.contains(&format!("#todo-{} [queued] Settle the review findings", added[0].id)), "{text}");
    }

    #[test]
    fn findings_that_shipped_with_a_later_commit_make_no_todo() {
        let (_dir, history) = setup();
        let old = LEFTOVER_NOW - STALE_IN_PROGRESS_MS;
        let repo = super::super::review_merge::fixture::Repo::new();
        let reviewed = repo.reviewed();
        let check = crate::helpers::fixture::fingerprint(repo.0.path());
        repo.commit("fix");
        repo.merge();
        {
            let db = history.db().unwrap();
            // 931 shipped with a fix, 932 has no commit on file, 933 was reviewed with changes nobody committed.
            for (id, check) in [
                (931, Some(check.clone())), (932, None),
                (933, Some(format!("v2 head={reviewed} ref=refs/heads/work tree={}", "0".repeat(64)))),
            ] {
                seed_leftover(&db, id, "alpha", old);
                seed_answer(&db, id, "Codex", "Finished.");
                if let Some(check) = check {
                    let folder = repo.0.path().join(".swarmhub-worktrees/gone");
                    crate::helpers::fixture::save_check(&db, &format!("h-{id}"), &check, folder.to_str().unwrap());
                }
            }
            db.execute("UPDATE bot_todos SET status = 'in_progress', detail = ?1", [REVIEW_CONCERNS_DETAIL]).unwrap();
        }
        assert!(check.contains(&reviewed), "a review keeps its commit");
        assert_eq!(super::super::review_merge::close_settled(&history, LEFTOVER_NOW).unwrap(), 1);
        tick(&history, LEFTOVER_NOW);

        let db = history.db().unwrap();
        let (status, detail, _) = todo_state(&db, 931);
        assert_eq!(status, "dismissed");
        assert!(detail.as_deref().unwrap().starts_with(&format!("Review findings settled: {} was reviewed", &reviewed[..8])));
        let added = open_local(&db, "alpha", 200).unwrap();
        assert_eq!(added.len(), 2, "only 932 and 933 are still to settle");
        for (todo, from) in added.iter().zip([932, 933]) {
            assert!(todo.detail.as_deref().unwrap().contains(&format!("(#todo-{from})")));
        }
        assert_eq!(super::super::review_merge::close_settled(&history, LEFTOVER_NOW).unwrap(), 0, "swept just now");

        let undone = cleanup_helper_in_review_undo(&db, SWEEP_SHIPPED_BATCH).unwrap();
        assert_eq!(undone.restored, 1);
        assert_eq!(todo_state(&db, 931), ("in_progress".into(), Some(REVIEW_CONCERNS_DETAIL.into()), old));
    }

    #[test]
    fn a_nudge_asks_for_a_title_only_while_it_is_the_raw_message() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let (id, _) = super::super::todo_autotrack::track_person_task(
            &db, "alpha", 77, "could you maybe look at why the export button is so slow", 1000,
        )
        .unwrap()
        .unwrap();
        let text = |db: &Connection| prompt(db, &one(db, "alpha", id).unwrap().unwrap(), false).unwrap();
        assert!(text(&db).contains("Its title is still the person's message: first give it a real title with todo_edit"));
        super::super::todo_waits::keep(&db, id, "title", "old", 2000).unwrap();
        assert!(!text(&db).contains("Its title is still"));
        let own = create(&db, "alpha", "Verify the rollout", "queued", "bot", None, 1000).unwrap().unwrap();
        assert!(!prompt(&db, &own, false).unwrap().contains("Its title is still"));
    }

    #[test]
    fn helper_read_finds_an_ended_helper_behind_many_newer_ones() {
        let (_dir, history) = setup();
        {
            let db = history.db().unwrap();
            for id in 800..870 {
                seed_leftover(&db, id, "alpha", 1000);
            }
            seed_answer(&db, 800, "Codex", "The oldest answer");
        }
        let read = |name| crate::helpers::fixture::read_ended(&history, "c", "root-p", "alpha-1", name);
        assert!(read("w800").unwrap().contains("The oldest answer"));
        assert!(read("w869").is_some());
        assert!(read("nobody").is_none());
    }
}
