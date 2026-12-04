//! Between-turn rollover. Keep the handoff in the bot's private workspace and let its
//! next normal launch (including a warm launch) pick it up without a synthetic turn.
use super::{Bot, Ctx, Settings, Who, rules};
use crate::{ApiError, StoreError, Workspace, core::Terminal, history};
use rusqlite::{Connection, OptionalExtension, params};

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
    let busy: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM helpers h JOIN journal j ON j.id=h.launch
        WHERE h.parent_key=?1 AND j.state='pending') OR EXISTS(SELECT 1 FROM native_children n JOIN journal j ON j.id=n.launch
        WHERE j.launch_key=?1 AND json_extract(n.summary,'$.state') IN ('working','running','blocked','starting'))
        OR EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?2 AND state IN ('pending','typing'))",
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

fn recent(db: &Connection, core: &str, agent: &Terminal, key: &str) -> rusqlite::Result<String> {
    let mut stmt = db.prepare("SELECT kind,substr(text,1,2000) FROM (
        SELECT id,kind,text FROM journal WHERE (reply_for=?1 OR (core_id=?2 AND address=?3 AND created_ms=?4))
          AND (kind='reply' OR (kind='task' AND state='sent')) AND length(text)>0 ORDER BY id DESC LIMIT 16)
        ORDER BY id")?;
    let mut note = String::from(
        "# Conversation so far\n\nRecent exchanges from the previous session, oldest first.\n",
    );
    for row in stmt.query_map(params![key, core, agent.address, agent.created_ms], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (kind, text) = row?;
        note.push_str(&format!("\n## {kind}\n\n{text}\n"));
    }
    Ok(note)
}

pub(crate) async fn rotate_if_due(
    w: &Workspace,
    core: &str,
    old: &Terminal,
) -> Result<(), ApiError> {
    let Some(key) = old.launch_key() else {
        return Ok(());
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
        return Ok(());
    }
    let gate =
        |access| crate::terminal_gate(w, &old.address, old.created_ms, access).try_write_owned();
    let Ok(_turn) = gate(crate::TerminalAccess::Task) else {
        return Ok(());
    };
    let Ok(_interactive) = gate(crate::TerminalAccess::Interactive) else {
        return Ok(());
    };
    if w.core.identify().await?.core.id != core {
        return Ok(());
    }
    let agents = w.core.agents().await?;
    let Some(agent) = agents.iter().find(|a| {
        a.address == old.address && a.created_ms == old.created_ms && a.launch_key() == Some(key)
    }) else {
        return Ok(());
    };
    let Some((bot, tokens)) = eligible(agent)? else {
        return Ok(());
    };
    crate::check_rollover(w, core, &agents, agent, key)?;
    let current = w.core.agent(&agent.address, agent.created_ms).await?;
    if current.launch_key() != Some(key)
        || !ready(&current)
        || current.turn() != agent.turn()
        || w.approvals.waits_on(key)?
    {
        return Ok(());
    }
    let claimed = super::write(&w.history, |ctx| {
        if due(ctx.db, core, &current, key, ctx.set, ctx.now)?.is_none() {
            return Ok(false);
        }
        let note = recent(ctx.db, core, &current, key)?;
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
                &format!("Prepared an idle session handoff at {tokens} context tokens."),
            )?;
        }
        Ok(claimed != 0)
    })?;
    if !claimed {
        return Ok(());
    }
    let result = w.core.end(&current).await;
    if result.is_ok() {
        // The open hand-offs that went into the old session are given back with the next one's first task.
        super::desk::replaced_session(w, &bot);
    }
    let message = if result.is_ok() {
        "Idle session rotated. Its next launch will receive the conversation handoff."
    } else {
        "Automatic session rotation did not finish. Check the session before retrying manually."
    };
    super::write(&w.history, |ctx| {
        record(ctx, &bot, key, "context_rotation_result", message)
    })?;
    result.map(|_| ()).map_err(ApiError::from)
}
