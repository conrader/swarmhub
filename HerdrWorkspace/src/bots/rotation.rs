//! Between-turn rollover. Keep the handoff in the bot's private workspace and let its
//! next normal launch (including a warm launch) pick it up without a synthetic turn.
use super::{Bot, Ctx, Settings, Who, notes, rules};
use crate::{ApiError, StoreError, Workspace, core::Terminal, history};
use rusqlite::{Connection, OptionalExtension, params};

use std::collections::HashSet;

const HANDOFF_HEADER: &str =
    "# Conversation so far\n\nRecent exchanges from the previous session, oldest first.\n";
/// Total byte budget for a rotation handoff (~5.5 KiB, inside the 4–6 KB target).
const HANDOFF_MAX_BYTES: usize = 5_600;
/// Cap per individual turn so one long reply cannot crowd out surrounding recent decisions.
const ENTRY_MAX_BYTES: usize = 1_400;
const RECENT_LIMIT: i64 = 32;
/// Proactive ceiling on context rotation so main bots rotate before hitting bloated context
/// even when persisted workspace settings carry a higher legacy threshold.
pub(crate) const PROACTIVE_CONTEXT_CEILING_TOKENS: i64 = 150_000;
/// Proactive ceiling on idle context rotation threshold.
pub(crate) const PROACTIVE_IDLE_CONTEXT_CEILING_TOKENS: i64 = 130_000;
const LARGE_WINDOW_MIN_TOKENS: i64 = 900_000;
const LARGE_WINDOW_FALLBACK_TOKENS: i64 = 1_000_000;
pub(super) const LARGE_WINDOW_CONTEXT_TOKENS: i64 = 500_000;
const LARGE_WINDOW_IDLE_CONTEXT_TOKENS: i64 = 300_000;
const LARGE_WINDOW_IDLE_SECONDS: u64 = 900;
const LEGACY_IDLE_SECONDS: u64 = 7_200;
pub(crate) const POST_REPLY_GRACE_MS: i64 = 600_000;

/// Age threshold (20 minutes) after which stale `session_active_task` rows for ended or idle
/// launches are cleaned up automatically.
pub(crate) const STALE_ACTIVE_TASK_MS: i64 = 20 * 60 * 1_000;

pub(crate) fn effective_context_limit(set: &Settings) -> i64 {
    (set.auto_rotate_context_tokens as i64).min(PROACTIVE_CONTEXT_CEILING_TOKENS)
}

pub(crate) fn effective_idle_context_limit(set: &Settings) -> i64 {
    (set.auto_rotate_idle_context_tokens as i64).min(PROACTIVE_IDLE_CONTEXT_CEILING_TOKENS)
}

/// Grace window before treating a launch missing from a Core snapshot as dead, so a
/// concurrent dispatch right after `core.agents()` is never cleared prematurely.
const DEAD_LAUNCH_GRACE_MS: i64 = 5_000;

/// Removes stale `session_active_task` rows:
/// 1. Immediately removes any row whose active task already has a reply, was `not_sent`, or
///    belongs to a superseded bot launch (regardless of age or `live_working_keys`).
/// 2. Removes rows older than `STALE_ACTIVE_TASK_MS` (20 minutes) whose launch is not actively
///    working in Core (`live_working_keys`).
pub(crate) fn cleanup_stale_active_tasks(
    db: &Connection,
    live_working_keys: &HashSet<&str>,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let mut removed = history::reconcile_stale_active_tasks(db)?;
    let cutoff = now_ms.saturating_sub(STALE_ACTIVE_TASK_MS);
    let mut stmt = db.prepare_cached(
        "SELECT launch_key FROM session_active_task WHERE dispatched_ms <= ?1",
    )?;
    let stale: Vec<String> = stmt
        .query_map([cutoff], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for key in stale {
        if !live_working_keys.contains(key.as_str()) {
            removed += db.execute("DELETE FROM session_active_task WHERE launch_key = ?1", [&key])?;
        }
    }
    Ok(removed)
}

/// Watchdog reconciliation combining durable journal checks with a live Core terminal snapshot:
/// also clears rows whose terminal is explicitly ended or missing from Core (past a short race grace).
pub(crate) fn reconcile_active_tasks_with_live(
    db: &Connection,
    live_keys: &HashSet<&str>,
    live_working_keys: &HashSet<&str>,
    ended_keys: &HashSet<&str>,
    snapshot_ms: i64,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let mut removed = cleanup_stale_active_tasks(db, live_working_keys, now_ms)?;
    let dead_cutoff = snapshot_ms.min(now_ms).saturating_sub(DEAD_LAUNCH_GRACE_MS);
    let mut stmt = db.prepare_cached(
        "SELECT launch_key, dispatched_ms FROM session_active_task",
    )?;
    let rows: Vec<(String, i64)> = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (key, dispatched_ms) in rows {
        let dead = ended_keys.contains(key.as_str())
            || (!live_keys.contains(key.as_str()) && dispatched_ms <= dead_cutoff);
        if dead {
            removed += db.execute("DELETE FROM session_active_task WHERE launch_key = ?1", [&key])?;
        }
    }
    Ok(removed)
}
const STANDING_INSTRUCTIONS_LEAD: &str = "Standing instructions for this whole conversation:\n";
const FIRST_MESSAGE_MARKER: &str = "\n\nMy first message:\n";
const CARRY_OVER_LEAD: &str = "The chat so far, carried over from your previous session";
const RELEASE_NOTE_LEAD: &str = "Merging and releasing: before merging into main, run `scripts/release-preflight.sh` on the PR branch when the repository has it;";

/// Recognizes the delivery marker on a legacy launch task, including warm
/// launch envelopes that carry instructions before the actual task.
pub(crate) fn background_marker(text: &str) -> Option<super::turn_guard::ActiveTurnKind> {
    use super::turn_guard::ActiveTurnKind;

    let unwrapped = crate::profiles::unwrap_launch_task(text.trim_start());
    let text = unwrapped.as_deref().unwrap_or(text).trim_start();
    let markers = [
        "My first message:", "Current user message:",
    ];
    let is_wrapped = [
        "Standing instructions", "Choice cards", "[SwarmHub handoff", "SwarmHub handoff",
        notes::STANDING_LEAD, CARRY_OVER_LEAD, crate::warm::NOTE_LEAD,
    ].iter().any(|prefix| text.starts_with(prefix));
    let payload = if is_wrapped {
        // Select the first envelope separator, ignoring mentions in the body.
        text.split_inclusive('\n').scan(0, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some((start + line.len() - line.trim_start().len(), line.trim_start()))
        }).find_map(|(start, line)| {
            markers.iter().find(|marker| line.starts_with(**marker))
                .map(|marker| &text[start + marker.len()..])
        }).unwrap_or(text)
    } else {
        markers.iter().find_map(|marker| text.strip_prefix(marker)).unwrap_or(text)
    };
    let classify = |line: &str| {
        if line.starts_with("[From SwarmHub] Your helper") {
            Some(ActiveTurnKind::HelperWakeup)
        } else if line.starts_with("[Planned check-in") {
            Some(ActiveTurnKind::Checkin)
        } else if ["[From SwarmHub]", "[Mission cycle", "[Message from the bot",
                   "[Report from the bot", "[Answer from the bot"]
            .iter().any(|prefix| line.starts_with(prefix))
        {
            Some(ActiveTurnKind::OtherBackground)
        } else {
            None
        }
    };
    classify(payload.trim_start().lines().next()?)
}

