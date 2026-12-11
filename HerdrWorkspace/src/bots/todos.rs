//! Per-bot moderated task queue (`bot_todos`): zero-token automatic helper lifecycle mirroring,
//! sticky failed items, bot CLI (`bot todo ...`), and operator HTTP moderation.

use super::{Bot, Who};
use crate::core::Terminal;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub(crate) const DONE_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;
pub(crate) const DONE_PER_BOT_LIMIT: i64 = 20;
const TITLE_MAX_CHARS: usize = 240;
const HELPER_TITLE_MAX_CHARS: usize = 120;
const ETA_MAX_CHARS: usize = 40;
const DETAIL_MAX_CHARS: usize = 500;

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
}

fn read_todo(row: &Row<'_>) -> rusqlite::Result<BotTodo> {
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
    })
}

pub(crate) fn valid_status(status: &str) -> bool {
    matches!(
        status,
        "queued" | "in_progress" | "in_review" | "done" | "failed" | "dismissed"
    )
}

fn collapse_line(raw: &str, max_chars: usize) -> String {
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

pub(crate) fn one(db: &Connection, bot_id: &str, id: i64) -> rusqlite::Result<Option<BotTodo>> {
    db.prepare_cached(
        "SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                t.helper_launch, t.helper_name, t.eta, t.detail,
                t.created_ms, t.updated_ms, t.completed_ms
         FROM bot_todos t
         JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
         WHERE t.id = ?1 AND t.bot = ?2",
    )?
    .query_row(params![id, bot_id], read_todo)
    .optional()
}

pub(crate) fn create(
    db: &Connection,
    bot_id: &str,
    title: &str,
    status: &str,
    source: &str,
    eta: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<Result<BotTodo, String>> {
    let title = match validate_title(title) {
        Ok(title) => title,
        Err(why) => return Ok(Err(why)),
    };
    if !matches!(status, "queued" | "in_progress") {
        return Ok(Err("New todos must start as queued or in_progress.".into()));
    }
    if !matches!(source, "helper" | "bot" | "user") {
        return Ok(Err("Invalid todo source.".into()));
    }
    let eta = match validate_eta(eta) {
        Ok(eta) => eta,
        Err(why) => return Ok(Err(why)),
    };
    let bot_exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bots WHERE id = ?1 AND removed_ms IS NULL)",
        [bot_id],
        |row| row.get(0),
    )?;
    if !bot_exists {
        return Ok(Err("This bot is no longer registered.".into()));
    }
    let id: i64 = db.query_row(
        "INSERT INTO bot_todos (bot, title, status, source, eta, created_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         RETURNING id",
        params![bot_id, title, status, source, eta, now_ms],
        |row| row.get(0),
    )?;
    let Some(created) = one(db, bot_id, id)? else {
        return Ok(Err("This bot is no longer registered.".into()));
    };
    Ok(Ok(created))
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
    let detail = match validate_detail(detail) {
        Ok(detail) => detail,
        Err(why) => return Ok(Err(why)),
    };
    let eta = match validate_eta(eta) {
        Ok(eta) => eta,
        Err(why) => return Ok(Err(why)),
    };
    let completed_ms: Option<i64> = if status == "done" { Some(now_ms) } else { None };
    let changed = db.execute(
        "UPDATE bot_todos
         SET status = ?3,
             detail = CASE
                 WHEN ?4 IS NOT NULL THEN ?4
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
    Ok(Ok(one(db, bot_id, id)?))
}

pub(super) fn rename(
    db: &Connection,
    bot_id: &str,
    id: i64,
    title: &str,
    now_ms: i64,
) -> rusqlite::Result<Result<Option<BotTodo>, String>> {
    let title = match validate_title(title) {
        Ok(title) => title,
        Err(why) => return Ok(Err(why)),
    };
    let changed = db.execute(
        "UPDATE bot_todos SET title = ?3, updated_ms = ?4
         WHERE id = ?1 AND bot = ?2 AND source IN ('user', 'bot')",
        params![id, bot_id, title, now_ms],
    )?;
    Ok(Ok(if changed == 0 { None } else { one(db, bot_id, id)? }))
}

/// Includes internal helper records when testing lifecycle transitions.
#[cfg(test)]
pub(crate) fn open_for_bot(db: &Connection, bot_id: &str) -> rusqlite::Result<Vec<BotTodo>> {
    open(db, bot_id, true, 200)
}

/// Public queues exclude helper bookkeeping before applying their row limit, including legacy rows.
pub(super) fn open(
    db: &Connection, bot_id: &str, include_helpers: bool, limit: i64,
) -> rusqlite::Result<Vec<BotTodo>> {
    db.prepare_cached(
        "SELECT t.id, t.bot, b.name, t.title, t.status, t.source,
                t.helper_launch, t.helper_name, t.eta, t.detail,
                t.created_ms, t.updated_ms, t.completed_ms
         FROM bot_todos t
         JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
         WHERE t.bot = ?1
           AND (?2 OR t.source IN ('user', 'bot'))
           AND t.status IN ('failed', 'in_review', 'in_progress', 'queued')
         ORDER BY
           CASE t.status
             WHEN 'failed' THEN 0
             WHEN 'in_review' THEN 1
             WHEN 'in_progress' THEN 2
             WHEN 'queued' THEN 3
             ELSE 4
           END ASC,
           CASE WHEN t.status = 'queued' THEN t.created_ms ELSE -t.updated_ms END ASC,
           t.id ASC
         LIMIT ?3",
    )?
    .query_map(params![bot_id, include_helpers, limit], read_todo)?
    .collect()
}

/// Collects fleet todos across all active bots: all `failed`, `in_review`, `in_progress`, `queued` items
/// plus recent `done` items from the last 24h (capped at `DONE_PER_BOT_LIMIT` per bot).
/// `dismissed` items and removed bots are always excluded.
pub(crate) fn collect_fleet(db: &Connection, now_ms: i64) -> rusqlite::Result<Vec<BotTodo>> {
    let cutoff = now_ms.saturating_sub(DONE_WINDOW_MS);
    db.prepare_cached(
        "WITH open_todos AS (
             SELECT t.id, t.bot, b.name AS bot_name, t.title, t.status, t.source,
                    t.helper_launch, t.helper_name, t.eta, t.detail,
                    t.created_ms, t.updated_ms, t.completed_ms
             FROM bot_todos t
             JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
             WHERE t.source IN ('user', 'bot')
               AND t.status IN ('failed', 'in_review', 'in_progress', 'queued')
         ),
         recent_done AS (
             SELECT t.id, t.bot, b.name AS bot_name, t.title, t.status, t.source,
                    t.helper_launch, t.helper_name, t.eta, t.detail,
                    t.created_ms, t.updated_ms, t.completed_ms,
                    ROW_NUMBER() OVER (
                        PARTITION BY t.bot
                        ORDER BY coalesce(t.completed_ms, t.updated_ms) DESC, t.id DESC
                    ) AS rn
             FROM bot_todos t
             JOIN bots b ON b.id = t.bot AND b.removed_ms IS NULL
             WHERE t.source IN ('user', 'bot')
               AND t.status = 'done'
               AND coalesce(t.completed_ms, t.updated_ms) >= ?1
         )
         SELECT id, bot, bot_name, title, status, source,
                helper_launch, helper_name, eta, detail,
                created_ms, updated_ms, completed_ms
         FROM (
             SELECT * FROM open_todos
             UNION ALL
             SELECT id, bot, bot_name, title, status, source,
                    helper_launch, helper_name, eta, detail,
                    created_ms, updated_ms, completed_ms
             FROM recent_done
             WHERE rn <= ?2
         )
         ORDER BY
           CASE status
             WHEN 'failed' THEN 0
             WHEN 'in_review' THEN 1
             WHEN 'in_progress' THEN 2
             WHEN 'queued' THEN 3
             WHEN 'done' THEN 4
             ELSE 5
           END ASC,
           CASE WHEN status = 'queued' THEN created_ms ELSE -updated_ms END ASC,
           id DESC
         LIMIT 1000",
    )?
    .query_map(params![cutoff, DONE_PER_BOT_LIMIT], read_todo)?
    .collect()
}

