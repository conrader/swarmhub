//! Turns that told the person nothing. A recurring check-in promises the bot that after the answer
//! "NOTHING TO REPORT" the person is shown nothing, and a trigger wake may end the same way. Such an answer and
//! the task it answers stay in the journal, where the bot's memory, search and handoffs read them. They are
//! marked in `quiet_turns`, and what a person reads (`warm::SHOWN`, the bot list, the activity list) leaves them out.
//!
//! The mark is set where the answer is saved, in the same transaction, so no reader sees the answer in between.
//! What the turn was comes from the rows the workspace typed (`bot_outbox`), never from the text of a task.

use super::{Ctx, notes, rules};
use rusqlite::{Connection, OptionalExtension, params};

/// How far `backfill` has come: the outbox row it goes on below, and 0 once it is through.
const BACKFILL: &str = "quiet_turns_backfill";
/// Outbox rows one clock step looks at.
const BACKFILL_ROWS: i64 = 200;

/// Marks the turn that the reply `reply` of the launch `key` ends, when it is a quiet one. Says whether it is.
pub(crate) fn settle(db: &Connection, key: &str, reply: i64, text: &str) -> rusqlite::Result<bool> {
    mark(db, key, reply, text, false)
}

fn mark(db: &Connection, key: &str, reply: i64, text: &str, past: bool) -> rusqlite::Result<bool> {
    // Nearly every reply ends here, before anything is read.
    if !notes::says_only_quiet(text) {
        return Ok(false);
    }
    let turn = rules::turn(db, key, reply, past)?;
    if !turn.only_ours() {
        return Ok(false);
    }
    let mut kind = db.prepare_cached(
        "SELECT (o.checkin IS NOT NULL AND o.quiet) OR EXISTS(SELECT 1 FROM trigger_event_batches b WHERE b.batch=o.id),
                o.goal IS NOT NULL OR o.mission IS NOT NULL,
                EXISTS(SELECT 1 FROM bot_outbox_rides r WHERE r.task=o.task),
                o.outcome IS 'replied'
         FROM bot_outbox o WHERE o.id=?1",
    )?;
    let (mut newest_may_be_quiet, mut hide, mut keep) = (false, vec![reply], Vec::new());
    for typed in &turn.typed {
        let (may_be_quiet, reports, carries_more, replied): (bool, bool, bool, bool) =
            kind.query_row([typed.outbox], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
        // The answer to a goal step or a mission cycle is its report.
        if reports {
            return Ok(false);
        }
        newest_may_be_quiet = may_be_quiet;
        // A task that also carried another bot's words or a notice stays. So does, among old rows, one that this
        // answer did not settle.
        if may_be_quiet && !carries_more && (replied || !past) {
            hide.push(typed.task);
        } else {
            keep.push(typed.task);
        }
    }
    if !newest_may_be_quiet {
        return Ok(false);
    }
    // A reply that answers a message of the person, or that they wrote a follow-up to, is part of their
    // conversation. A turn that published a file or a page told them something.
    let own: bool = db
        .prepare_cached(
            "SELECT kind='reply' AND answers_task IS NULL AND in_reply_to IS NULL
                    AND NOT EXISTS(SELECT 1 FROM journal_reply_links l WHERE l.reply_id=journal.id)
                    AND NOT EXISTS(SELECT 1 FROM journal f WHERE f.in_reply_to=journal.id)
                    AND NOT EXISTS(SELECT 1 FROM journal a WHERE a.core_id=journal.core_id AND a.address=journal.address
                                     AND a.created_ms=journal.created_ms AND a.kind IN ('artifact','page')
                                     AND a.id>?2 AND a.id<journal.id)
             FROM journal WHERE id=?1",
        )?
        .query_row(params![reply, turn.typed.first().map_or(reply, |typed| typed.task)], |row| row.get(0))
        .optional()?
        .unwrap_or(false);
    if !own {
        return Ok(false);
    }
    for row in hide {
        db.prepare_cached("INSERT OR IGNORE INTO quiet_turns(id) VALUES(?1)")?.execute([row])?;
    }
    // What rode with a task is recorded once the task is confirmed, which can be after a quick answer.
    for row in keep {
        db.prepare_cached("DELETE FROM quiet_turns WHERE id=?1")?.execute([row])?;
    }
    // The activity row keeps its id, because readers resume from the newest one.
    db.prepare_cached("UPDATE workspace_activity SET unread=0 WHERE journal_id=?1 AND unread=1")?
        .execute([reply])?;
    db.prepare_cached(
        "UPDATE bot_history SET unread=0,notify=0 WHERE journal=?1 AND kind='said' AND (unread=1 OR notify=1)",
    )?
    .execute([reply])?;
    Ok(true)
}

/// Clock step: marks the quiet turns from before `quiet_turns` existed, newest first and a few rows at a time.
/// Later turns are marked as their answer is saved.
pub(crate) fn backfill(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    let db = ctx.db;
    let below: Option<i64> = db
        .prepare_cached("SELECT CAST(value AS INTEGER) FROM bot_state WHERE key=?1")?
        .query_row([BACKFILL], |row| row.get(0))
        .optional()?;
    if below == Some(0) {
        return Ok(());
    }
    let rows: Vec<(i64, Option<i64>)> = db
        .prepare_cached(
            "SELECT id, CASE WHEN outcome='replied' AND (cause='outcome' OR (checkin IS NOT NULL AND quiet)) THEN task END
             FROM bot_outbox WHERE id<?1 ORDER BY id DESC LIMIT ?2",
        )?
        .query_map(params![below.unwrap_or(i64::MAX), BACKFILL_ROWS], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut answer = db.prepare_cached(
        "SELECT r.reply_for,r.id,r.text FROM journal t CROSS JOIN journal r
           ON r.core_id=t.core_id AND r.address=t.address AND r.created_ms=t.created_ms AND r.id>t.id
         WHERE t.id=?1 AND r.kind='reply' AND r.reply_for IS NOT NULL ORDER BY r.id LIMIT 1",
    )?;
    for task in rows.iter().filter_map(|row| row.1) {
        let found: Option<(String, i64, String)> =
            answer.query_row([task], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?;
        if let Some((key, reply, text)) = found {
            mark(db, &key, reply, &text, true)?;
        }
    }
    let next = if rows.len() < BACKFILL_ROWS as usize { 0 } else { rows.last().map_or(0, |row| row.0) };
    db.execute(
        "INSERT INTO bot_state (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![BACKFILL, next],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