pub(super) fn ready(agent: &Terminal) -> bool {
    agent.require_live().is_ok()
        && agent
            .status
            .as_ref()
            .is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
}

pub(super) fn is_large_window(
    window: Option<i64>,
    template: &str,
    model: Option<&str>,
    codex_session_model: Option<&str>,
) -> bool {
    window.filter(|&tokens| tokens > 0).map_or_else(
        || {
            let template = template.to_ascii_lowercase();
            let runtime = template.strip_prefix("swarmhub-").unwrap_or(&template);
            matches!(runtime, "antigravity" | "gemini")
                || model.is_some_and(|model| {
                    let model = model.to_ascii_lowercase();
                    model.contains("gemini-4")
                        || model.contains("gemini 4")
                        || model.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == "1m")
                })
        },
        // Codex reports the usable 95% window. A launch override alone proves nothing.
        |window| window >= LARGE_WINDOW_MIN_TOKENS
            || (template == "swarmhub-codex"
                && model.or(codex_session_model) == Some(crate::codex_agent::ASTRA_MODEL)
                && window >= crate::codex_agent::ASTRA_CONTEXT_WINDOW * 95 / 100),
    )
}

/// CANARY GATE (#todo-2521, step 9d): whether context size may act on sessions over `claude_stream`, here (`due`) and in
/// `turn_guard`. It stays `false` until a canary with one bot has shown that the `session_usage` of these sessions is
/// right. Until then the numbers are only shown, and Claude Code compacts its context by itself.
/// After the canary: set this to `true`, and turn over the expectations of the two `claude_stream` tests.
const CLAUDE_STREAM_CONTEXT_LIMITS: bool = false;

/// Whether the context size of this launch is only shown and must not end or steer its session.
pub(super) fn context_only_shown(db: &Connection, key: &str) -> rusqlite::Result<bool> {
    use crate::dispatch::structured::{Protocol, pinned};
    Ok(!CLAUDE_STREAM_CONTEXT_LIMITS && pinned(db, key)? == Some(Protocol::Claude))
}

fn due(
    db: &Connection,
    core: &str,
    agent: &Terminal,
    key: &str,
    set: &Settings,
    now: i64,
) -> rusqlite::Result<Option<Bot>> {
    if !ready(agent) || set.auto_rotate_context_tokens == 0 || context_only_shown(db, key)? {
        return Ok(None);
    }
    let Some((Some(tokens), window, model, codex_session_model)) = db
        .query_row(
            "SELECT json_extract(session_usage,'$.context_tokens'),
                    CASE WHEN json_type(session_usage,'$.window_tokens') = 'integer'
                              AND typeof(json_extract(session_usage,'$.window_tokens')) = 'integer'
                         THEN json_extract(session_usage,'$.window_tokens') END,
                    CASE WHEN json_type(session_usage,'$.model') = 'text'
                         THEN json_extract(session_usage,'$.model') END, codex_session_model FROM journal j
             WHERE launch_key=?1 AND core_id=?2 AND address=?3 AND created_ms=?4 AND json_valid(session_usage)
               AND NOT EXISTS(SELECT 1 FROM bot_context_rotations WHERE launch=j.id)",
            params![key, core, agent.address, agent.created_ms],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let Who::Bot(bot) = super::of_launch(db, key)? else {
        return Ok(None);
    };
    if bot.sleeping {
        return Ok(None);
    }
    let per_bot = crate::bot_agent_settings::for_bot(db, &bot.id)?;
    if per_bot.context_rotation_tokens == Some(0) {
        return Ok(None);
    }
    let window = window.filter(|&tokens| tokens > 0);
    let large_window = is_large_window(
        window,
        agent.template.as_deref().unwrap_or(&bot.template),
        model.as_deref(),
        codex_session_model.as_deref(),
    );
    let emergency_window = window.or(large_window.then_some(LARGE_WINDOW_FALLBACK_TOKENS));
    let emergency = emergency_window.is_some_and(|window| {
        let percent = if large_window { 80 } else { 90 };
        tokens >= ((i128::from(window) * percent + 99) / 100) as i64
    });

    if !emergency {
        let idle_ms = agent.status_ms.filter(|&ms| ms > 0).map(|ms| now.saturating_sub(ms));
        if idle_ms.is_some_and(|ms| ms < POST_REPLY_GRACE_MS) {
            return Ok(None);
        }
        // Existing workspaces may have persisted the original two-hour default.
        let idle_seconds = if large_window && set.auto_rotate_idle_seconds == LEGACY_IDLE_SECONDS {
            LARGE_WINDOW_IDLE_SECONDS
        } else {
            set.auto_rotate_idle_seconds
        };
        let idle_after_ms = (idle_seconds as i64).saturating_mul(1000);
        let (default_context_limit, idle_limit) = if large_window {
            (
                (set.auto_rotate_context_tokens as i64).max(LARGE_WINDOW_CONTEXT_TOKENS),
                (set.auto_rotate_idle_context_tokens as i64).max(LARGE_WINDOW_IDLE_CONTEXT_TOKENS),
            )
        } else {
            (
                effective_context_limit(set),
                effective_idle_context_limit(set),
            )
        };
        let context_limit = per_bot.context_rotation_tokens.map_or(default_context_limit, |limit| {
            if large_window {
                limit
            } else {
                limit.min(crate::bot_agent_settings::MAX_CONTEXT_ROTATION_TOKENS)
            }
        });
        let idle_limit = idle_limit.min(context_limit.saturating_mul(9) / 10);
        let idle_due = set.auto_rotate_idle_context_tokens != 0
            && idle_seconds != 0
            && tokens >= idle_limit
            && idle_ms.is_some_and(|ms| ms >= idle_after_ms);
        if tokens < context_limit && !idle_due {
            return Ok(None);
        }
    }
    // Pending outbox rows wait for the rotated fresh session; only active typing blocks rollover.
    let busy: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM helpers h JOIN journal j ON j.id=h.launch
        WHERE h.parent_key=?1 AND j.state='pending') OR EXISTS(SELECT 1 FROM native_children n JOIN journal j ON j.id=n.launch
        WHERE j.launch_key=?1 AND json_extract(n.summary,'$.state') IN ('working','running','blocked','starting'))
        OR EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?2 AND state='typing')",
        params![key, bot.id], |r| r.get(0))?;
    Ok((!busy).then_some(*bot))
}