/// Formats open user and bot tasks for the CLI and MCP.
pub(crate) fn list_text(db: &Connection, bot: &Bot) -> rusqlite::Result<String> {
    let items = open(db, &bot.id, false, 201)?;
    if items.is_empty() {
        return Ok("No open todos.".into());
    }
    let mut lines = Vec::with_capacity(items.len());
    for item in items.iter().take(200) {
        let mut parts = vec![format!("#todo-{} [{}]", item.id, item.status)];
        parts.push(item.title.clone());
        if let Some(eta) = &item.eta {
            parts.push(format!("[ETA {eta}]"));
        }
        if let Some(detail) = &item.detail {
            parts.push(format!("— {detail}"));
        }
        lines.push(parts.join(" "));
    }
    if items.len() > 200 {
        lines.push("Only the first 200 open todos are shown.".into());
    }
    Ok(lines.join("\n"))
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
        ReviewVerdict::Concerns => ("in_review", REVIEW_CONCERNS_DETAIL, None),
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

/// Reconciles `in_progress` helper todos whose terminal disappeared from Herdr Core (e.g. after Core restart)
/// without going through `ended_unanswered` or `overdue`.
pub(crate) fn reconcile_gone_helpers(
    db: &Connection,
    core_id: &str,
    agents: &[Terminal],
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let present: HashSet<&str> = agents.iter().filter_map(Terminal::launch_key).collect();
    let mut stmt = db.prepare_cached(
        "SELECT t.helper_launch, j.launch_key, j.address, j.created_ms
         FROM bot_todos t
         JOIN journal j ON j.id = t.helper_launch
         WHERE t.source = 'helper'
           AND t.status = 'in_progress'
           AND j.core_id = ?1
           AND j.address IS NOT NULL
           AND j.created_ms IS NOT NULL",
    )?;
    let candidates: Vec<(i64, String, String, u64)> = stmt
        .query_map([core_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let mut reconciled = 0usize;
    for (launch, key, address, created_ms) in candidates {
        if present.contains(key.as_str()) {
            continue;
        }
        let latest_task: i64 = db
            .query_row(
                "SELECT id FROM journal
                 WHERE kind = 'task' AND (id = ?1 OR (core_id = ?2 AND address = ?3 AND created_ms = ?4))
                 ORDER BY id DESC LIMIT 1",
                params![launch, core_id, address, created_ms],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(launch);
        let reply_row: Option<(Option<String>, String)> = db
            .query_row(
                "SELECT detail, text FROM journal
                 WHERE reply_for = ?1 AND kind = 'reply' AND id > ?2
                 ORDER BY id DESC LIMIT 1",
                params![key, latest_task],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match reply_row {
            Some((detail, text))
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
    fn fleet_collection_caps_done_per_bot_at_20_and_excludes_removed_bots() {
        let (_dir, history) = setup();
        let db = history.db().unwrap();
        let now_ms = 1_800_000_000_000_i64;

        for i in 0..25 {
            let todo = create(&db, "alpha", &format!("Task {i}"), "queued", "bot", None, now_ms + i)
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
        assert_eq!(fleet.len(), 20);
        assert!(fleet.iter().all(|t| t.bot_id == "alpha" && t.status == "done"));
        // Newest 20 kept (Task 24 down to Task 5).
        assert_eq!(fleet[0].title, "Task 24");
        assert_eq!(fleet[19].title, "Task 5");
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
            assert_eq!(concerns.status, "in_review");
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

            // Priority order in open_for_bot for alpha: failed -> in_review.
            let alpha_open = open_for_bot(&db, "alpha").unwrap();
            assert_eq!(alpha_open.len(), 2);
            assert_eq!(alpha_open[0].status, "failed");
            assert_eq!(alpha_open[1].status, "in_review");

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
}
