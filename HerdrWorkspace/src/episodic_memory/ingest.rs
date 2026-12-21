//! Distilled episode ingestion, fail-closed secret redaction/masking, deduplication,
//! per-bot `<= 32 MiB/bot` LRU storage cap, 90-day TTL pruning, and 14-day idempotent backfill.

use super::{
    DEFAULT_MAX_BOT_STORAGE_BYTES, DEFAULT_RETENTION_DAYS, embed, is_feature_enabled, is_pilot_bot,
    search,
};
use crate::{
    bots::{self, Bot, Who},
    profiles,
    project_notes::secret_scan,
    secret_mask,
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Minimum final reply character count to avoid indexing empty / one-word acks.
pub(crate) const MIN_REPLY_CHARS: usize = 24;
/// Minimum reply length for routine system-originated turns (cron/heartbeat ticks).
pub(crate) const MIN_SYSTEM_REPLY_CHARS: usize = 120;
/// Per-side character caps (`1,600` user + `2,400` reply <= `4,000` combined).
pub(crate) const MAX_USER_CHARS: usize = 1_600;
pub(crate) const MAX_REPLY_CHARS: usize = 2_400;
/// Rotation handoff max characters (matches `rotation.rs` `5,600` byte cap).
pub(crate) const MAX_ROTATION_CHARS: usize = 5_600;
const MAX_TITLE_CHARS: usize = 120;
const EPISODE_ROW_OVERHEAD_BYTES: usize = 160;
const CHUNK_ROW_OVERHEAD_BYTES: usize = 96;

/// Non-turn synthetic reply `detail` markers that must never enter episodic memory.
const IGNORED_REPLY_DETAILS: &[&str] = &[
    "fast_desk",
    "quota_choice",
    "whatsapp_draft",
    "telegram_draft",
    "line_draft",
    "wechat_draft",
    "messenger_draft",
    "Email draft",
    "Skill proposal",
    "Memory suggestion",
    "stopped",
    "closed",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SanitizedText {
    pub(crate) text: String,
    pub(crate) had_secret: bool,
    pub(crate) fail_closed: bool,
}

/// Fail-closed secret gate: runs BOTH `project_notes::secret_scan::redact` AND `secret_mask::mask`,
/// then verifies zero `secret_scan` hits remain. Never echoes secret values.
pub(crate) fn sanitize_text(raw: &str) -> SanitizedText {
    let initial_hits = !secret_scan::find(raw).is_empty();
    let step1 = secret_scan::redact(raw);
    let step2 = secret_mask::mask(&step1);
    let had_secret = initial_hits || step1 != raw || step2 != step1;
    // Second pass in case masking exposed a boundary pattern; fail closed if any hit survives.
    let step3 = secret_scan::redact(&step2);
    let step4 = secret_mask::mask(&step3);
    if !secret_scan::find(&step4).is_empty() {
        return SanitizedText {
            text: "[REDACTED_SECRET]".to_owned(),
            had_secret: true,
            fail_closed: true,
        };
    }
    SanitizedText {
        text: step4,
        had_secret,
        fail_closed: false,
    }
}

/// Computes lowercase hex SHA-256 over `(kind, title, body)` for idempotent deduplication.
pub(crate) fn episode_body_hash(kind: &str, title: &str, body: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(title.as_bytes());
    hasher.update(b"\0");
    hasher.update(body.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn clip_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let cut = trimmed
        .char_indices()
        .nth(keep)
        .map(|(idx, _)| idx)
        .unwrap_or(trimmed.len());
    let mut out = trimmed[..cut].trim_end().to_owned();
    out.push('…');
    out
}

// A backfilled request can end mid-preamble at MAX_USER_CHARS. Always recognize
// the following reply independently, even without a closing marker or blank line.
fn launch_block(line: &str) -> bool {
    [
        crate::warm::NOTE_LEAD,
        bots::notes::DYNAMIC_LEAD,
        "[Effective Permissions",
        "[SwarmHub person profile]",
        "Standing instructions for ",
        "Standing instructions:",
        "Choice cards for ",
        "Choice cards:",
        "Drafts for approval:",
        "Page drafts for review:",
        "Delegate a self-contained task ",
        "SwarmHub team commands:",
        "Merging and releasing: before merging",
        "[Bot Memory:",
        bots::notes::TODO_LEAD,
    ].iter().any(|prefix| line.starts_with(prefix))
}

pub(super) fn clean_launch(raw: &str) -> String {
    let mut kept = Vec::new();
    let mut block = false;
    let mut fence = false;
    let mut example = false;
    for line in raw.lines() {
        let t = line.trim();
        if t == "Reply:" || t == "## reply" || t == "## task"
            || t.starts_with(bots::notes::MESSAGE_LEAD)
            || t.starts_with(bots::notes::REPORT_LEAD)
            || t.starts_with(bots::notes::GIVEN_BACK_LEAD)
            || t.starts_with(bots::notes::ANSWER_LEAD)
            || t.starts_with("[From SwarmHub]")
            || ["Task:", "Decision:", "Outcome:", "Result:", "Resolved:", "Verified:"]
                .iter().any(|prefix| t.starts_with(prefix))
        {
            block = false;
            fence = false;
            example = false;
        }
        if fence {
            fence = t != "```";
            continue;
        }
        if launch_block(t) {
            // Generated single-line tool hints often directly precede the task.
            block = !t.ends_with("[/SwarmHub person profile]")
                && !t.starts_with("Choice cards")
                && !t.starts_with("Drafts for approval:")
                && !t.starts_with("Page drafts for review:")
                && !t.starts_with("Delegate a self-contained task ")
                && !t.starts_with("SwarmHub team commands:");
            example = t.starts_with("Choice cards") || t.starts_with("Drafts for approval:");
            continue;
        }
        if example && (t.starts_with("```choices") || t.starts_with("```draft")) {
            fence = true;
            block = false;
            example = false;
            continue;
        }
        if t.is_empty() || t.ends_with("[/SwarmHub person profile]") {
            block = false;
            if !kept.is_empty() && kept.last() != Some(&"") {
                kept.push("");
            }
            continue;
        }
        if block || t.starts_with("[SwarmHub handoff]")
            || (t.starts_with("FIRST run: ") && t.contains(" bot accept "))
            || t.starts_with("(Your session ended before you ")
            || (t.starts_with('(') && t.contains(" asks you to take this work over."))
            || t.starts_with("Before acting, recover the original user decision")
            || (t.starts_with("Before finishing your turn,") && t.contains(" bot "))
        {
            continue;
        }
        example = false;
        kept.push(line);
    }
    kept.join("\n").trim().to_owned()
}

pub(super) fn clean_episode(title: &mut String, body: &mut String) {
    let (request, reply) = if let Some(reply) = body.strip_prefix("Reply:\n") {
        ("", reply)
    } else {
        body.split_once("\nReply:").unwrap_or((body, ""))
    };
    let request = clean_launch(request.strip_prefix("Request:\n").unwrap_or(request));
    let reply = clean_launch(reply);
    *title = clean_launch(title);
    if title.is_empty() {
        *title = extract_title(&request, &reply);
    }
    *body = match (request.is_empty(), reply.is_empty()) {
        (true, _) => reply,
        (_, true) => request,
        _ => format!("{request}\n\nReply:\n{reply}"),
    };
}

/// Unwraps launch envelopes (`profiles::unwrap_launch_task`) and strips boilerplate headers/footers
/// so `13 KiB` launch payloads distill down to the actual user/peer task.
pub(crate) fn distill_task_text(raw: &str) -> String {
    let raw = raw.strip_prefix("FIRST run: ").and_then(|s| s.split_once('\n'))
        .filter(|(cmd, _)| cmd.contains(" bot accept ")).map_or(raw, |(_, task)| task);
    let mut text = profiles::unwrap_launch_task(raw.trim_start())
        .unwrap_or_else(|| raw.to_owned());

    // Strip legacy plaintext launch wrapper ("Standing instructions..." + "My first message:" / "Current user message:").
    for sep in ["\nCurrent user message:\n", "\nMy first message:\n", "Current user message:", "My first message:"] {
        if let Some((_, tail)) = text.rsplit_once(sep) {
            text = tail.to_owned();
            break;
        }
    }

    // Strip volatile workspace context / todo / memory footers if appended at tail.
    for footer in [
        "\nVolatile workspace context:",
        "\nOpen persistent Todos",
        "\nBot Memory Snapshot",
        "\n[SwarmHub system footer]",
    ] {
        if let Some((head, _)) = text.split_once(footer) {
            text = head.to_owned();
        }
    }

    let text = clean_launch(&text);

    // Filter out boilerplate envelope header lines and raw tool-log fence noise.
    let mut cleaned_lines: Vec<&str> = Vec::new();
    let mut skipping_tool_block = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```tool")
            || trimmed.starts_with("```stdout")
            || trimmed.starts_with("```stderr")
            || trimmed.starts_with("<tool_output")
            || trimmed.starts_with("[RAW_TOOL_LOG")
        {
            skipping_tool_block = true;
            continue;
        }
        if skipping_tool_block {
            if trimmed == "```" || trimmed == "</tool_output>" || trimmed == "[/RAW_TOOL_LOG]" {
                skipping_tool_block = false;
            }
            continue;
        }
        cleaned_lines.push(line);
    }
    clip_chars(&cleaned_lines.join("\n"), MAX_USER_CHARS)
}

/// Distills a final assistant reply (excluding raw tool-output blocks if ever quoted inline).
pub(crate) fn distill_reply_text(raw: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut skipping_tool_block = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```tool")
            || trimmed.starts_with("```stdout")
            || trimmed.starts_with("```stderr")
            || trimmed.starts_with("<tool_output")
        {
            skipping_tool_block = true;
            continue;
        }
        if skipping_tool_block {
            if trimmed == "```" || trimmed == "</tool_output>" {
                skipping_tool_block = false;
            }
            continue;
        }
        lines.push(line);
    }
    clip_chars(&clean_launch(&lines.join("\n")), MAX_REPLY_CHARS)
}

fn is_noisy_system_task(task_origin: Option<&str>, task_text: &str) -> bool {
    if matches!(task_origin, Some("system")) {
        return true;
    }
    let lower = task_text.trim_start().to_ascii_lowercase();
    lower.starts_with("[from swarmhub] heartbeat")
        || lower.starts_with("[from swarmhub] cron")
        || lower.starts_with("heartbeat tick")
        || lower.starts_with("scheduled checkin")
}

fn extract_title(primary: &str, fallback: &str) -> String {
    fn first_non_empty(s: &str) -> Option<&str> {
        s.lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#') && *l != "---")
            .or_else(|| s.lines().map(str::trim).find(|l| !l.is_empty()))
    }
    let line = first_non_empty(primary)
        .or_else(|| first_non_empty(fallback))
        .unwrap_or("Episode");
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_start_matches('#').trim();
    clip_chars(if trimmed.is_empty() { "Episode" } else { trimmed }, MAX_TITLE_CHARS)
}

fn yyyy_mm_dd_utc(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Inserts a sanitized episode row idempotently and enforces the per-bot storage cap.
/// Returns `Ok(Some(episode_id))` when a new row is inserted, `Ok(None)` when deduplicated/skipped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_episode(
    db: &Connection,
    bot_id: &str,
    kind: &str,
    source_journal_id: Option<i64>,
    source_task_id: Option<i64>,
    task_origin: Option<&str>,
    created_ms: i64,
    session_launch_key: Option<&str>,
    raw_title: &str,
    raw_body: &str,
    max_bot_bytes: usize,
) -> rusqlite::Result<Option<i64>> {
    // 1. Fail-closed secret scan + masking BEFORE any SQLite write.
    let title_san = sanitize_text(raw_title);
    let body_san = sanitize_text(raw_body);
    let (title, body, embed_state) = if title_san.fail_closed || body_san.fail_closed {
        (
            "[REDACTED_SECRET]".to_owned(),
            "[REDACTED_SECRET]".to_owned(),
            "skipped_secret",
        )
    } else {
        (title_san.text, body_san.text, "pending")
    };

    if body.trim().is_empty() {
        return Ok(None);
    }

    let body_hash = episode_body_hash(kind, &title, &body);

    // 2. Idempotency check by source_journal_id (primary) and (bot_id, body_hash) (secondary).
    if let Some(src_id) = source_journal_id {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_episodes WHERE source_journal_id = ?1)",
            [src_id],
            |r| r.get(0),
        )?;
        if exists {
            return Ok(None);
        }
    }
    let dup_hash: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM bot_episodes
             WHERE bot_id = ?1 AND body_hash = ?2 AND archived_ms IS NULL
         )",
        params![bot_id, body_hash],
        |r| r.get(0),
    )?;
    if dup_hash {
        return Ok(None);
    }

    let inserted: Option<i64> = db
        .query_row(
            "INSERT OR IGNORE INTO bot_episodes (
                bot_id, kind, source_journal_id, source_task_id, task_origin,
                created_ms, last_accessed_ms, session_launch_key, title, body, body_hash, embed_state
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11)
             RETURNING id",
            params![
                bot_id,
                kind,
                source_journal_id,
                source_task_id,
                task_origin,
                created_ms,
                session_launch_key,
                title,
                body,
                body_hash,
                embed_state,
            ],
            |r| r.get(0),
        )
        .optional()?;

    if let Some(ep_id) = inserted {
        let evicted = enforce_bot_storage_cap(db, bot_id, max_bot_bytes)?;
        if evicted > 0 {
            search::invalidate_bot_cache(bot_id);
        }
        if embed_state == "pending" {
            embed::notify_pending_episode();
        }
        return Ok(Some(ep_id));
    }
    Ok(None)
}