fn handoff(db: &Connection, bot: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT handoff FROM bot_context_rotations r WHERE bot=?1 AND handoff IS NOT NULL
        AND NOT EXISTS(SELECT 1 FROM journal j WHERE j.parent_bot_id=r.bot AND j.id>r.launch
          AND j.launch_key IS NOT NULL AND j.state='sent' AND NOT EXISTS(SELECT 1 FROM helpers h WHERE h.launch=j.id)
          AND EXISTS(SELECT 1 FROM journal reply WHERE reply.reply_for=j.launch_key AND reply.kind='reply'))
        ORDER BY launch DESC LIMIT 1", [bot], |r| r.get(0)).optional()
}

pub(crate) fn stage_handoff(
    db: &Connection,
    bot: &str,
    folder: &std::path::Path,
) -> Result<Option<(tempfile::TempDir, String)>, ApiError> {
    let Some(text) = handoff(db, bot).map_err(StoreError::from)? else {
        return Ok(None);
    };
    const STAGED_MAX_BYTES: usize = 6 * 1024;
    let boot_todos = super::todo_autotrack::format_open_todos_for_boot(
        db,
        bot,
        history::now(),
        super::todo_autotrack::BOOT_TODOS_MAX_BYTES,
    )
    .map_err(StoreError::from)?;
    let boot_todos = (!boot_todos.is_empty()).then_some(boot_todos);
    let memory = super::memory::compact_for_launch_without_todos(db, bot).map_err(StoreError::from)?;
    let mut full = String::new();
    for section in [boot_todos, memory, Some(text)].into_iter().flatten() {
        if section.is_empty() {
            continue;
        }
        let separator = if full.is_empty() { "" } else { "\n\n" };
        let budget = STAGED_MAX_BYTES.saturating_sub(full.len() + separator.len());
        if budget < 3 {
            break;
        }
        full.push_str(separator);
        full.push_str(&clip_bytes(&section, budget));
    }
    let file = crate::groups::Upload {
        name: "conversation-so-far.md".into(),
        data: full.into_bytes().into(),
    };
    let (dir, attachment) = crate::task_files::stage_launch_files(folder, &[file])?;
    Ok(Some((
        dir,
        format!("Refer to the previous session when relevant.{attachment}"),
    )))
}

fn record(ctx: &Ctx<'_>, bot: &Bot, key: &str, code: &str, text: &str) -> rusqlite::Result<()> {
    let journal = ctx
        .db
        .query_row("SELECT id FROM journal WHERE launch_key=?", [key], |r| {
            r.get(0)
        })?;
    rules::entry(
        ctx,
        &bot.id,
        "notice",
        text,
        rules::About {
            code: Some(code),
            journal: Some(journal),
            ..Default::default()
        },
        false,
        false,
    )?;
    Ok(())
}

fn unwrap_launch_json(raw: &str) -> String {
    let (first_line, body) = match raw.split_once('\n') {
        Some((line, rest)) if line.starts_with("FIRST run: ") => (Some(line), rest),
        _ => (None, raw),
    };
    if let Some(task) = crate::profiles::unwrap_launch_task(body) {
        return match first_line {
            Some(line) => format!("{line}\n{task}"),
            None => task,
        };
    }
    raw.to_owned()
}

fn strip_standing_instructions<'a>(text: &'a str, bot_instructions: &str) -> &'a str {
    if !text.starts_with(STANDING_INSTRUCTIONS_LEAD) {
        return text;
    }
    if let Some(at) = text.find(FIRST_MESSAGE_MARKER) {
        return &text[at + FIRST_MESSAGE_MARKER.len()..];
    }
    let after_lead = &text[STANDING_INSTRUCTIONS_LEAD.len()..];
    if !bot_instructions.is_empty()
        && let Some(rest) = after_lead.strip_prefix(bot_instructions)
        && let Some(rest) = rest.strip_prefix("\n\n")
    {
        return rest;
    }
    let envelope_markers = [
        crate::warm::NOTE_LEAD,
        notes::MESSAGE_LEAD,
        notes::ANSWER_LEAD,
        notes::REPORT_LEAD,
        notes::SERVER_LEAD,
        notes::CHECKIN_LEAD,
        notes::MAIN_LEAD,
        notes::GIVEN_BACK_LEAD,
        "FIRST run: ",
        crate::command_reviewer::OPERATIONAL_APPROVAL.trim(),
        RELEASE_NOTE_LEAD,
    ];
    let earliest = envelope_markers
        .iter()
        .filter_map(|marker| {
            let needle = format!("\n\n{marker}");
            after_lead.find(&needle).map(|pos| pos + 2)
        })
        .min();
    match earliest {
        Some(pos) => &after_lead[pos..],
        None => text,
    }
}

fn strip_carry_over(text: &str) -> &str {
    if text.starts_with(CARRY_OVER_LEAD)
        && let Some(at) = text.find("\n\n---\n\n")
    {
        return &text[at + "\n\n---\n\n".len()..];
    }
    text
}

pub(crate) fn sanitize_task(raw: &str, bot_instructions: &str) -> String {
    let unwrapped = unwrap_launch_json(raw);
    let without_profile = crate::person_profile::strip_prompt_context(unwrapped);
    let s = strip_standing_instructions(without_profile.trim(), bot_instructions);
    let s = strip_carry_over(s.trim());
    let mut kept: Vec<&str> = Vec::new();
    let mut skipping_notes = false;
    let mut skipping_fence = false;
    for part in s.split("\n\n") {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if skipping_notes {
            if trimmed.starts_with('-') || part.starts_with(' ') {
                continue;
            }
            skipping_notes = false;
        }
        if skipping_fence {
            skipping_fence = false;
            if trimmed.starts_with("```choices") || trimmed.starts_with("```draft") {
                continue;
            }
        }
        if trimmed.starts_with(crate::warm::NOTE_LEAD)
            || trimmed.starts_with(notes::DYNAMIC_LEAD)
        {
            skipping_notes = true;
            continue;
        }
        if trimmed == crate::command_reviewer::OPERATIONAL_APPROVAL.trim()
            || trimmed.starts_with(RELEASE_NOTE_LEAD)
            || trimmed.starts_with("[Bot Memory:")
            || trimmed.starts_with(super::notes::TODO_LEAD)
            || trimmed.starts_with(super::todo_autotrack::BOOT_TODOS_LEAD)
            || trimmed.starts_with("SwarmHub team commands: use swarmhub-herdr bot list to find peers,")
            || trimmed.starts_with("Page drafts for review: For release notes or Pages awaiting review,")
        {
            continue;
        }
        if trimmed.starts_with("Choice cards for the person: When you need the person to choose,")
            || trimmed.starts_with("Drafts for approval: For email, publish a workspace email draft")
        {
            skipping_fence = true;
            continue;
        }
        kept.push(trimmed);
    }
    kept.join("\n\n")
}

