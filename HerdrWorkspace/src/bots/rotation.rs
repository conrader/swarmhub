//! Between-turn rollover. Keep the handoff in the bot's private workspace and let its
//! next normal launch (including a warm launch) pick it up without a synthetic turn.
use super::{Bot, Ctx, Settings, Who, notes, rules};
use crate::{ApiError, StoreError, Workspace, core::Terminal, history};
use rusqlite::{Connection, OptionalExtension, params};

const HANDOFF_HEADER: &str =
    "# Conversation so far\n\nRecent exchanges from the previous session, oldest first.\n";
/// Total byte budget for a rotation handoff (~5.5 KiB, inside the 4–6 KB target).
const HANDOFF_MAX_BYTES: usize = 5_600;
/// Cap per individual turn so one long reply cannot crowd out surrounding recent decisions.
const ENTRY_MAX_BYTES: usize = 1_400;
const RECENT_LIMIT: i64 = 32;
const STANDING_INSTRUCTIONS_LEAD: &str = "Standing instructions for this whole conversation:\n";
const FIRST_MESSAGE_MARKER: &str = "\n\nMy first message:\n";
const CARRY_OVER_LEAD: &str = "The chat so far, carried over from your previous session";
const RELEASE_NOTE_LEAD: &str = "Merging and releasing: before merging into main, run `scripts/release-preflight.sh` on the PR branch when the repository has it;";

pub(super) fn ready(agent: &Terminal) -> bool {
    agent.require_live().is_ok()
        && agent
            .status
            .as_ref()
            .is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
}

fn due(
    db: &Connection,
    core: &str,
    agent: &Terminal,
    key: &str,
    set: &Settings,
    now: i64,
) -> rusqlite::Result<Option<(Bot, i64)>> {
    if !ready(agent) {
        return Ok(None);
    }
    let Some(tokens) = db.query_row("SELECT json_extract(session_usage,'$.context_tokens') FROM journal j
        WHERE launch_key=?1 AND core_id=?2 AND address=?3 AND created_ms=?4 AND json_valid(session_usage)
          AND NOT EXISTS(SELECT 1 FROM bot_context_rotations WHERE launch=j.id)",
        params![key, core, agent.address, agent.created_ms], |r| r.get::<_,Option<i64>>(0)).optional()?.flatten()
    else { return Ok(None); };
    let idle_cutoff =
        now.saturating_sub((set.auto_rotate_idle_seconds as i64).saturating_mul(1000));
    if tokens < set.auto_rotate_context_tokens as i64
        && !(tokens >= set.auto_rotate_idle_context_tokens as i64
            && agent
                .status_ms
                .is_some_and(|ms| ms > 0 && ms <= idle_cutoff))
    {
        return Ok(None);
    }
    let Who::Bot(bot) = super::of_launch(db, key)? else {
        return Ok(None);
    };
    if bot.sleeping {
        return Ok(None);
    }
    // Pending outbox rows wait for the rotated fresh session; only active typing blocks rollover.
    let busy: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM helpers h JOIN journal j ON j.id=h.launch
        WHERE h.parent_key=?1 AND j.state='pending') OR EXISTS(SELECT 1 FROM native_children n JOIN journal j ON j.id=n.launch
        WHERE j.launch_key=?1 AND json_extract(n.summary,'$.state') IN ('working','running','blocked','starting'))
        OR EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?2 AND state='typing')",
        params![key, bot.id], |r| r.get(0))?;
    Ok((!busy).then_some((*bot, tokens)))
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
    let file = crate::groups::Upload {
        name: "conversation-so-far.md".into(),
        data: text.into_bytes().into(),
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

fn sanitize_task(raw: &str, bot_instructions: &str) -> String {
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
        if trimmed.starts_with(crate::warm::NOTE_LEAD) {
            skipping_notes = true;
            continue;
        }
        if trimmed == crate::command_reviewer::OPERATIONAL_APPROVAL.trim()
            || trimmed.starts_with(RELEASE_NOTE_LEAD)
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

fn clip_bytes(text: &str, max_bytes: usize) -> String {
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

pub(crate) async fn rotate_if_due(
    w: &Workspace,
    core: &str,
    old: &Terminal,
) -> Result<bool, ApiError> {
    let Some(key) = old.launch_key() else {
        return Ok(false);
    };
    let eligible = |agent: &Terminal| -> Result<Option<(Bot, i64)>, StoreError> {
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
    if w.core.identify().await?.core.id != core {
        return Ok(false);
    }
    let agents = w.core.agents().await?;
    let Some(agent) = agents.iter().find(|a| {
        a.address == old.address && a.created_ms == old.created_ms && a.launch_key() == Some(key)
    }) else {
        return Ok(false);
    };
    let Some((bot, tokens)) = eligible(agent)? else {
        return Ok(false);
    };
    crate::check_rollover(w, core, &agents, agent, key)?;
    let current = w.core.agent(&agent.address, agent.created_ms).await?;
    if current.launch_key() != Some(key)
        || !ready(&current)
        || current.turn() != agent.turn()
        || w.approvals.waits_on(key)?
    {
        return Ok(false);
    }
    let claimed = super::write(&w.history, |ctx| {
        if due(ctx.db, core, &current, key, ctx.set, ctx.now)?.is_none() {
            return Ok(false);
        }
        let note = recent(ctx.db, core, &current, key, &bot.instructions)?;
        let claimed = ctx.db.execute(
            "INSERT OR IGNORE INTO bot_context_rotations(launch,bot,handoff,at_ms)
            SELECT id,?2,?3,?4 FROM journal WHERE launch_key=?1",
            params![key, bot.id, note, ctx.now],
        )?;
        if claimed != 0 {
            record(
                ctx,
                &bot,
                key,
                "context_rotation",
                &format!("Prepared a session handoff at {tokens} context tokens."),
            )?;
        }
        Ok(claimed != 0)
    })?;
    if !claimed {
        return Ok(false);
    }
    let result = w.core.end(&current).await;
    if result.is_ok() {
        // The open hand-offs that went into the old session are given back with the next one's first task.
        super::desk::replaced_session(w, &bot);
        super::desk::kick();
    }
    let message = if result.is_ok() {
        "Session rotated. Its next launch will receive the conversation handoff."
    } else {
        "Automatic session rotation did not finish. Check the session before retrying manually."
    };
    super::write(&w.history, |ctx| {
        record(ctx, &bot, key, "context_rotation_result", message)
    })?;
    result.map(|_| true).map_err(ApiError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