/// Computes total estimated episodic storage footprint (text + vectors + row overhead) for one bot.
pub(crate) fn bot_storage_bytes(db: &Connection, bot_id: &str) -> rusqlite::Result<usize> {
    let ep_bytes: i64 = db.query_row(
        "SELECT COALESCE(
             SUM(length(CAST(title AS BLOB)) + length(CAST(body AS BLOB)) + ?2),
             0
         ) FROM bot_episodes WHERE bot_id = ?1",
        params![bot_id, EPISODE_ROW_OVERHEAD_BYTES as i64],
        |r| r.get(0),
    )?;
    let chunk_bytes: i64 = db.query_row(
        "SELECT COALESCE(SUM(length(vector) + ?2), 0)
         FROM bot_episode_chunks WHERE bot_id = ?1",
        params![bot_id, CHUNK_ROW_OVERHEAD_BYTES as i64],
        |r| r.get(0),
    )?;
    Ok((ep_bytes.max(0) as usize).saturating_add(chunk_bytes.max(0) as usize))
}

/// Enforces `<= max_bot_bytes` per bot by evicting least-recently-used episodes (`COALESCE(last_accessed_ms, created_ms) ASC, id ASC`).
/// Deleting from `bot_episodes` cascades to `bot_episode_chunks` and removes FTS rows via trigger.
pub(crate) fn enforce_bot_storage_cap(
    db: &Connection,
    bot_id: &str,
    max_bot_bytes: usize,
) -> rusqlite::Result<usize> {
    let mut total = bot_storage_bytes(db, bot_id)?;
    if total <= max_bot_bytes {
        return Ok(0);
    }
    let mut stmt = db.prepare_cached(
        "SELECT e.id,
                (length(CAST(e.title AS BLOB)) + length(CAST(e.body AS BLOB)) + ?2)
                + COALESCE((SELECT SUM(length(c.vector) + ?3)
                            FROM bot_episode_chunks c WHERE c.episode_id = e.id), 0) AS est_bytes
         FROM bot_episodes e
         WHERE e.bot_id = ?1
         ORDER BY COALESCE(e.last_accessed_ms, e.created_ms) ASC, e.id ASC",
    )?;
    let rows: Vec<(i64, usize)> = stmt
        .query_map(
            params![
                bot_id,
                EPISODE_ROW_OVERHEAD_BYTES as i64,
                CHUNK_ROW_OVERHEAD_BYTES as i64,
            ],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as usize)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut evicted = 0usize;
    for (ep_id, row_bytes) in rows {
        if total <= max_bot_bytes {
            break;
        }
        let changed = db.execute("DELETE FROM bot_episodes WHERE id = ?1", [ep_id])?;
        if changed > 0 {
            evicted += changed;
            total = total.saturating_sub(row_bytes);
        }
    }
    Ok(evicted)
}