pub(super) fn clip_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const ELLIPSIS: &str = "…";
    let Some(budget) = max_bytes.checked_sub(ELLIPSIS.len()) else {
        return String::new();
    };
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut floor = end * 4 / 5;
    while floor < end && !text.is_char_boundary(floor) {
        floor += 1;
    }
    if let Some(nl) = text[floor..end].rfind('\n') {
        end = floor + nl;
    } else if let Some(sp) = text[floor..end].rfind(char::is_whitespace) {
        end = floor + sp;
    }
    format!("{}{ELLIPSIS}", text[..end].trim_end())
}

fn format_handoff(rows: Vec<(String, String)>, bot_instructions: &str) -> String {
    let mut cleaned: Vec<(String, String)> = Vec::with_capacity(rows.len());
    for (kind, raw) in rows {
        let text = if kind == "task" {
            sanitize_task(&raw, bot_instructions)
        } else {
            crate::person_profile::strip_prompt_context(raw)
                .trim()
                .to_owned()
        };
        if text.is_empty() {
            continue;
        }
        if kind == "reply" && text == notes::QUIET {
            if cleaned
                .last()
                .is_some_and(|(k, t)| k == "task" && t.starts_with(notes::CHECKIN_LEAD))
            {
                cleaned.pop();
            }
            continue;
        }
        cleaned.push((kind, text));
    }

    let mut room = HANDOFF_MAX_BYTES.saturating_sub(HANDOFF_HEADER.len());
    let mut kept: Vec<String> = Vec::new();
    for (kind, text) in cleaned.into_iter().rev() {
        let clipped = clip_bytes(&text, ENTRY_MAX_BYTES);
        let entry = format!("\n## {kind}\n\n{clipped}\n");
        if entry.len() <= room {
            room -= entry.len();
            kept.push(entry);
            continue;
        }
        if kept.is_empty() {
            let overhead = format!("\n## {kind}\n\n\n").len();
            if let Some(fit) = room.checked_sub(overhead)
                && fit >= 16
            {
                let clipped = clip_bytes(&text, fit);
                kept.push(format!("\n## {kind}\n\n{clipped}\n"));
            }
        }
        break;
    }
    kept.reverse();
    let mut note = String::with_capacity(HANDOFF_MAX_BYTES.min(HANDOFF_HEADER.len() + 1024));
    note.push_str(HANDOFF_HEADER);
    for entry in kept {
        note.push_str(&entry);
    }
    note
}