/// Expires episodic rows older than `retention_days` (default `90d`).
pub(crate) fn prune_expired_episodes(
    db: &Connection,
    now_ms: i64,
    retention_days: i64,
) -> rusqlite::Result<usize> {
    let cutoff = now_ms.saturating_sub(retention_days.max(1).saturating_mul(86_400_000));
    let affected_bots: Vec<String> = {
        let mut stmt = db.prepare_cached(
            "SELECT DISTINCT bot_id FROM bot_episodes WHERE created_ms < ?1",
        )?;
        stmt.query_map([cutoff], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let deleted = db.execute("DELETE FROM bot_episodes WHERE created_ms < ?1", [cutoff])?;
    for bot_id in affected_bots {
        search::invalidate_bot_cache(&bot_id);
    }
    Ok(deleted)
}

fn find_paired_task(
    db: &Connection,
    reply_id: i64,
    reply_for: Option<&str>,
    core_id: &str,
    address: Option<&str>,
    created_ms: Option<i64>,
) -> rusqlite::Result<Option<(i64, String, Option<String>)>> {
    // Primary: explicit `journal_reply_links` join (combine linked tasks in chronological order).
    let linked: Vec<(i64, String, Option<String>)> = {
        let mut stmt = db.prepare_cached(
            "SELECT t.id, t.text, t.task_origin
             FROM journal_reply_links l
             JOIN journal t ON t.id = l.task_id
             WHERE l.reply_id = ?1
             ORDER BY t.id ASC",
        )?;
        stmt.query_map([reply_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !linked.is_empty() {
        let first_id = linked[0].0;
        let origin = linked
            .iter()
            .find_map(|(_, _, o)| o.clone());
        let combined = linked
            .into_iter()
            .map(|(_, txt, _)| distill_task_text(&txt))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n---\n");
        return Ok(Some((first_id, clip_chars(&combined, MAX_USER_CHARS), origin)));
    }

    // Secondary: explicit `answers_task` column (used by threaded answers in `publish_thread_answer`).
    let answered: Option<(i64, String, Option<String>)> = db
        .query_row(
            "SELECT t.id, t.text, t.task_origin
             FROM journal r
             JOIN journal t ON t.id = r.answers_task
             WHERE r.id = ?1 AND r.answers_task IS NOT NULL",
            [reply_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((tid, txt, origin)) = answered {
        return Ok(Some((tid, distill_task_text(&txt), origin)));
    }

    // Fallback: preceding sent task on the same launch session.
    let fallback: Option<(i64, String, Option<String>)> = match (address, created_ms) {
        (Some(addr), Some(created)) => db
            .query_row(
                "SELECT id, text, task_origin
                 FROM journal
                 WHERE kind = 'task' AND id < ?1 AND state != 'not_sent'
                   AND core_id = ?2 AND address = ?3 AND created_ms = ?4
                 ORDER BY id DESC LIMIT 1",
                params![reply_id, core_id, addr, created],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?,
        _ => match reply_for {
            Some(lk) => db
                .query_row(
                    "SELECT id, text, task_origin
                     FROM journal
                     WHERE kind = 'task' AND id < ?1 AND state != 'not_sent'
                       AND launch_key = ?2
                     ORDER BY id DESC LIMIT 1",
                    params![reply_id, lk],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?,
            None => None,
        },
    };
    Ok(fallback.map(|(id, txt, origin)| (id, distill_task_text(&txt), origin)))
}

/// Live hook called right after a bot reply commits in `history::publish_reply_with_links`
/// or `history::publish_thread_answer`.
/// Fast synchronous SQLite write (`<2ms`, zero HTTP calls), best-effort and strictly gated to pilot bots.
pub(crate) fn ingest_journal_reply_by_id(
    db: &Connection,
    reply_id: i64,
) -> rusqlite::Result<Option<i64>> {
    if !is_feature_enabled() {
        return Ok(None);
    }
    ingest_journal_reply_inner(db, reply_id, false, None, DEFAULT_MAX_BOT_STORAGE_BYTES)
}

pub(crate) fn ingest_journal_reply_inner(
    db: &Connection,
    reply_id: i64,
    ignore_pilot_gate: bool,
    allowed_bot_ids: Option<&std::collections::HashSet<String>>,
    max_bot_bytes: usize,
) -> rusqlite::Result<Option<i64>> {
    let row: Option<(
        Option<String>,
        String,
        Option<String>,
        Option<i64>,
        String,
        String,
        Option<String>,
        i64,
    )> = db
        .query_row(
            "SELECT reply_for, core_id, address, created_ms, agent, text, detail, at_ms
             FROM journal
             WHERE id = ?1 AND kind = 'reply' AND state = 'received'",
            [reply_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .optional()?;

    let Some((reply_for, core_id, address, created_ms, agent, raw_reply, detail, at_ms)) = row
    else {
        return Ok(None);
    };

    if let Some(d) = detail.as_deref()
        && IGNORED_REPLY_DETAILS.iter().any(|ignored| ignored.eq_ignore_ascii_case(d))
    {
        return Ok(None);
    }

    // Resolve owning bot strictly (never ingest helper replies as bot episodes).
    let bot: Option<Bot> = if let Some(ref lk) = reply_for {
        match bots::of_launch(db, lk)? {
            Who::Bot(b) => Some(*b),
            Who::Helper | Who::Nobody => None,
        }
    } else {
        bots::of_agent(db, &agent)?
    };
    let Some(bot) = bot else {
        return Ok(None);
    };
    if let Some(allowed) = allowed_bot_ids
        && !allowed.contains(&bot.id)
    {
        return Ok(None);
    }
    if !ignore_pilot_gate && !is_pilot_bot(&bot) {
        return Ok(None);
    }

    let reply_text = distill_reply_text(&raw_reply);
    let reply_chars = reply_text.chars().count();
    if reply_chars < MIN_REPLY_CHARS {
        return Ok(None);
    }

    let paired = find_paired_task(
        db,
        reply_id,
        reply_for.as_deref(),
        &core_id,
        address.as_deref(),
        created_ms,
    )?;
    let (source_task_id, user_text, task_origin) = match paired {
        Some((tid, txt, origin)) => (Some(tid), txt, origin),
        None => (None, String::new(), None),
    };

    if is_noisy_system_task(task_origin.as_deref(), &user_text)
        && reply_chars < MIN_SYSTEM_REPLY_CHARS
    {
        return Ok(None);
    }

    let title = extract_title(&user_text, &reply_text);
    let body = if user_text.is_empty() {
        format!("Reply:\n{reply_text}")
    } else {
        format!("Request:\n{user_text}\n\nReply:\n{reply_text}")
    };

    insert_episode(
        db,
        &bot.id,
        "turn_pair",
        Some(reply_id),
        source_task_id,
        task_origin.as_deref(),
        at_ms,
        reply_for.as_deref(),
        &title,
        &body,
        max_bot_bytes,
    )
}

/// Live hook called whenever `bot_context_rotations` inserts a rotation handoff.
pub(crate) fn ingest_rotation_by_launch_key(
    db: &Connection,
    launch_key: &str,
) -> rusqlite::Result<Option<i64>> {
    if !is_feature_enabled() {
        return Ok(None);
    }
    let row: Option<(i64, String, Option<String>, i64)> = db
        .query_row(
            "SELECT r.launch, r.bot, r.handoff, r.at_ms
             FROM bot_context_rotations r
             JOIN journal j ON j.id = r.launch
             WHERE j.launch_key = ?1",
            [launch_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((launch_id, bot_id, Some(handoff), at_ms)) = row else {
        return Ok(None);
    };
    ingest_rotation_row(
        db,
        launch_id,
        &bot_id,
        Some(launch_key),
        &handoff,
        at_ms,
        false,
        DEFAULT_MAX_BOT_STORAGE_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ingest_rotation_row(
    db: &Connection,
    launch_id: i64,
    bot_id: &str,
    launch_key: Option<&str>,
    handoff: &str,
    at_ms: i64,
    ignore_pilot_gate: bool,
    max_bot_bytes: usize,
) -> rusqlite::Result<Option<i64>> {
    let Some(bot) = bots::one(db, bot_id)? else {
        return Ok(None);
    };
    if !ignore_pilot_gate && !is_pilot_bot(&bot) {
        return Ok(None);
    }
    let body = clip_chars(&clean_launch(handoff), MAX_ROTATION_CHARS);
    if body.chars().count() < MIN_REPLY_CHARS {
        return Ok(None);
    }
    let title = format!("Session rotation {}", yyyy_mm_dd_utc(at_ms));
    insert_episode(
        db,
        &bot.id,
        "rotation_summary",
        Some(launch_id),
        None,
        Some("system"),
        at_ms,
        launch_key,
        &title,
        &body,
        max_bot_bytes,
    )
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct BackfillReport {
    pub(crate) days: i64,
    pub(crate) bots_scanned: usize,
    pub(crate) turn_pairs_inserted: usize,
    pub(crate) rotations_inserted: usize,
    pub(crate) skipped_or_existing: usize,
    pub(crate) expired_pruned: usize,
}

/// Idempotent 14-day (configurable) backfill over `journal` replies and `bot_context_rotations`.
pub(crate) fn backfill_recent_days(
    db: &Connection,
    now_ms: i64,
    days: i64,
    bot_filter: Option<&str>,
    include_all_bots: bool,
    max_bot_bytes: usize,
) -> rusqlite::Result<BackfillReport> {
    let days = days.clamp(1, DEFAULT_RETENTION_DAYS);
    let cutoff = now_ms.saturating_sub(days.saturating_mul(86_400_000));
    let mut report = BackfillReport {
        days,
        ..Default::default()
    };

    let all_bots = bots::all(db)?;
    let target_bots: Vec<Bot> = all_bots
        .into_iter()
        .filter(|b| {
            if let Some(filter) = bot_filter {
                b.id.eq_ignore_ascii_case(filter)
                    || b.name.eq_ignore_ascii_case(filter)
                    || b.agent_name.eq_ignore_ascii_case(filter)
            } else if include_all_bots {
                true
            } else {
                is_pilot_bot(b)
            }
        })
        .collect();
    report.bots_scanned = target_bots.len();

    let target_ids: std::collections::HashSet<String> =
        target_bots.iter().map(|b| b.id.clone()).collect();
    if target_ids.is_empty() {
        return Ok(report);
    }

    // 1. Backfill `turn_pair` replies within lookback window.
    // Target bot membership is checked inside `ingest_journal_reply_inner` AFTER resolving the
    // real `bot_id` (via `reply_for` or `bots::of_agent`) and BEFORE any insert/eviction/notify.
    let reply_ids: Vec<i64> = {
        let mut stmt = db.prepare(
            "SELECT id FROM journal
             WHERE kind = 'reply' AND state = 'received' AND at_ms >= ?1
             ORDER BY id ASC",
        )?;
        stmt.query_map([cutoff], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for reply_id in reply_ids {
        match ingest_journal_reply_inner(db, reply_id, true, Some(&target_ids), max_bot_bytes)? {
            Some(_) => report.turn_pairs_inserted += 1,
            None => report.skipped_or_existing += 1,
        }
    }

    // 2. Backfill `rotation_summary` handoffs within lookback window.
    let rotations: Vec<(i64, String, Option<String>, String, i64)> = {
        let mut stmt = db.prepare(
            "SELECT r.launch, r.bot, j.launch_key, r.handoff, r.at_ms
             FROM bot_context_rotations r
             LEFT JOIN journal j ON j.id = r.launch
             WHERE r.handoff IS NOT NULL AND r.at_ms >= ?1
             ORDER BY r.at_ms ASC",
        )?;
        stmt.query_map([cutoff], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (launch_id, bot_id, launch_key, handoff, at_ms) in rotations {
        if !target_ids.contains(&bot_id) {
            continue;
        }
        match ingest_rotation_row(
            db,
            launch_id,
            &bot_id,
            launch_key.as_deref(),
            &handoff,
            at_ms,
            true,
            max_bot_bytes,
        )? {
            Some(_) => report.rotations_inserted += 1,
            None => report.skipped_or_existing += 1,
        }
    }

    report.expired_pruned = prune_expired_episodes(db, now_ms, DEFAULT_RETENTION_DAYS)?;

    let inserted = report.turn_pairs_inserted + report.rotations_inserted;
    if inserted > 0 {
        if let Err(err) = db.execute(
            "INSERT INTO bot_episodes_fts(bot_episodes_fts) VALUES('optimize')",
            [],
        ) {
            eprintln!("SwarmHub episodic memory: FTS5 optimize after backfill failed: {err}");
        }
    }

    Ok(report)
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BotMemoryStatus {
    pub(crate) bot_id: String,
    pub(crate) bot_name: String,
    pub(crate) pilot_enabled: bool,
    pub(crate) episodes_total: usize,
    pub(crate) episodes_embedded: usize,
    pub(crate) episodes_pending: usize,
    pub(crate) chunks_total: usize,
    pub(crate) storage_bytes: usize,
    pub(crate) storage_cap_bytes: usize,
}

pub(crate) fn status_report(
    db: &Connection,
    bot_filter: Option<&str>,
) -> rusqlite::Result<Vec<BotMemoryStatus>> {
    let mut out = Vec::new();
    for bot in bots::all(db)? {
        if let Some(filter) = bot_filter
            && !bot.id.eq_ignore_ascii_case(filter)
            && !bot.name.eq_ignore_ascii_case(filter)
            && !bot.agent_name.eq_ignore_ascii_case(filter)
        {
            continue;
        }
        let (total, embedded, pending): (i64, i64, i64) = db.query_row(
            "SELECT COUNT(*),
                    SUM(CASE WHEN embed_state = 'embedded' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN embed_state = 'pending' THEN 1 ELSE 0 END)
             FROM bot_episodes WHERE bot_id = ?1 AND archived_ms IS NULL",
            [&bot.id],
            |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0), r.get::<_, Option<i64>>(2)?.unwrap_or(0))),
        )?;
        let chunks: i64 = db.query_row(
            "SELECT COUNT(*) FROM bot_episode_chunks WHERE bot_id = ?1",
            [&bot.id],
            |r| r.get(0),
        )?;
        let storage_bytes = bot_storage_bytes(db, &bot.id)?;
        out.push(BotMemoryStatus {
            bot_id: bot.id.clone(),
            bot_name: bot.name.clone(),
            pilot_enabled: is_pilot_bot(&bot),
            episodes_total: total.max(0) as usize,
            episodes_embedded: embedded.max(0) as usize,
            episodes_pending: pending.max(0) as usize,
            chunks_total: chunks.max(0) as usize,
            storage_bytes,
            storage_cap_bytes: DEFAULT_MAX_BOT_STORAGE_BYTES,
        });
    }
    Ok(out)
}