fn recent(
    db: &Connection,
    core: &str,
    agent: &Terminal,
    key: &str,
    bot_instructions: &str,
) -> rusqlite::Result<String> {
    let mut stmt = db.prepare("SELECT kind,text FROM (
        SELECT id,kind,text FROM journal WHERE (reply_for=?1 OR (core_id=?2 AND address=?3 AND created_ms=?4))
          AND (kind='reply' OR (kind='task' AND state='sent')) AND length(text)>0 ORDER BY id DESC LIMIT ?5)
        ORDER BY id")?;
    let rows = stmt
        .query_map(
            params![key, core, agent.address, agent.created_ms, RECENT_LIMIT],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(format_handoff(rows, bot_instructions))
}

/// Keeps the recent exchanges of `key` for the bot's next session. False when they are saved already.
pub(super) fn save_handoff(
    ctx: &Ctx<'_>,
    core: &str,
    agent: &Terminal,
    key: &str,
    bot: &Bot,
) -> rusqlite::Result<bool> {
    let note = recent(ctx.db, core, agent, key, &bot.instructions)?;
    let saved = ctx.db.execute(
        "INSERT OR IGNORE INTO bot_context_rotations(launch,bot,handoff,at_ms)
         SELECT id,?2,?3,?4 FROM journal WHERE launch_key=?1",
        params![key, bot.id, note, ctx.now],
    )? != 0;
    if saved {
        let _ = crate::episodic_memory::ingest::ingest_rotation_by_launch_key(ctx.db, key);
    }
    Ok(saved)
}

/// The session did not end, so it needs no hand-off.
pub(super) fn drop_handoff(ctx: &Ctx<'_>, key: &str) -> rusqlite::Result<()> {
    ctx.db.execute(
        "DELETE FROM bot_context_rotations WHERE launch=(SELECT id FROM journal WHERE launch_key=?1)",
        [key],
    )?;
    Ok(())
}

pub(crate) async fn rotate_if_due(
    w: &Workspace,
    core: &str,
    old: &Terminal,
) -> Result<bool, ApiError> {
    let Some(key) = old.launch_key() else {
        return Ok(false);
    };
    let eligible = |agent: &Terminal| -> Result<Option<Bot>, StoreError> {
        let db = w.history.db()?;
        Ok(due(
            &db,
            core,
            agent,
            key,
            &Settings::load(&db)?,
            history::now(),
        )?)
    };
    if eligible(old)?.is_none() {
        return Ok(false);
    }
    let gate =
        |access| crate::terminal_gate(w, &old.address, old.created_ms, access).try_write_owned();
    let Ok(_turn) = gate(crate::TerminalAccess::Task) else {
        return Ok(false);
    };
    let Ok(_interactive) = gate(crate::TerminalAccess::Interactive) else {
        return Ok(false);
    };
    // The journal already ties a holder session to `core`: `due` looks for exactly that launch.
    if !old.is_holder() && w.core.identify().await?.core.id != core {
        return Ok(false);
    }
    let mut agents = w.agents().await?;
    crate::dispatch::structured::reconcile_terminals(&w.history, &mut agents);
    let Some(agent) = agents.iter().find(|a| {
        a.address == old.address && a.created_ms == old.created_ms && a.launch_key() == Some(key)
    }) else {
        return Ok(false);
    };
    let Some(bot) = eligible(agent)? else {
        return Ok(false);
    };
    crate::check_rollover(w, core, &agents, agent, key)?;
    let current = crate::dispatch::structured::reconcile_terminal(
        &w.history,
        w.refresh_agent(agent).await?,
    );
    if current.launch_key() != Some(key)
        || !ready(&current)
        || current.turn() != agent.turn()
        || w.approvals.waits_on(key)?
        || !super::desk::no_dialog(w, &current).await
    {
        return Ok(false);
    }
    let claimed = super::write(&w.history, |ctx| {
        if due(ctx.db, core, &current, key, ctx.set, ctx.now)?.is_none() {
            return Ok(false);
        }
        save_handoff(ctx, core, &current, key, &bot)
    })?;
    if !claimed {
        return Ok(false);
    }
    let result = w.end_agent(&current).await;
    if result.is_ok() {
        if let Ok(db) = w.history.db() {
            let _ = db.execute("DELETE FROM session_active_task WHERE launch_key = ?1", [key]);
        }
        // The open hand-offs that went into the old session are given back with the next one's first task.
        super::desk::replaced_session(w, &bot);
        super::desk::kick();
    } else {
        super::write(&w.history, |ctx| {
            record(
                ctx,
                &bot,
                key,
                "context_rotation_result",
                "Automatic session rotation did not finish. Check the session before retrying manually.",
            )
        })?;
    }
    result.map(|_| true).map_err(ApiError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_marker_ignores_markers_quoted_after_the_first_payload_line() {
        for separator in ["My first message:", "Current user message:"] {
            let text = format!(
                "Standing instructions for this whole conversation:\nBe brief.\n\n{separator}\n\nCan you explain this message?\n[From SwarmHub] Your helper finished."
            );
            assert_eq!(background_marker(&text), None);
        }
    }

    #[test]
    fn background_marker_ignores_carried_over_history_without_a_separator() {
        let text = "The chat so far, carried over from your previous session:\n\n[From SwarmHub] Your helper finished.";
        assert_eq!(background_marker(text), None);
    }

    #[test]
    fn sanitize_strips_standing_notes_instructions_and_envelopes() {
        let standing: String = (0..50)
            .map(|i| format!("- Standing SwarmHub boilerplate rule {i} that bloats handoffs.\n"))
            .collect();
        let leading = format!(
            "[SwarmHub notes for the bot \"Reactor\"] These hold for this whole conversation.\n{standing}\n\
             [SwarmHub person profile] The user's time zone is Asia/Bangkok. [/SwarmHub person profile]\n\n\
             [Answer from the bot Jarvis, passed on by SwarmHub] to your ask #3051\n\
             Merge PR #542 (96fc7d85) into main and run Step 1/2 a7d04f996."
        );
        let cleaned = sanitize_task(&leading, "");
        assert!(!cleaned.contains("[SwarmHub notes"));
        assert!(!cleaned.contains("Standing SwarmHub boilerplate"));
        assert!(!cleaned.contains("SwarmHub person profile"));
        assert!(cleaned.contains("Merge PR #542 (96fc7d85)"));
        assert!(cleaned.contains("Step 1/2 a7d04f996"));

        let trailing = format!(
            "FIRST run: swarmhub-herdr bot accept 3093\n\
             [Message from the bot Swarm Efficiency, passed on by SwarmHub] hand-off #3093\n\
             Cap rotation handoffs to 4-6 KB.\n\n\
             [SwarmHub notes for the bot \"SwarmHub\"] These hold for this whole conversation.\n{standing}"
        );
        let cleaned = sanitize_task(&trailing, "");
        assert!(!cleaned.contains("[SwarmHub notes"));
        assert!(cleaned.contains("hand-off #3093"));
        assert!(cleaned.contains("Cap rotation handoffs to 4-6 KB."));

        let instructed = format!(
            "Standing instructions for this whole conversation:\n\
             You are Reactor lead.\n\nKeep deploys safe.\n\n\
             [SwarmHub notes for the bot \"Reactor\"] These hold for this whole conversation.\n- Rule A\n\n\
             {}\n\n\
             {RELEASE_NOTE_LEAD} A question that blocks the release must offer a safe option.\n\n\
             Standing operational approvals: custom user note about approving PR #544.\n\n\
             Ship PR #544 after cross-review.",
            crate::command_reviewer::OPERATIONAL_APPROVAL.trim()
        );
        let cleaned = sanitize_task(&instructed, "You are Reactor lead.\n\nKeep deploys safe.");
        assert_eq!(
            cleaned,
            "Standing operational approvals: custom user note about approving PR #544.\n\nShip PR #544 after cross-review."
        );

        let json_wrapped = crate::warm::first_outbox_message(
            "FIRST run: swarmhub-herdr bot accept 42\nFix #3093 context rotation",
            &format!("Long persona\n\n[SwarmHub notes for the bot \"X\"]\n{standing}"),
            &[],
        )
        .unwrap();
        let cleaned = sanitize_task(&json_wrapped, "");
        assert_eq!(
            cleaned,
            "FIRST run: swarmhub-herdr bot accept 42\nFix #3093 context rotation"
        );

        let only_notes = format!(
            "[SwarmHub notes for the bot \"Only\"] These hold for this whole conversation.\n{standing}"
        );
        assert!(sanitize_task(&only_notes, "").is_empty());
    }

    #[test]
    fn format_handoff_caps_size_drops_quiet_checkins_and_keeps_newest_decisions() {
        let huge_notes: String = (0..60)
            .map(|i| format!("- Boilerplate line {i}: do not duplicate into handoffs.\n"))
            .collect();
        let mut rows = vec![
            (
                "task".into(),
                format!(
                    "[SwarmHub notes for the bot \"Jarvis\"] These hold for this whole conversation.\n{huge_notes}\n\
                     Old turn #0: historical context from hours ago {}",
                    "x".repeat(1200)
                ),
            ),
            ("reply".into(), format!("Old reply #0 {}", "y".repeat(1200))),
            (
                "task".into(),
                "[Planned check-in #350, from SwarmHub] Hourly fleet sweep.".into(),
            ),
            ("reply".into(), "NOTHING TO REPORT".into()),
        ];
        for n in 1..=12 {
            rows.push((
                "task".into(),
                format!("Turn #{n}: work on PR #{n}00 {}", "a".repeat(700)),
            ));
            rows.push((
                "reply".into(),
                format!("Completed PR #{n}00 decision #{n}; next step: verify #{n}01 {}", "b".repeat(700)),
            ));
        }
        rows.push((
            "task".into(),
            "Final active task: hand-off #3093 + PR #544 open next step.".into(),
        ));
        rows.push((
            "reply".into(),
            "Decided: ship #3093 at 150k turn-boundary; active IDs: #3081 (04b80170), #3093; next step: run cross-review.".into(),
        ));

        let handoff = format_handoff(rows, "");
        assert!(
            handoff.len() <= HANDOFF_MAX_BYTES,
            "handoff {} bytes exceeded cap {}",
            handoff.len(),
            HANDOFF_MAX_BYTES
        );
        assert!(handoff.len() >= 3_500, "should still carry rich recent context, got {} bytes", handoff.len());
        assert!(!handoff.contains("[SwarmHub notes"));
        assert!(!handoff.contains("Boilerplate line"));
        assert!(!handoff.contains("NOTHING TO REPORT"));
        assert!(!handoff.contains("Old turn #0"), "oldest turns should drop first");
        assert!(handoff.contains("hand-off #3093 + PR #544"));
        assert!(handoff.contains("04b80170"));
        assert!(handoff.contains("next step: run cross-review"));
    }

    #[test]
    fn clip_bytes_handles_multibyte_utf8_safely() {
        let text = "Decided: żółć 🚀 ".repeat(200);
        let clipped = clip_bytes(&text, 100);
        assert!(clipped.len() <= 100);
        assert!(clipped.ends_with('…'));

        // Regression: floor = end * 4 / 5 can land inside a 4-byte emoji unless snapped to char boundary.
        let emoji_heavy = format!("ab{}", "🚀".repeat(400));
        for limit in [104, 108, 109, 110, ENTRY_MAX_BYTES] {
            let clipped = clip_bytes(&emoji_heavy, limit);
            assert!(clipped.len() <= limit, "limit={limit} got {}", clipped.len());
            assert!(clipped.ends_with('…'));
        }
    }

    #[test]
    fn proactive_rotation_caps_high_thresholds_and_cleans_stale_active_tasks() {
        let mut high = Settings::default();
        high.auto_rotate_context_tokens = 350_000;
        high.auto_rotate_idle_context_tokens = 260_000;
        assert_eq!(PROACTIVE_CONTEXT_CEILING_TOKENS, 150_000);
        assert_eq!(PROACTIVE_IDLE_CONTEXT_CEILING_TOKENS, 130_000);
        assert_eq!(effective_context_limit(&high), 150_000);
        assert_eq!(effective_idle_context_limit(&high), 130_000);

        let default_set = Settings::default();
        assert_eq!(effective_context_limit(&default_set), 100_000);
        assert_eq!(effective_idle_context_limit(&default_set), 90_000);

        let (_dir, history) = super::super::testing::journal(&["Jarvis", "Infra", "Comms"]);
        let k_ended = super::super::testing::session(&history, "Jarvis", "t1");
        let k_idle = super::super::testing::session(&history, "Infra", "t2");
        let k_working = super::super::testing::session(&history, "Comms", "t3");
        let db = history.db().unwrap();
        let now_ms = 100_000_000_i64;
        let old_ms = now_ms - STALE_ACTIVE_TASK_MS - 60_000;
        let fresh_ms = now_ms - 5 * 60_000;

        let task_of = |key: &str| -> i64 {
            db.query_row("SELECT id FROM journal WHERE launch_key=?1", [key], |r| r.get(0)).unwrap()
        };
        let (t_ended, t_idle, t_working) = (task_of(&k_ended), task_of(&k_idle), task_of(&k_working));
        db.execute(
            "INSERT INTO session_active_task(launch_key, task_id, is_user, dispatched_ms) VALUES (?1, ?2, 0, ?3)",
            params![k_ended, t_ended, old_ms],
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_active_task(launch_key, task_id, is_user, dispatched_ms) VALUES (?1, ?2, 0, ?3)",
            params![k_idle, t_idle, old_ms],
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_active_task(launch_key, task_id, is_user, dispatched_ms) VALUES (?1, ?2, 1, ?3)",
            params![k_working, t_working, old_ms],
        )
        .unwrap();

        // Also verify due() triggers at 150k active (and 130k idle) even when persisted settings specify 350k/260k.
        db.execute(
            "UPDATE journal SET session_usage=?1 WHERE launch_key=?2",
            params![r#"{"context_tokens":150000,"total_tokens":500000}"#, k_idle],
        )
        .unwrap();
        let idle_terminal: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t2",
            "created_ms": 42,
            "name": "infra-infra",
            "state": "live",
            "status": {"state": "idle", "app": "antigravity", "msg": ""},
            "status_ms": now_ms - POST_REPLY_GRACE_MS,
            "labels": {"swarmhub.launch": k_idle}
        }))
        .unwrap();
        assert!(due(&db, "core", &idle_terminal, &k_idle, &high, now_ms).unwrap().is_some());

        // 130k triggers only once the configured idle interval has elapsed.
        db.execute(
            "UPDATE journal SET session_usage=?1 WHERE launch_key=?2",
            params![r#"{"context_tokens":130000,"total_tokens":400000}"#, k_idle],
        )
        .unwrap();
        assert!(due(&db, "core", &idle_terminal, &k_idle, &high, now_ms).unwrap().is_none());
        let long_idle_ms = now_ms - (high.auto_rotate_idle_seconds as i64) * 1000 - 1000;
        let long_idle_terminal: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t2",
            "created_ms": 42,
            "name": "infra-infra",
            "state": "live",
            "status": {"state": "idle", "app": "antigravity", "msg": ""},
            "status_ms": long_idle_ms,
            "labels": {"swarmhub.launch": k_idle}
        }))
        .unwrap();
        assert!(due(&db, "core", &long_idle_terminal, &k_idle, &high, now_ms).unwrap().is_some());

        // Only k_working is actively working; k_ended (ended) and k_idle (idle) >20m are cleaned up.
        let mut live_working = HashSet::new();
        live_working.insert(k_working.as_str());
        let removed = cleanup_stale_active_tasks(&db, &live_working, now_ms).unwrap();
        assert_eq!(removed, 2);

        let remaining: Vec<String> = db
            .prepare("SELECT launch_key FROM session_active_task ORDER BY launch_key")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(remaining, vec![k_working.clone()]);

        // A fresh (<20m) idle row is NOT cleaned up yet.
        db.execute(
            "INSERT INTO session_active_task(launch_key, task_id, is_user, dispatched_ms) VALUES (?1, ?2, 0, ?3)",
            params![k_idle, t_idle, fresh_ms],
        )
        .unwrap();
        assert_eq!(cleanup_stale_active_tasks(&db, &live_working, now_ms).unwrap(), 0);
    }

    #[test]
    fn large_window_rotation_with_legacy_settings() {
        let legacy = Settings {
            auto_rotate_context_tokens: 100_000,
            auto_rotate_idle_context_tokens: 90_000,
            auto_rotate_idle_seconds: 7_200,
            ..Settings::default()
        };
        let (_dir, history) = super::super::testing::journal(&["Infra"]);
        let key = super::super::testing::session(&history, "Infra", "t1");
        let db = history.db().unwrap();
        legacy.save(&db).unwrap();
        let settings = Settings::load(&db).unwrap();
        db.execute("UPDATE bots SET template='swarmhub-antigravity'", []).unwrap();
        let now = 100_000_000;
        let mut agent: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t1", "created_ms": 42, "name": "infra",
            "state": "live", "status": {"state": "done", "app": "antigravity", "msg": ""}
        })).unwrap();

        for (tokens, idle_seconds, expected) in [
            (260_000, 1_200, false),
            (390_000, 601, false),
            (299_999, 1_200, false),
            (310_000, 600, false),
            (300_000, 899, false),
            (300_000, 900, true),
            (310_000, 1_200, true),
            (499_999, 601, false),
            (500_000, 599, false),
            (500_000, 600, true),
            (799_999, 9, false),
            (800_000, 9, true),
        ] {
            agent.status_ms = Some(now - idle_seconds * 1000);
            let usage = serde_json::json!({"context_tokens": tokens, "window_tokens": null});
            db.execute("UPDATE journal SET session_usage=?1 WHERE launch_key=?2", params![usage.to_string(), key]).unwrap();
            assert_eq!(due(&db, "core", &agent, &key, &settings, now).unwrap().is_some(), expected,
                "tokens={tokens}, idle_seconds={idle_seconds}");
        }

        let disabled = Settings { auto_rotate_context_tokens: 0, ..settings };
        assert!(due(&db, "core", &agent, &key, &disabled, now).unwrap().is_none());
    }

    #[test]
    fn expanded_astra_requires_confirmation_and_preserves_rotation_safety() {
        let (_dir, history) = super::super::testing::journal(&["Infra"]);
        let key = super::super::testing::session(&history, "Infra", "t1");
        let db = history.db().unwrap();
        let settings = Settings::default();
        let now = 100_000_000;
        db.execute("UPDATE journal SET codex_session_model='gpt-6.3-astra' WHERE launch_key=?1", [&key]).unwrap();
        for (window, tokens, idle, state, expected) in [
            (None, 222_000, 600, "done", true),
            (Some(258_400), 222_000, 599, "done", false),
            (Some(258_400), 222_000, 600, "done", true),
            (Some(258_400), 232_560, 1, "done", true),
            (Some(828_400), 299_999, 900, "done", false),
            (Some(828_400), 300_000, 899, "done", false),
            (Some(828_400), 300_000, 900, "done", true),
            (Some(828_400), 499_999, 600, "done", false),
            (Some(828_400), 500_000, 599, "done", false),
            (Some(828_400), 500_000, 600, "done", true),
            (Some(828_400), 662_719, 1, "done", false),
            (Some(828_400), 662_720, 1, "done", true),
            (Some(828_400), 662_720, 900, "working", false),
        ] {
            let agent: Terminal = serde_json::from_value(serde_json::json!({
                "address": "t1", "created_ms": 42, "name": "infra", "template": "swarmhub-codex",
                "state": "live", "status_ms": now - idle * 1000,
                "status": {"state": state, "app": "codex", "msg": ""}
            })).unwrap();
            let usage = serde_json::json!({"context_tokens": tokens, "window_tokens": window});
            db.execute("UPDATE journal SET session_usage=?1 WHERE launch_key=?2", params![usage.to_string(), key]).unwrap();
            assert_eq!(due(&db, "core", &agent, &key, &settings, now).unwrap().is_some(), expected,
                "window={window:?}, tokens={tokens}, idle={idle}, state={state}");
        }
    }

    #[test]
    fn reported_small_window_keeps_standard_limits_and_has_its_own_emergency_cap() {
        let (_dir, history) = super::super::testing::journal(&["Infra"]);
        let key = super::super::testing::session(&history, "Infra", "t1");
        let db = history.db().unwrap();
        let settings = Settings::default();
        let now = 100_000_000;
        let mut agent: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t1", "created_ms": 42, "name": "infra", "template": "swarmhub-codex",
            "state": "live", "status": {"state": "done", "app": "codex", "msg": ""}
        })).unwrap();

        for (tokens, idle_seconds, expected) in [
            (99_999, 601, false),
            (100_000, 599, false),
            (100_000, 601, true),
            (90_000, 7_200, true),
            (427_499, 9, false),
            (427_500, 9, true),
        ] {
            agent.status_ms = Some(now - idle_seconds * 1000);
            let usage = serde_json::json!({"context_tokens": tokens, "window_tokens": 475_000});
            db.execute("UPDATE journal SET session_usage=?1 WHERE launch_key=?2", params![usage.to_string(), key]).unwrap();
            assert_eq!(due(&db, "core", &agent, &key, &settings, now).unwrap().is_some(), expected,
                "tokens={tokens}, idle_seconds={idle_seconds}");
        }
    }

    #[test]
    fn a_claude_stream_is_not_rotated_for_its_context_before_the_canary() {
        use crate::dispatch::structured::Protocol;
        let (_dir, history) = super::super::testing::journal(&["Infra"]);
        let key = super::super::testing::session(&history, "Infra", "t1");
        let db = history.db().unwrap();
        db.execute(
            "UPDATE journal SET session_usage=?1 WHERE launch_key=?2",
            params![r#"{"context_tokens":950000,"window_tokens":1000000,"total_tokens":950000}"#, key],
        ).unwrap();
        let now = 100_000_000;
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t1", "created_ms": 42, "name": "infra", "state": "live",
            "status": {"state": "done", "app": "claude", "msg": ""}, "status_ms": now - 90_000_000
        })).unwrap();
        let is_due = || due(&db, "core", &agent, &key, &Settings::default(), now).unwrap().is_some();
        assert!(is_due(), "a session with a terminal");
        Protocol::Codex.pin(&db, &key).unwrap();
        assert!(is_due(), "another structured transport");
        db.execute("UPDATE structured_launches SET turn_transport='claude_stream' WHERE launch_key=?1", [&key]).unwrap();
        assert!(!is_due(), "not even close to the end of its window");
    }

    #[test]
    fn large_window_honors_custom_idle_delay() {
        let (_dir, history) = super::super::testing::journal(&["Infra"]);
        let key = super::super::testing::session(&history, "Infra", "t1");
        let db = history.db().unwrap();
        let settings = Settings { auto_rotate_idle_seconds: 3_600, ..Settings::default() };
        settings.save(&db).unwrap();
        let settings = Settings::load(&db).unwrap();
        db.execute(
            "UPDATE journal SET session_usage=?1 WHERE launch_key=?2",
            params![r#"{"context_tokens":310000,"window_tokens":1000000}"#, key],
        ).unwrap();
        let now = 100_000_000;
        let mut agent: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t1", "created_ms": 42, "name": "infra",
            "state": "live", "status": {"state": "done", "app": "codex", "msg": ""}
        })).unwrap();

        agent.status_ms = Some(now - 1_200_000);
        assert!(due(&db, "core", &agent, &key, &settings, now).unwrap().is_none());
        agent.status_ms = Some(now - 3_600_000);
        assert!(due(&db, "core", &agent, &key, &settings, now).unwrap().is_some());

        let disabled = Settings { auto_rotate_idle_seconds: 0, ..settings };
        assert!(due(&db, "core", &agent, &key, &disabled, now).unwrap().is_none());
    }

    #[test]
    fn malformed_optional_usage_fields_do_not_prevent_rotation() {
        let (_dir, history) = super::super::testing::journal(&["Infra"]);
        let key = super::super::testing::session(&history, "Infra", "t1");
        let db = history.db().unwrap();
        let now = 100_000_000;
        let agent: Terminal = serde_json::from_value(serde_json::json!({
            "address": "t1", "created_ms": 42, "name": "infra", "template": "swarmhub-codex",
            "state": "live", "status": {"state": "done", "app": "codex", "msg": ""},
            "status_ms": now - POST_REPLY_GRACE_MS
        })).unwrap();

        for usage in [
            r#"{"context_tokens":100000,"window_tokens":"475000"}"#,
            r#"{"context_tokens":100000,"window_tokens":475000,"model":42}"#,
        ] {
            db.execute("UPDATE journal SET session_usage=?1 WHERE launch_key=?2", params![usage, key]).unwrap();
            assert!(due(&db, "core", &agent, &key, &Settings::default(), now).unwrap().is_some());
        }
    }

    #[test]
    fn per_bot_context_rotation_override_triggers_at_custom_limit_and_scales_idle_limit() {
        let (_dir, history) = super::super::testing::journal(&["Jarvis", "Infra"]);
        let k_jarvis = super::super::testing::session(&history, "Jarvis", "t1");
        let db = history.db().unwrap();
        let jarvis_id = super::super::testing::id_of("Jarvis");
        let set = Settings::default(); // 100k active / 90k idle
        let now_ms = 100_000_000_i64;
        let long_idle_ms = now_ms - (set.auto_rotate_idle_seconds as i64) * 1000 - 1_000;

        db.execute(
            "INSERT INTO bot_agent_settings(bot,context_rotation_tokens,auto_mode) VALUES(?1,50000,1)",
            [&jarvis_id],
        )
        .unwrap();

        let make_terminal = |status_ms: i64| -> Terminal {
            serde_json::from_value(serde_json::json!({
                "address": "t1",
                "created_ms": 42,
                "name": "jarvis-jarvis",
                "state": "live",
                "status": {"state": "idle", "app": "antigravity", "msg": ""},
                "status_ms": status_ms,
                "labels": {"swarmhub.launch": k_jarvis}
            }))
            .unwrap()
        };
        let set_tokens = |tokens: i64| {
            db.execute(
                "UPDATE journal SET session_usage=?1 WHERE launch_key=?2",
                params![format!(r#"{{"context_tokens":{tokens},"total_tokens":{tokens}}}"#), k_jarvis],
            )
            .unwrap();
        };

        // Below both 50k active and 45k idle (90% of 50k): does not trigger even when long-idle.
        set_tokens(44_999);
        assert!(due(&db, "core", &make_terminal(long_idle_ms), &k_jarvis, &set, now_ms).unwrap().is_none());

        // At 45k (90% of 50k): triggers when long-idle, does not trigger when freshly idle.
        set_tokens(45_000);
        assert!(due(&db, "core", &make_terminal(now_ms), &k_jarvis, &set, now_ms).unwrap().is_none());
        assert!(due(&db, "core", &make_terminal(long_idle_ms), &k_jarvis, &set, now_ms).unwrap().is_some());

        // At 49,999 freshly idle: still below 50k active limit.
        set_tokens(49_999);
        assert!(due(&db, "core", &make_terminal(now_ms), &k_jarvis, &set, now_ms).unwrap().is_none());

        // At 50,000, the per-bot override applies once the reply grace has elapsed.
        set_tokens(50_000);
        assert!(due(&db, "core", &make_terminal(now_ms), &k_jarvis, &set, now_ms).unwrap().is_none());
        assert!(due(&db, "core", &make_terminal(now_ms - POST_REPLY_GRACE_MS), &k_jarvis, &set, now_ms).unwrap().is_some());
    }

    #[test]
    fn per_bot_context_rotation_300k_override_is_used_without_150k_clamping() {
        let (_dir, history) = super::super::testing::journal(&["Jarvis", "Infra"]);
        let k_jarvis = super::super::testing::session(&history, "Jarvis", "t1");
        let k_infra = super::super::testing::session(&history, "Infra", "t2");
        let db = history.db().unwrap();
        let jarvis_id = super::super::testing::id_of("Jarvis");
        let infra_id = super::super::testing::id_of("Infra");
        let set = Settings::default(); // 100k active / 90k idle
        let now_ms = 100_000_000_i64;

        db.execute(
            "INSERT INTO bot_agent_settings(bot,context_rotation_tokens,auto_mode) VALUES(?1,300000,1)",
            [&jarvis_id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_agent_settings(bot,context_rotation_tokens,auto_mode) VALUES(?1,300000,1)",
            [&infra_id],
        )
        .unwrap();

        // 1. Large-window bot (Antigravity 1M): 300k active and 270k idle (90% of 300k).
        db.execute("UPDATE bots SET template='swarmhub-antigravity' WHERE id=?1", [&jarvis_id]).unwrap();
        let make_agy = |status_ms: i64| -> Terminal {
            serde_json::from_value(serde_json::json!({
                "address": "t1",
                "created_ms": 42,
                "name": "jarvis-jarvis",
                "template": "swarmhub-antigravity",
                "state": "live",
                "status": {"state": "done", "app": "antigravity", "msg": ""},
                "status_ms": status_ms,
                "labels": {"swarmhub.launch": k_jarvis}
            }))
            .unwrap()
        };
        for (tokens, idle_seconds, expected) in [
            (269_999, 1_200, false),
            (270_000, 899, false),
            (270_000, 900, true),
            (299_999, 600, false),
            (300_000, 599, false),
            (300_000, 600, true),
        ] {
            let usage = serde_json::json!({"context_tokens": tokens, "window_tokens": null});
            db.execute("UPDATE journal SET session_usage=?1 WHERE launch_key=?2", params![usage.to_string(), k_jarvis]).unwrap();
            assert_eq!(
                due(&db, "core", &make_agy(now_ms - idle_seconds * 1000), &k_jarvis, &set, now_ms).unwrap().is_some(),
                expected,
                "large_window tokens={tokens}, idle_seconds={idle_seconds}"
            );
        }

        // 2. Non-large-window bot (Codex 475k): 300k is NOT silently clamped to 150k.
        let make_codex = |status_ms: i64| -> Terminal {
            serde_json::from_value(serde_json::json!({
                "address": "t2",
                "created_ms": 42,
                "name": "infra-infra",
                "template": "swarmhub-codex",
                "state": "live",
                "status": {"state": "done", "app": "codex", "msg": ""},
                "status_ms": status_ms,
                "labels": {"swarmhub.launch": k_infra}
            }))
            .unwrap()
        };
        for (window, tokens, idle_seconds, expected) in [
            (475_000, 150_000, 600, false),
            (475_000, 299_999, 600, false),
            (475_000, 300_000, 599, false),
            (475_000, 300_000, 600, true),
            // Smaller model window (258,400) still rotates via 90% emergency (232,560) before hitting window limit.
            (258_400, 232_559, 600, false),
            (258_400, 232_560, 1, true),
        ] {
            let usage = serde_json::json!({"context_tokens": tokens, "window_tokens": window});
            db.execute("UPDATE journal SET session_usage=?1 WHERE launch_key=?2", params![usage.to_string(), k_infra]).unwrap();
            assert_eq!(
                due(&db, "core", &make_codex(now_ms - idle_seconds * 1000), &k_infra, &set, now_ms).unwrap().is_some(),
                expected,
                "codex window={window}, tokens={tokens}, idle_seconds={idle_seconds}"
            );
        }
    }
}
