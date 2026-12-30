//! Resume a bot's requested next step once its helper finishes an assignment.
use super::{Ctx, Who, rules};
use crate::{core, history::History};
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeMap, HashSet};

const READY_SQL: &str = concat!(
    include_str!("helper-replies.sql"),
    include_str!("helper-followups-ready.sql")
);
// SQLite's default trim removes only ASCII spaces. Match Rust str::trim.
const WHITESPACE: &str = " \t\n\r\x0b\x0c\u{85}\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}";

pub(crate) fn first_assignment_reply(
    db: &rusqlite::Connection,
    key: &str,
    reply: i64,
) -> rusqlite::Result<bool> {
    db.query_row(
        concat!(
            include_str!("helper-replies.sql"),
            "SELECT ?2 IS (SELECT id FROM replies WHERE reply_for=?1
                AND boundary>=(SELECT id FROM journal WHERE launch_key=?1)
                ORDER BY boundary,captured_ns,id LIMIT 1)"
        ),
        params![
            key,
            reply,
            crate::helpers::STOPPED_SOURCE,
            crate::helpers::CLOSED_SOURCE,
            WHITESPACE
        ],
        |r| r.get(0),
    )
}
/// Per-parent coalescing window when sibling helpers/exchanges are still active: burst outcomes batch into one wake.
#[cfg(test)]
const COALESCE_MS: i64 = super::coalesce::DEFAULT_COALESCE_MS;

pub(crate) fn validate_step(step: &str) -> Result<(), String> {
    if step.len() > 2_048 || core::validate_task(step).is_err() {
        return Err("Give the bot a next step of up to 2 KB of plain text.".into());
    }
    Ok(())
}

pub(crate) fn check_eligible(
    db: &rusqlite::Connection,
    parent: &str,
) -> rusqlite::Result<Result<String, String>> {
    let Who::Bot(bot) = super::of_launch(db, parent)? else {
        return Ok(Err("A registered bot can schedule this follow-up in its direct chat.".to_owned()));
    };
    let group: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM group_members WHERE launch_key=?1)",
        [parent],
        |row| row.get(0),
    )?;
    if group {
        return Ok(Err("Helper follow-ups are available in a direct bot chat.".to_owned()));
    }
    Ok(Ok(bot.id))
}

pub(crate) fn insert_for_launch(
    db: &rusqlite::Connection,
    task: i64,
    launch: i64,
    bot_id: &str,
    step: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO helper_followups(task, launch, bot, instruction) VALUES (?1,?2,?3,?4)
         ON CONFLICT(task) DO NOTHING",
        params![task, launch, bot_id, step],
    )?;
    Ok(())
}

pub(crate) fn cancel_for_launch(db: &rusqlite::Connection, launch: i64) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM helper_followups WHERE launch=?1 AND outbox IS NULL",
        [launch],
    )?;
    Ok(())
}

pub(crate) fn recorded_receipt(name: &str) -> String {
    format!("Follow-up recorded for {name}. Finish your turn now and leave chat available.")
}

pub(crate) fn register(
    history: &History,
    parent: &str,
    name: &str,
    step: &str,
) -> Result<String, String> {
    validate_step(step)?;
    super::attempt(history, |ctx| {
        let bot_id = match check_eligible(ctx.db, parent)? {
            Ok(id) => id,
            Err(why) => return Ok(Err(why)),
        };

        let owned: Option<(i64, i64)> = ctx.db.query_row(
            "SELECT h.launch, coalesce((SELECT max(t.id) FROM journal t WHERE t.kind='task'
                AND t.core_id=j.core_id AND t.address=j.address AND t.created_ms=j.created_ms
                AND t.state!='not_sent'), j.id)
             FROM helpers h JOIN journal j ON j.id=h.launch
             WHERE h.parent_key=?1 AND h.name=?2 ORDER BY h.launch DESC LIMIT 1",
            params![parent, name], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let Some((launch, task)) = owned else {
            return Ok(Err(format!("You have no helper named {name}.")));
        };
        let stopped: bool = ctx.db.query_row(
            "SELECT coalesce((SELECT CAST(value AS INTEGER) FROM bot_state WHERE key='floor:'||?1),0)>=?2",
            params![parent, task], |row| row.get(0),
        )?;
        if stopped {
            return Ok(Err("This assignment was stopped.".to_owned()));
        }
        let existing_empty: bool = ctx.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM helper_followups WHERE task=?1 AND outbox IS NULL AND cancelled=0 AND instruction='')",
            [task],
            |row| row.get(0),
        )?;
        if existing_empty {
            ctx.db.execute(
                "UPDATE helper_followups SET instruction=?2 WHERE task=?1 AND outbox IS NULL AND cancelled=0 AND instruction=''",
                params![task, step],
            )?;
        } else {
            insert_for_launch(ctx.db, task, launch, &bot_id, step)?;
        }
        let (existing, cancelled): (String, bool) = ctx.db.query_row(
            "SELECT instruction, cancelled FROM helper_followups WHERE task=?1",
            [task], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if cancelled || existing != step {
            return Ok(Err("That assignment already has a different or cancelled follow-up.".to_owned()));
        }
        Ok(Ok(format!("Follow-up recorded for {name}. Finish this turn. The workspace will send the outcome and your next step to this bot.")))
    }).map_err(|_| "The workspace could not save the helper follow-up.".to_owned())?
}

pub(crate) const PENDING_FOLLOWUPS: &str =
    "SELECT f.task, CASE WHEN j.address IS NOT NULL OR j.state='unconfirmed' THEN j.launch_key END
         FROM helper_followups f INDEXED BY pending_helper_followups JOIN journal j ON j.id=f.launch
         WHERE f.outbox IS NULL AND f.cancelled=0";

/// Snapshot pending assignments before asking Core which terminals are live. A launch which
/// acquires an address during that call must not be mistaken for a terminal that has closed.
pub(crate) fn pending(
    history: &History,
) -> Result<Vec<(i64, Option<String>)>, crate::history::StoreError> {
    let db = history.db()?;
    let mut rows = db.prepare_cached(
        PENDING_FOLLOWUPS,
    )?;
    Ok(rows
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn check(
    history: &History,
    core: &str,
    agents: &[core::Terminal],
    pending: Vec<(i64, Option<String>)>,
) -> Result<(), crate::history::StoreError> {
    if pending.is_empty() {
        return Ok(());
    }
    let live: HashSet<_> = agents
        .iter()
        .filter(|agent| agent.state == "live")
        .filter_map(core::Terminal::launch_key)
        .collect();
    let ended: Vec<_> = pending
        .into_iter()
        .filter_map(|(task, key)| key.filter(|k| !live.contains(k.as_str())).map(|_| task))
        .collect();
    let ended = serde_json::to_string(&ended).map_err(|_| crate::history::StoreError)?;
    if !has_ready(history, core, &ended)? {
        return Ok(());
    }
    // The probe releases the journal guard. Stage from the current rows inside the write transaction.
    let wake_now = super::write(history, |ctx| stage_with_live(ctx, core, &ended, Some(&live)))?;
    if wake_now {
        super::desk::kick();
    }
    Ok(())
}

fn has_ready(
    history: &History,
    core: &str,
    ended_tasks: &str,
) -> Result<bool, crate::history::StoreError> {
    has_ready_on(&*history.db()?, core, ended_tasks)
}

pub(crate) fn has_ready_on(
    db: &rusqlite::Connection,
    core: &str,
    ended_tasks: &str,
) -> Result<bool, crate::history::StoreError> {
    let mut rows = db.prepare_cached(READY_SQL)?;
    Ok(rows.exists(params![
        core,
        ended_tasks,
        crate::helpers::STOPPED_SOURCE,
        crate::helpers::CLOSED_SOURCE,
        WHITESPACE
    ])?)
}

struct Ready {
    task: i64,
    instruction: String,
    bot: String,
    name: String,
    answer: Option<String>,
    source: Option<String>,
    shared: bool,
    launch: i64,
}

/// A finished `--worktree --chain-review` coding helper waiting for its automatic 1-pass review helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingChainReview {
    pub source_launch: i64,
    pub source_task: i64,
    pub bot: String,
    pub base: String,
    pub source_name: String,
    pub source_summary: String,
    pub instruction: String,
}

pub(crate) fn pending_chain_reviews(
    db: &rusqlite::Connection,
) -> rusqlite::Result<Vec<PendingChainReview>> {
    let mut stmt = db.prepare_cached(
        "SELECT source_launch, source_task, bot, base, source_name, source_summary, instruction
         FROM helper_review_chains
         WHERE state='pending'
         ORDER BY source_launch",
    )?;
    stmt.query_map([], |row| {
        Ok(PendingChainReview {
            source_launch: row.get(0)?,
            source_task: row.get(1)?,
            bot: row.get(2)?,
            base: row.get(3)?,
            source_name: row.get(4)?,
            source_summary: row.get(5)?,
            instruction: row.get(6)?,
        })
    })?
    .collect()
}

pub(crate) fn mark_chain_review_running(
    db: &rusqlite::Connection,
    source_launch: i64,
    review_launch: i64,
    review_name: &str,
) -> rusqlite::Result<bool> {
    let changed = db.execute(
        "UPDATE helper_review_chains
         SET review_launch=?2, review_name=?3, state='running'
         WHERE source_launch=?1 AND state='pending'",
        params![source_launch, review_launch, review_name],
    )?;
    Ok(changed == 1)
}

/// If spawning the chained `--review` helper fails, fall back cleanly to delivering the coding
/// helper's summary and saved `--after` step to the parent bot so nothing is ever lost.
pub(crate) fn fallback_chain_review_wakeup(
    ctx: &Ctx<'_>,
    source_launch: i64,
    failed_review: Option<i64>,
    skip_reason: &str,
) -> rusqlite::Result<bool> {
    let row: Option<(String, String, String, String, String)> = ctx
        .db
        .query_row(
            "SELECT bot, base, source_name, source_summary, instruction
             FROM helper_review_chains
             WHERE source_launch=?1 AND EXISTS (
                 SELECT 1 FROM helper_followups f WHERE f.task=helper_review_chains.source_task
                   AND f.launch=?1 AND f.outbox IS NULL AND f.bot=helper_review_chains.bot)
               AND ((state='pending' AND ?2 IS NULL)
                 OR (state='running' AND review_launch=?2))",
            params![source_launch, failed_review],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    let Some((bot, base, source_name, source_summary, instruction)) = row else {
        return Ok(false);
    };
    if let Some(review) = failed_review {
        // Retire only the failed launch's step in the same transaction as the fallback.
        let retired = ctx.db.execute(
            "UPDATE helper_followups SET cancelled=1
             WHERE task=?1 AND launch=?1 AND cancelled=0 AND outbox IS NULL
               AND EXISTS (SELECT 1 FROM journal WHERE id=?1 AND state IN ('not_sent','start_not_observed'))",
            [review],
        )?;
        if retired != 1 {
            return Ok(false);
        }
    }
    ctx.db.execute(
        "UPDATE helper_review_chains SET state='skipped' WHERE source_launch=?1",
        [source_launch],
    )?;
    let steps = format_saved_step(&instruction);
    let mut text = format!(
        "[From SwarmHub] Your helper {source_name} finished its assignment.{steps}\n\nHelper reply (up to 2,000 characters):\n{source_summary}\n\nAutomatic --chain-review against {base} was skipped ({skip_reason}); run `swarmhub-herdr helper start --review {base}` manually before merging."
    );
    if let Some(note) = crate::helpers::worktree::left_behind(ctx.db, source_launch) {
        text = format!("{text}\n\n{note}");
    }
    let outbox = rules::post(
        ctx,
        rules::Post {
            bot: &bot,
            text: &text,
            cause: "outcome",
            ..Default::default()
        },
    )?;
    // Keep the fallback attached to its assignment so a later Stop drops
    // this pending outcome just like an ordinary helper continuation.
    ctx.db.execute(
        "UPDATE helper_followups SET outbox=?2,cancelled=0 WHERE task=(
            SELECT source_task FROM helper_review_chains WHERE source_launch=?1
         ) AND launch=?1 AND bot=?3 AND outbox IS NULL",
        params![source_launch, outbox, bot],
    )?;
    super::coalesce::apply_for_outcomes(
        ctx,
        &bot,
        &[outbox],
        true,
        None,
        super::coalesce::window_ms(),
    )?;
    Ok(true)
}

fn sanitize_reply(reply: &str) -> String {
    reply
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn format_saved_step(instruction: &str) -> String {
    let trimmed = instruction.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(" Your saved next step: {trimmed}")
    }
}

/// Whether the helper launched as journal row `launch` is a review helper.
fn is_review(db: &rusqlite::Connection, launch: i64) -> bool {
    db.query_row("SELECT launch_key FROM journal WHERE id=?1", [launch], |row| row.get::<_, String>(0))
        .is_ok_and(|key| crate::helpers::is_review(db, &key))
}

/// Whether `bot` still has other active helpers: either another unstaged follow-up for this bot,
/// or a live helper terminal of the same parent launch that has not answered its latest task yet.
// The follow-up sweep holds a write transaction. Only live terminals can
// affect the batching decision. Start with their keys even for a parent with
// thousands of historical helpers, and stop at the first unfinished sibling.
#[cfg(test)]
const LIVE_SIBLING: &str = "SELECT EXISTS (
         SELECT 1 FROM json_each(?3) live
         CROSS JOIN journal j ON j.launch_key=live.value
         CROSS JOIN helpers h ON h.launch=j.id
         WHERE j.core_id=?1
           AND h.parent_key IN (
               SELECT DISTINCT h2.parent_key
               FROM helper_followups f2
               CROSS JOIN helpers h2 ON h2.launch=f2.launch
               WHERE f2.bot=?2
           )
           AND NOT EXISTS (
               SELECT 1 FROM helper_replies r
               WHERE r.reply_for=j.launch_key AND trim(r.text,?4)!=''
                 AND r.boundary >= coalesce((
                     SELECT max(t.id) FROM journal t
                     WHERE t.kind='task' AND t.core_id=j.core_id
                       AND t.address=j.address AND t.created_ms=j.created_ms
                       AND t.state!='not_sent'
                 ), j.id)
           ))";

#[cfg(test)]
pub(crate) fn has_active_sibling_helpers(
    db: &rusqlite::Connection,
    core: &str,
    bot: &str,
    live: Option<&HashSet<&str>>,
) -> rusqlite::Result<bool> {
    let pending_followup: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM helper_followups WHERE bot=?1 AND outbox IS NULL AND cancelled=0)
             OR EXISTS(SELECT 1 FROM helper_review_chains WHERE bot=?1 AND state IN ('pending','running'))",
        [bot],
        |row| row.get(0),
    )?;
    if pending_followup {
        return Ok(true);
    }
    let Some(live) = live.filter(|keys| !keys.is_empty()) else {
        return Ok(false);
    };
    let keys = serde_json::to_string(live)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    db.prepare_cached(LIVE_SIBLING)?
        .query_row(params![core, bot, keys, WHITESPACE], |row| row.get(0))
}

#[cfg(test)]
fn stage(ctx: &Ctx<'_>, core: &str, ended_tasks: &str) -> rusqlite::Result<()> {
    stage_with_live(ctx, core, ended_tasks, None).map(|_| ())
}

fn stage_with_live(
    ctx: &Ctx<'_>,
    core: &str,
    ended_tasks: &str,
    live: Option<&HashSet<&str>>,
) -> rusqlite::Result<bool> {
    // Bound each reply to the assignment which requested it, even if the helper is reused before the sweep.
    let mut rows = ctx.db.prepare_cached(READY_SQL)?;
    let ready = rows
        .query_map(
            params![
                core,
                ended_tasks,
                crate::helpers::STOPPED_SOURCE,
                crate::helpers::CLOSED_SOURCE,
                WHITESPACE
            ],
            |row| {
                Ok(Ready {
                    task: row.get(0)?,
                    instruction: row.get(1)?,
                    bot: row.get(2)?,
                    name: row.get(3)?,
                    answer: row.get(4)?,
                    source: row.get(6)?,
                    shared: row.get(8)?,
                    launch: row.get(7)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut staged_by_bot: BTreeMap<String, (Vec<i64>, bool)> = BTreeMap::new();
    let mut wake_now = false;
    for item in ready {
        let name = &item.name;
        // 1. If this finished helper is a chained `--review` helper, deliver ONE combined wakeup
        // containing both the coding helper's summary, the review verdict, and the saved --after step.
        let running_chain: Option<(i64, String, String, String, String)> = ctx
            .db
            .query_row(
                "SELECT source_launch, source_name, source_summary, base, instruction
                 FROM helper_review_chains
                 WHERE review_launch=?1 AND state='running'",
                [item.task],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()?;
        if let Some((source_launch, source_name, source_summary, base, chain_instruction)) = running_chain {
            // A saved reply wins over a missing start observation. An uncertain launch
            // stays claimed until a reply or terminal closure, never a second launch.
            if item.answer.is_none()
                && let Some(reason) = ctx.db.query_row(
                    "SELECT CASE state WHEN 'start_not_observed' THEN 'review start was not observed'
                            ELSE coalesce(nullif(detail,''),'review task was not sent') END
                     FROM journal WHERE id=?1 AND state IN ('not_sent','start_not_observed')",
                    [item.launch],
                    |row| row.get::<_, String>(0),
                ).optional()?
            {
                wake_now |= fallback_chain_review_wakeup(ctx, source_launch, Some(item.launch), &reason)?;
                continue;
            }
            let effective_instruction = if item.instruction.trim().is_empty() {
                chain_instruction.as_str()
            } else {
                item.instruction.as_str()
            };
            let steps = format_saved_step(effective_instruction);
            let review_section = match &item.answer {
                Some(_) if crate::helpers::checked_chain_review(ctx.db, item.launch, &item.bot).is_none() => {
                    "UNVERIFIED: missing, stale or ambiguous review evidence. Do not merge on this verdict.".into()
                }
                Some(reply) => {
                    let reply = sanitize_reply(reply);
                    let review_note = match item.source.as_deref() {
                        Some(crate::helpers::STOPPED_SOURCE) => {
                            format!("Chained review helper {name} was stopped before giving a final verdict. Last output (up to 2,000 characters):\n{reply}")
                        }
                        Some(crate::helpers::CLOSED_SOURCE) => {
                            format!("Chained review helper {name} closed without a final verdict. Last output (up to 2,000 characters):\n{reply}")
                        }
                        _ => format!("Review helper ({name} against {base}) UNVERIFIED verdict (up to 2,000 characters):\n{reply}"),
                    };
                    format!(
                        "{review_note}\n\nVerify full details before merging with `swarmhub-herdr helper read {name}` (and `swarmhub-herdr helper read {source_name}`)."
                    )
                }
                None => format!(
                    "Chained review helper {name} closed without a saved verdict. Run `swarmhub-herdr helper read {name}` or run `swarmhub-herdr helper start --review {base}` before merging."
                ),
            };
            let mut text = format!(
                "[From SwarmHub] Your helper {source_name} finished its assignment and completed automatic --chain-review ({name} against {base}).{steps}\n\nCoding helper ({source_name}) summary (up to 2,000 characters):\n{source_summary}\n\n{review_section}"
            );
            if let Some(note) = crate::helpers::worktree::left_behind(ctx.db, source_launch) {
                text = format!("{text}\n\n{note}");
            }
            ctx.db.execute(
                "UPDATE helper_review_chains SET state='completed' WHERE source_launch=?1",
                [source_launch],
            )?;
            let outbox = rules::post(
                ctx,
                rules::Post {
                    bot: &item.bot,
                    text: &text,
                    cause: "outcome",
                    ..Default::default()
                },
            )?;
            ctx.db.execute(
                "UPDATE helper_followups SET outbox=?2 WHERE task=?1",
                params![item.task, outbox],
            )?;
            let review_urgent = item.answer.is_none()
                || matches!(
                    item.source.as_deref(),
                    Some(crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
                )
                || item
                    .answer
                    .as_deref()
                    .is_some_and(super::coalesce::is_urgent_outcome_text);
            let entry = staged_by_bot.entry(item.bot).or_default();
            entry.0.push(outbox);
            entry.1 |= review_urgent;
            continue;
        }

        // 2. If this finished coding helper was started with `--worktree --chain-review [BASE]`
        // and finished cleanly WITH commits on its branch, stage a pending chained review WITHOUT
        // waking the parent bot in between. If it made no commits or failed/stopped without commits,
        // skip the chained review and wake the parent bot normally.
        let chain_base: Option<String> = ctx
            .db
            .query_row(
                "SELECT chain_review_base FROM helpers WHERE launch=?1",
                [item.launch],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if item.task == item.launch
            && let Some(base) = chain_base.as_ref()
            && let Some(reply) = &item.answer
            && !matches!(
                item.source.as_deref(),
                Some(crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
            )
            && crate::helpers::worktree::has_commits(ctx.db, item.launch, base)
        {
            let already_chained: bool = ctx.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM helper_review_chains WHERE source_launch=?1)",
                [item.launch],
                |row| row.get(0),
            )?;
            if !already_chained {
                let summary = sanitize_reply(reply);
                ctx.db.execute(
                    "INSERT INTO helper_review_chains(
                        source_launch, source_task, bot, base, source_name, source_summary, instruction, state, created_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
                    params![
                        item.launch,
                        item.task,
                        item.bot,
                        base,
                        item.name,
                        summary,
                        item.instruction,
                        ctx.now
                    ],
                )?;
                ctx.db.execute(
                    "UPDATE helper_followups SET cancelled=1 WHERE task=?1",
                    [item.task],
                )?;
                continue;
            }
        }

        let steps = format_saved_step(&item.instruction);
        let text = match &item.answer {
            Some(reply) => {
                let reply = sanitize_reply(reply);
                let opening = match item.source.as_deref() {
                    Some(crate::helpers::STOPPED_SOURCE) => {
                        format!("Your helper {name} was stopped before it gave a final answer. Its last output is below: check it before you go on.")
                    }
                    Some(crate::helpers::CLOSED_SOURCE) => {
                        format!("Your helper {name} closed without a final answer. Its last output is below: check it before you go on.")
                    }
                    _ => format!("Your helper {name} finished its assignment."),
                };
                let unverified = if is_review(ctx.db, item.launch) {
                    format!("\n\nThis review verdict is UNVERIFIED: run `swarmhub-herdr helper read {name}` in your repo before merging; trust only what that prints.")
                } else {
                    String::new()
                };
                format!("[From SwarmHub] {opening}{steps}\n\nHelper reply (up to 2,000 characters):\n{reply}{unverified}")
            }
            None if item.shared => format!(
                "[From SwarmHub] Your helper {name} closed without a separate answer to your later message. The answer it gave after that message (already sent to you) may cover it.{steps}"
            ),
            None => format!(
                "[From SwarmHub] Your helper {name} closed without a saved answer to this assignment. Check its result before continuing.{steps}"
            ),
        };
        let mut text = text;
        if (item.answer.is_none()
            || matches!(
                item.source.as_deref(),
                Some(crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
            ))
            && let Some(plan) = crate::helpers::worktree::remembered(ctx.db, item.launch)?
            && let Some((_, head)) = crate::helpers::worktree::review_refs(
                &plan,
                chain_base.as_deref().unwrap_or("HEAD"),
            )
        {
            text.push_str(&format!("\n\nExisting branch commit {head} is unverified. Inspect it before retrying. No helper was relaunched."));
        }
        // A worktree the helper kept, or never removed.
        let launch: Option<i64> = ctx
            .db
            .query_row("SELECT launch FROM helper_followups WHERE task=?1", [item.task], |row| row.get(0))
            .optional()?;
        let text = match launch.and_then(|launch| crate::helpers::worktree::left_behind(ctx.db, launch)) {
            Some(note) => format!("{text}\n\n{note}"),
            None => text,
        };
        let outbox = rules::post(
            ctx,
            rules::Post {
                bot: &item.bot,
                text: &text,
                cause: "outcome",
                ..Default::default()
            },
        )?;
        ctx.db.execute(
            "UPDATE helper_followups SET outbox=?2 WHERE task=?1",
            params![item.task, outbox],
        )?;
        let item_urgent = item.answer.is_none()
            || matches!(
                item.source.as_deref(),
                Some(crate::helpers::STOPPED_SOURCE | crate::helpers::CLOSED_SOURCE)
            )
            || item
                .answer
                .as_deref()
                .is_some_and(super::coalesce::is_urgent_outcome_text);
        let entry = staged_by_bot.entry(item.bot).or_default();
        entry.0.push(outbox);
        entry.1 |= item_urgent;
    }
    let live_ctx = live.map(|keys| (core, keys));
    let window = super::coalesce::window_ms();
    for (bot, (outbox_ids, urgent)) in staged_by_bot {
        wake_now |= super::coalesce::apply_for_outcomes(
            ctx,
            &bot,
            &outbox_ids,
            urgent,
            live_ctx,
            window,
        )?;
    }
    Ok(wake_now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_assignment() -> (tempfile::TempDir, History) {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                      (1,'parent-key','core','t1',1,'parent','task','sent','parent work',1),
                      (2,'child-key','core','t2',2,'helper','task','sent','first assignment',2);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                      VALUES(2,'parent-key','sampler','easy','code','default');",
            )
            .unwrap();
        register(&history, "parent-key", "sampler", "verify first").unwrap();
        (scratch, history)
    }

    #[test]
    fn only_live_siblings_delay_the_wakeup() {
        let (_scratch, history) = pending_assignment();
        let db = history.db().unwrap();
        db.execute("UPDATE helper_followups SET cancelled=1", []).unwrap();
        let active = |key| has_active_sibling_helpers(
            &db, "core", "owner", Some(&HashSet::from([key])),
        ).unwrap();
        assert!(!active("parent-key"));
        assert!(active("child-key"));
        let mut plan = db
            .prepare(&format!("EXPLAIN QUERY PLAN {LIVE_SIBLING}"))
            .unwrap();
        let steps = plan
            .query_map(params!["core", "owner", "[]", WHITESPACE], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            steps
                .iter()
                .any(|s| s.contains("SEARCH j ") && s.contains("launch_key=?")),
            "{steps:?}"
        );
        assert!(
            steps.iter().any(|s| s.contains("helper_followups_by_bot")),
            "{steps:?}"
        );
    }

    fn live_child() -> core::Terminal {
        serde_json::from_value(serde_json::json!({
            "address": "t2",
            "state": "live",
            "created_ms": 2,
            "labels": {"swarmhub.launch": "child-key"},
        }))
        .unwrap()
    }

    #[test]
    fn a_live_unanswered_followup_can_be_checked_while_another_connection_writes() {
        let (_scratch, history) = pending_assignment();
        let agents = [live_child()];
        history
            .db()
            .unwrap()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let mut writer = crate::history::connection(history.file()).unwrap();
        let tx = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
             VALUES('core','child-key','helper','reply','received','DONE',3)",
            [],
        )
        .unwrap();

        let snapshot = pending(&history).unwrap();
        assert_eq!(snapshot.len(), 1);
        check(&history, "core", &agents, snapshot.clone()).unwrap();
        assert_eq!(pending(&history).unwrap(), snapshot);

        tx.commit().unwrap();
        check(&history, "core", &agents, snapshot).unwrap();
        assert!(pending(&history).unwrap().is_empty());
    }

    #[test]
    fn failed_first_delivery_does_not_close_a_live_helper_or_its_resend() {
        let (_scratch, history) = pending_assignment();
        let live = [live_child()];
        history.db().unwrap().execute("UPDATE journal SET state='not_sent' WHERE id=2", []).unwrap();
        let initial = pending(&history).unwrap();
        check(&history, "core", &live, initial.clone()).unwrap();
        assert_eq!(pending(&history).unwrap(), initial);

        // A resend adds a task to the same terminal. The launch keeps its original receipt.
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(3,'core','t2',2,'helper','task','sent','try again',3);"
        ).unwrap();
        register(&history, "parent-key", "sampler", "verify retry").unwrap();
        let both = pending(&history).unwrap();
        assert_eq!(both.len(), 2);
        assert!(!has_ready(&history, "core", "[]").unwrap());
        check(&history, "core", &live, both.clone()).unwrap();
        assert_eq!(pending(&history).unwrap(), both);

        history.db().unwrap().execute_batch(
            "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
             VALUES('core','child-key','helper','reply','received','DONE',4);"
        ).unwrap();
        check(&history, "core", &live, both.clone()).unwrap();
        check(&history, "core", &live, both).unwrap();
        assert_eq!(pending(&history).unwrap(), vec![(3, Some("child-key".into()))]);

        // Only actual closure can settle the later hook without a separate answer.
        check(&history, "core", &[], pending(&history).unwrap()).unwrap();
        let texts = history.db().unwrap()
            .prepare("SELECT text FROM bot_outbox WHERE bot='owner' ORDER BY id").unwrap()
            .query_map([], |r| r.get::<_, String>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].contains("DONE") && texts[0].contains("verify first"));
        assert!(texts[1].contains("without a separate answer") && texts[1].contains("verify retry"));
    }

    #[test]
    fn terminal_acquired_during_sweep_waits_for_a_fresh_snapshot_before_closure() {
        for state in [crate::history::State::NotSent, crate::history::State::StartNotObserved] {
            let (_scratch, history) = pending_assignment();
            history.db().unwrap().execute(
                "UPDATE journal SET state='pending',address=NULL,created_ms=NULL WHERE id=2", [],
            ).unwrap();
            let early = pending(&history).unwrap();
            assert_eq!(early, vec![(2, None)]);
            history.finish(2, state, None, Some(&live_child())).unwrap();
            check(&history, "core", &[], early).unwrap();
            let fresh = pending(&history).unwrap();
            assert_eq!(fresh, vec![(2, Some("child-key".into()))]);
            check(&history, "core", &[], fresh).unwrap();
            assert!(pending(&history).unwrap().is_empty());
        }
    }

    #[test]
    fn a_stale_readiness_hit_cannot_stage_a_duplicate_followup() {
        let (_scratch, history) = pending_assignment();
        let snapshot = pending(&history).unwrap();
        let ended = "[2]";
        assert!(has_ready(&history, "core", ended).unwrap());

        // Another sweep stages the ended assignment after our probe and before our write.
        check(&history, "core", &[], snapshot).unwrap();
        super::super::write(&history, |ctx| stage(ctx, "core", ended)).unwrap();

        let (count, text): (i64, String) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*), coalesce(max(text),'') FROM bot_outbox WHERE bot='owner'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert!(text.contains("closed without a saved answer") && text.contains("verify first"));
    }

    #[test]
    fn followups_stay_with_their_assignment_and_resume_only_once() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("workspace");
        let history = History::open_at(&directory).unwrap();
        history.db().unwrap().execute_batch(
            "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
             INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (1,'parent-key','core','t1',1,'parent','task','sent','parent work',1),
                  (2,'child-key','core','t2',2,'helper','task','sent','first assignment',2);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                  VALUES(2,'parent-key','sampler','easy','code','default');",
        ).unwrap();

        assert!(register(&history, "child-key", "sampler", "verify first").is_err());
        assert!(register(&history, "parent-key", "other", "verify first").is_err());
        register(&history, "parent-key", "sampler", "verify first").unwrap();
        register(&history, "parent-key", "sampler", "verify first").unwrap();
        assert!(register(&history, "parent-key", "sampler", "different action").is_err());
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                  VALUES('core','child-key','helper','reply','received','FIRST RESULT',3);
             INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                  VALUES('core','t2',2,'helper','task','sent','second assignment',3);
             INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                  VALUES('core','child-key','helper','reply','received','SECOND RESULT',4);",
            )
            .unwrap();
        register(&history, "parent-key", "sampler", "verify second").unwrap();
        drop(history);
        let history = History::open_at(&directory).unwrap();
        for _ in 0..2 {
            super::super::write(&history, |ctx| stage(ctx, "core", "[]")).unwrap();
        }
        let rows = history
            .db()
            .unwrap()
            .prepare("SELECT text FROM bot_outbox WHERE bot='owner' ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("verify first") && rows[0].contains("FIRST RESULT") && !rows[0].contains("SECOND RESULT"));
        assert!(rows[1].contains("verify second") && rows[1].contains("SECOND RESULT"));
        assert!(pending(&history).unwrap().is_empty());
        // This is the bot's own next step, including when messages from peers are off.
        history.db().unwrap().execute_batch(
            "UPDATE bots SET takes_messages=0 WHERE id='owner';
             UPDATE bot_outbox SET state='typing',task=3 WHERE id=(SELECT min(id) FROM bot_outbox);"
        ).unwrap();
        let first = history
            .db()
            .unwrap()
            .query_row("SELECT min(id) FROM bot_outbox", [], |r| r.get(0))
            .unwrap();
        let delivery = crate::warm::Wait::Outbox { id: first, task: 3 };
        assert!(delivery.check_outbox(&history).is_ok());
        super::super::write(&history, |ctx| {
            let owner = super::super::one(ctx.db, "owner")?.unwrap();
            rules::stop(ctx, &owner, rules::Why::Person)?;
            Ok(())
        })
        .unwrap();
        let dropped: i64 = history
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM bot_outbox WHERE state='dropped'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dropped, 1);
        assert!(delivery.check_outbox(&history).is_err());
    }

    #[test]
    fn the_wake_for_a_review_helper_says_its_verdict_is_unverified_until_read_through_the_cli() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        history.db().unwrap().execute_batch(
            "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
             INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (1,'parent-key','core','t1',1,'parent','task','sent','parent work',1),
                  (2,'review-key','core','t2',2,'helper','task','sent','Review the change',2),
                  (3,'plain-key','core','t3',3,'helper','task','sent','Count lines',3);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                  (2,'parent-key','reviewer','easy','code','default'),
                  (3,'parent-key','counter','easy','code','default');
             INSERT INTO bot_state(key,value) VALUES('review_check:review-key','head=1'),('review_dir:review-key','/work/repo');
             INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms) VALUES
                  ('core','review-key','helper','reply','received','PASS',4),
                  ('core','plain-key','helper','reply','received','42 lines',4);",
        ).unwrap();
        register(&history, "parent-key", "reviewer", "merge if it passes").unwrap();
        register(&history, "parent-key", "counter", "use the count").unwrap();
        super::super::write(&history, |ctx| stage(ctx, "core", "[]")).unwrap();
        let rows = history
            .db()
            .unwrap()
            .prepare("SELECT text FROM bot_outbox WHERE bot='owner' ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let review = rows.iter().find(|text| text.contains("PASS")).unwrap();
        assert!(review.contains("UNVERIFIED") && review.contains("swarmhub-herdr helper read reviewer"), "{review}");
        let plain = rows.iter().find(|text| text.contains("42 lines")).unwrap();
        assert!(!plain.contains("UNVERIFIED"), "{plain}");
    }

    /// On DMT (2 to 4 Dec) most "closed or moved on without a saved answer" notes came seconds after the bot sent
    /// its helper a further message while the helper still worked: the helper's next answer covered both, and it
    /// came minutes later. An assignment waits for that answer, and one answer resumes the bot once.
    #[test]
    fn a_further_message_to_a_working_helper_does_not_end_its_assignment() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        history.db().unwrap().execute_batch(
            "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
             INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (1,'parent-key','core','t1',1,'parent','task','sent','parent work',1),
                  (2,'child-key','core','t2',2,'helper','task','sent','first assignment',2);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                  VALUES(2,'parent-key','sampler','easy','code','default');",
        ).unwrap();
        register(&history, "parent-key", "sampler", "verify first").unwrap();
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
                  VALUES(3,'core','t2',2,'helper','task','sent','also check the docs',3);",
        ).unwrap();
        register(&history, "parent-key", "sampler", "verify docs").unwrap();
        let outbox = |history: &History| -> Vec<String> {
            history.db().unwrap()
                .prepare("SELECT text FROM bot_outbox WHERE bot='owner' ORDER BY id").unwrap()
                .query_map([], |row| row.get::<_, String>(0)).unwrap()
                .collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        super::super::write(&history, |ctx| stage(ctx, "core", "[]")).unwrap();
        assert!(outbox(&history).is_empty(), "{:?}", outbox(&history));
        assert_eq!(pending(&history).unwrap().len(), 2);

        history.db().unwrap().execute_batch(
            "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                  VALUES('core','child-key','helper','reply','received','BOTH DONE',4);",
        ).unwrap();
        for _ in 0..2 {
            super::super::write(&history, |ctx| stage(ctx, "core", "[]")).unwrap();
        }
        let rows = outbox(&history);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(
            rows[0].contains("finished its assignment") && rows[0].contains("verify first")
                && rows[0].contains("BOTH DONE") && !rows[0].contains("without a saved answer"),
            "{}", rows[0]
        );
        // The later message waits for an answer of its own, and that answer is forwarded on its own.
        assert_eq!(pending(&history).unwrap().len(), 1);
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                  VALUES('core','child-key','helper','reply','received','DOCS CHECKED',5);",
        ).unwrap();
        super::super::write(&history, |ctx| stage(ctx, "core", "[]")).unwrap();
        let rows = outbox(&history);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[1].contains("verify docs") && rows[1].contains("DOCS CHECKED") && !rows[1].contains("BOTH DONE"), "{}", rows[1]);

        // A helper that ends without a separate answer to a later message: the bot is told its earlier answer,
        // which came after that message, may cover it.
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
                  VALUES(20,'core','t2',2,'helper','task','sent','and the changelog',6);",
        ).unwrap();
        register(&history, "parent-key", "sampler", "verify notes").unwrap();
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
                  VALUES(21,'core','t2',2,'helper','task','sent','and the readme',7);
             INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                  VALUES('core','child-key','helper','reply','received','NOTES DONE',8);",
        ).unwrap();
        register(&history, "parent-key", "sampler", "verify readme").unwrap();
        super::super::write(&history, |ctx| stage(ctx, "core", "[21]")).unwrap();
        let rows = outbox(&history);
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows[2].contains("verify notes") && rows[2].contains("NOTES DONE"), "{}", rows[2]);
        assert!(
            rows[3].contains("verify readme") && rows[3].contains("closed without a separate answer")
                && rows[3].contains("may cover it"),
            "{}", rows[3]
        );
        assert!(pending(&history).unwrap().is_empty());
    }

    #[test]
    fn shared_validation_insert_and_cancel_cleanup_work_for_atomic_after() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                      (1,'parent-key','core','t1',1,'parent','task','sent','parent work',1),
                      (2,'child-key','core',NULL,NULL,'helper','task','pending','pending assignment',2);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                      VALUES(2,'parent-key','worker','easy','code','default');",
            )
            .unwrap();

        assert!(validate_step("").is_err());
        assert!(validate_step(&"x".repeat(2_049)).is_err());
        assert!(validate_step("verify and merge").is_ok());

        let db = history.db().unwrap();
        assert_eq!(check_eligible(&db, "parent-key").unwrap(), Ok("owner".into()));
        assert!(check_eligible(&db, "child-key").unwrap().is_err());
        assert!(check_eligible(&db, "unknown-key").unwrap().is_err());

        insert_for_launch(&db, 2, 2, "owner", "verify and merge").unwrap();
        assert_eq!(recorded_receipt("worker"), "Follow-up recorded for worker. Finish your turn now and leave chat available.");
        drop(db);
        assert_eq!(pending(&history).unwrap(), vec![(2, None)]);

        // Launch failure cleans up the pending follow-up row completely.
        let db = history.db().unwrap();
        cancel_for_launch(&db, 2).unwrap();
        drop(db);
        assert!(pending(&history).unwrap().is_empty());
    }

    #[test]
    fn single_helper_finishing_with_no_active_siblings_wakes_immediately() {
        let (_scratch, history) = pending_assignment();
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                 VALUES('core','child-key','helper','reply','received','ALL DONE',100)",
                [],
            )
            .unwrap();
        let set = super::super::Settings::default();
        let t0 = 1_000_000;
        let live = HashSet::from(["child-key"]);
        let wake_now = super::super::testing::at(&history, t0, &set, |ctx| {
            stage_with_live(ctx, "core", "[]", Some(&live))
        });
        assert!(wake_now);
        let (id, retry_after_ms): (i64, i64) = history
            .db()
            .unwrap()
            .query_row(
                "SELECT id, retry_after_ms FROM bot_outbox WHERE bot='owner'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(id > 0);
        assert_eq!(retry_after_ms, 0);
    }

    #[test]
    fn burst_helper_completions_coalesce_while_siblings_run_and_batch_into_one_wake() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                      (1,'parent-key','core','t1',1,'parent','task','sent','parent work',1),
                      (2,'h1-key','core','t2',2,'helper','task','sent','part 1',2),
                      (3,'h2-key','core','t3',3,'helper','task','sent','part 2',3),
                      (4,'h3-key','core','t4',4,'helper','task','sent','part 3',4);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                      (2,'parent-key','h1','easy','code','default'),
                      (3,'parent-key','h2','easy','code','default'),
                      (4,'parent-key','h3','easy','code','default');",
            )
            .unwrap();
        register(&history, "parent-key", "h1", "merge h1").unwrap();
        register(&history, "parent-key", "h2", "merge h2").unwrap();
        register(&history, "parent-key", "h3", "merge h3").unwrap();

        let set = super::super::Settings::default();
        let t0 = 1_000_000;
        let live = HashSet::from(["h1-key", "h2-key", "h3-key"]);

        // h1 finishes at t0 while h2 and h3 are still running -> held for COALESCE_MS.
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                 VALUES('core','h1-key','helper','reply','received','H1 DONE',10)",
                [],
            )
            .unwrap();
        let wake1 = super::super::coalesce::with_window_ms(COALESCE_MS, || {
            super::super::testing::at(&history, t0, &set, |ctx| {
                stage_with_live(ctx, "core", "[]", Some(&live))
            })
        });
        assert!(!wake1);

        // h2 finishes 5s later while h3 is still running -> held to the same t0 + COALESCE_MS window.
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                 VALUES('core','h2-key','helper','reply','received','H2 DONE',15)",
                [],
            )
            .unwrap();
        let wake2 = super::super::coalesce::with_window_ms(COALESCE_MS, || {
            super::super::testing::at(&history, t0 + 5_000, &set, |ctx| {
                stage_with_live(ctx, "core", "[]", Some(&live))
            })
        });
        assert!(!wake2);

        let rows: Vec<(i64, i64)> = history
            .db()
            .unwrap()
            .prepare("SELECT id, retry_after_ms FROM bot_outbox WHERE bot='owner' ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, t0 + COALESCE_MS);
        assert_eq!(rows[1].1, t0 + COALESCE_MS);

        // Before the window elapses, h2 is not mergeable yet; once t0 + COALESCE_MS arrives, h1 + h2 batch into one wake.
        let db = history.db().unwrap();
        assert!(
            super::super::desk::mergeable_behind_at(&db, "owner", rows[0].0, t0 + 5_000)
                .unwrap()
                .is_empty()
        );
        let merged =
            super::super::desk::mergeable_behind_at(&db, "owner", rows[0].0, t0 + COALESCE_MS)
                .unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, rows[1].0);
        assert!(merged[0].text.contains("H2 DONE"));
        drop(db);

        // If the last sibling (h3) finishes before the window expires, all held outcomes release immediately.
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                 VALUES('core','h3-key','helper','reply','received','H3 DONE',18)",
                [],
            )
            .unwrap();
        let wake3 = super::super::testing::at(&history, t0 + 8_000, &set, |ctx| {
            stage_with_live(ctx, "core", "[]", Some(&live))
        });
        assert!(wake3);
        let retries: Vec<i64> = history
            .db()
            .unwrap()
            .prepare("SELECT retry_after_ms FROM bot_outbox WHERE bot='owner' ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(retries, vec![0, 0, 0]);
        let db = history.db().unwrap();
        let merged_all =
            super::super::desk::mergeable_behind_at(&db, "owner", rows[0].0, t0 + 8_000).unwrap();
        assert_eq!(merged_all.len(), 2);
        assert!(merged_all[0].text.contains("H2 DONE"));
        assert!(merged_all[1].text.contains("H3 DONE"));
    }

    fn setup_chain_repo(
        scratch: &tempfile::TempDir,
        branch: &str,
        dir: &str,
        base_sha: &str,
        branch_sha: &str,
        create_worktree_dir: bool,
    ) -> std::path::PathBuf {
        let repo = scratch.path().join("repo");
        std::fs::create_dir_all(repo.join(".git/refs/heads")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(repo.join(".git/refs/heads/main"), format!("{base_sha}\n")).unwrap();
        let branch_ref = repo.join(".git/refs/heads").join(branch);
        if let Some(parent) = branch_ref.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&branch_ref, format!("{branch_sha}\n")).unwrap();
        if create_worktree_dir {
            std::fs::create_dir_all(repo.join(".swarmhub-worktrees").join(dir)).unwrap();
        }
        repo
    }

    #[test]
    fn chain_review_helper_with_commits_defers_parent_wakeup_until_review_completes_then_delivers_combined() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let sha_base = "1111111111111111111111111111111111111111";
        let sha_commit = "2222222222222222222222222222222222222222";
        let branch = "helper/coder-child1";
        let dir = "coder-child1";
        let repo = setup_chain_repo(&scratch, branch, dir, sha_base, sha_commit, true);

        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Jarvis','jarvis',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                      (1,'parent-key','core','t1',1,'jarvis','task','sent','parent work',1),
                      (2,'child1-key','core','t2',2,'coder-t1','task','sent','implement feature X',2);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review,chain_review_base)
                      VALUES(2,'parent-key','coder','medium','claude','sonnet',0,'main');",
            )
            .unwrap();
            crate::helpers::worktree::remember(
                &db,
                2,
                &crate::helpers::worktree::Plan {
                    repo: repo.clone(),
                    dir: dir.into(),
                    branch: branch.into(),
                },
            )
            .unwrap();
            insert_for_launch(&db, 2, 2, "owner", "Merge branch if review PASS").unwrap();
            // Coding helper finishes cleanly with a summary.
            db.execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                 VALUES('core','child1-key','coder-t1','reply','received','Implemented feature X and added tests.',3)",
                [],
            )
            .unwrap();
        }

        // Step 1: Staging the coding helper queues `helper_review_chains` WITHOUT waking parent bot!
        let set = crate::bots::Settings::default();
        let woke = crate::bots::testing::at(&history, 100, &set, |ctx| {
            stage_with_live(ctx, "core", "[]", None)
        });
        assert!(!woke, "parent bot must NOT be woken before chained review finishes");
        {
            let db = history.db().unwrap();
            let outbox_count: i64 = db
                .query_row("SELECT count(*) FROM bot_outbox WHERE bot='owner'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(outbox_count, 0, "bot_outbox must stay empty while chained review runs");
            let chains = pending_chain_reviews(&db).unwrap();
            assert_eq!(chains.len(), 1);
            assert_eq!(chains[0].source_launch, 2);
            assert_eq!(chains[0].base, "main");
            assert_eq!(chains[0].source_name, "coder");
            assert_eq!(chains[0].source_summary, "Implemented feature X and added tests.");
            assert_eq!(chains[0].instruction, "Merge branch if review PASS");
        }

        // Step 2: Simulate spawned chained review helper completing with a PASS verdict.
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                      (10,'review-key','core','t3',4,'review-2-t1','task','sent','review worktree',4);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review)
                      VALUES(10,'parent-key','review-2','easy','codex','gpt-5',1);",
            )
            .unwrap();
            insert_for_launch(&db, 10, 10, "owner", "Merge branch if review PASS").unwrap();
            assert!(mark_chain_review_running(&db, 2, 10, "review-2").unwrap());
            db.execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                 VALUES('core','review-key','review-2-t1','reply','received','PASS: Clean implementation and solid tests.',5)",
                [],
            )
            .unwrap();
        }

        // Step 3: Staging the review helper delivers ONE combined wakeup with both coding summary,
        // review verdict, saved --after next step, and worktree note!
        let woke = crate::bots::testing::at(&history, 200, &set, |ctx| {
            stage_with_live(ctx, "core", "[]", None)
        });
        assert!(woke);
        let db = history.db().unwrap();
        let texts: Vec<String> = db
            .prepare("SELECT text FROM bot_outbox WHERE bot='owner' ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(texts.len(), 1, "must deliver exactly ONE combined wakeup");
        let combined = &texts[0];
        assert!(
            combined.contains("Implemented feature X and added tests."),
            "{combined}"
        );
        assert!(
            combined.contains("UNVERIFIED") && !combined.contains("PASS: Clean implementation"),
            "{combined}"
        );
        assert!(
            combined.contains("Your saved next step: Merge branch if review PASS"),
            "{combined}"
        );
        assert!(combined.contains(branch), "{combined}");
        let chain_state: String = db
            .query_row(
                "SELECT state FROM helper_review_chains WHERE source_launch=2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chain_state, "completed");
    }

    #[test]
    fn chain_review_skips_review_and_wakes_parent_normally_when_no_commits_or_stopped() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let sha_same = "3333333333333333333333333333333333333333";
        let sha_diff = "4444444444444444444444444444444444444444";

        // Case A: worktree exists, but branch SHA == main SHA (zero commits).
        let repo_no_commits = setup_chain_repo(&scratch, "helper/nocommit-a", "nocommit-a", sha_same, sha_same, true);
        // Case B: helper stopped without finishing cleanly (even if branch has commits).
        let repo_stopped_dir = scratch.path().join("repo2");
        std::fs::create_dir_all(repo_stopped_dir.join(".git/refs/heads/helper")).unwrap();
        std::fs::write(repo_stopped_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(repo_stopped_dir.join(".git/refs/heads/main"), format!("{sha_same}\n")).unwrap();
        std::fs::write(repo_stopped_dir.join(".git/refs/heads/helper/stopped-b"), format!("{sha_diff}\n")).unwrap();
        std::fs::create_dir_all(repo_stopped_dir.join(".swarmhub-worktrees/stopped-b")).unwrap();

        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Jarvis','jarvis',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                      (1,'parent-key','core','t1',1,'jarvis','task','sent','parent work',1),
                      (2,'nocommit-key','core','t2',2,'nocommit-t1','task','sent','investigate',2),
                      (3,'stopped-key','core','t3',3,'stopped-t1','task','sent','wip',3);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review,chain_review_base) VALUES
                      (2,'parent-key','nocommit','easy','claude','sonnet',0,'main'),
                      (3,'parent-key','stopped','easy','claude','sonnet',0,'main');",
            )
            .unwrap();
            crate::helpers::worktree::remember(
                &db,
                2,
                &crate::helpers::worktree::Plan {
                    repo: repo_no_commits,
                    dir: "nocommit-a".into(),
                    branch: "helper/nocommit-a".into(),
                },
            )
            .unwrap();
            crate::helpers::worktree::remember(
                &db,
                3,
                &crate::helpers::worktree::Plan {
                    repo: repo_stopped_dir,
                    dir: "stopped-b".into(),
                    branch: "helper/stopped-b".into(),
                },
            )
            .unwrap();
            insert_for_launch(&db, 2, 2, "owner", "Check findings").unwrap();
            insert_for_launch(&db, 3, 3, "owner", "Inspect partial work").unwrap();
            db.execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                 VALUES('core','nocommit-key','nocommit-t1','reply','received','No code change needed.',4)",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,detail,at_ms)
                 VALUES('core','stopped-key','stopped-t1','reply','received','Partial log output',?1,5)",
                [crate::helpers::STOPPED_SOURCE],
            )
            .unwrap();
        }

        let set = crate::bots::Settings::default();
        let woke = crate::bots::testing::at(&history, 100, &set, |ctx| {
            stage_with_live(ctx, "core", "[]", None)
        });
        assert!(woke);

        let db = history.db().unwrap();
        assert!(pending_chain_reviews(&db).unwrap().is_empty(), "neither case may queue a chained review");
        let texts: Vec<String> = db
            .prepare("SELECT text FROM bot_outbox WHERE bot='owner' ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].contains("No code change needed.") && texts[0].contains("Check findings"), "{}", texts[0]);
        assert!(texts[1].contains("was stopped before it gave a final answer") && texts[1].contains("Inspect partial work"), "{}", texts[1]);
    }

    #[test]
    fn chained_assignment_keeps_its_reply_after_restart() {
        let (scratch, history) = pending_assignment();
        let repo = setup_chain_repo(
            &scratch, "helper/sampler", "sampler", &"1".repeat(40), &"2".repeat(40), true,
        );
        {
            let db = history.db().unwrap();
            crate::helpers::worktree::remember(&db, 2, &crate::helpers::worktree::Plan {
                repo, dir: "sampler".into(), branch: "helper/sampler".into(),
            }).unwrap();
            db.execute_batch(
                "UPDATE helpers SET chain_review_base='main' WHERE launch=2;
                 INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES(3,'core','t2',2,'helper','task','sent','also check docs',3);
                 INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                 VALUES('core','child-key','helper','reply','received','CODE DONE',4);"
            ).unwrap();
        }
        register(&history, "parent-key", "sampler", "verify docs").unwrap();
        super::super::write(&history, |ctx| stage(ctx, "core", "[]")).unwrap();
        assert_eq!(pending_chain_reviews(&history.db().unwrap()).unwrap().len(), 1);
        drop(history);
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        assert!(!has_ready(&history, "core", "[]").unwrap(), "coding reply already consumed");
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
             VALUES('core','child-key','helper','reply','received','DOCS DONE',5);"
        ).unwrap();
        super::super::write(&history, |ctx| stage(ctx, "core", "[]")).unwrap();
        let text: String = history.db().unwrap().query_row(
            "SELECT text FROM bot_outbox WHERE bot='owner'", [], |r| r.get(0),
        ).unwrap();
        assert!(text.contains("verify docs") && text.contains("DOCS DONE"), "{text}");
    }

    fn running_review() -> (tempfile::TempDir, History) {
        let (scratch, history) = pending_assignment();
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,agent,kind,state,text,at_ms)
             VALUES(3,'review-key','core','reviewer','task','pending','review',3);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review)
             VALUES(3,'parent-key','reviewer','easy','code','default',1);
             UPDATE helper_followups SET cancelled=1 WHERE task=2;
             INSERT INTO helper_followups(task,launch,bot,instruction) VALUES(3,3,'owner','verify first');
             INSERT INTO helper_review_chains(source_launch,source_task,bot,base,source_name,
                 source_summary,instruction,state,created_ms,review_launch)
             VALUES(2,2,'owner','main','sampler','DONE','verify first','running',3,3);"
        ).unwrap();
        (scratch, history)
    }

    fn assert_single_review_outcome(history: &History, expected: &str) {
        let db = history.db().unwrap();
        let texts = db.prepare("SELECT text FROM bot_outbox WHERE bot='owner'").unwrap()
            .query_map([], |row| row.get::<_, String>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(texts.len(), 1, "{texts:?}");
        for part in ["DONE", "verify first", expected] {
            assert_eq!(texts[0].matches(part).count(), 1, "{texts:?}");
        }
        assert!(pending_chain_reviews(&db).unwrap().is_empty());
    }

    #[test]
    fn timeout_with_existing_commit_survives_restart_without_relaunch_or_second_wake() {
        let (scratch, history) = pending_assignment();
        let head = "b".repeat(40);
        let repo = setup_chain_repo(
            &scratch,
            "helper/sampler",
            "sampler",
            &"a".repeat(40),
            &head,
            true,
        );
        let plan = crate::helpers::worktree::Plan {
            repo,
            dir: "sampler".into(),
            branch: "helper/sampler".into(),
        };
        let git_dir = plan.repo.join(".git/worktrees/sampler");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(
            plan.path().join(".git"),
            format!("gitdir: {}", git_dir.display()),
        )
        .unwrap();
        std::fs::write(
            git_dir.join("gitdir"),
            plan.path().join(".git").to_str().unwrap(),
        )
        .unwrap();
        std::fs::write(git_dir.join("commondir"), "../..").unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/helper/sampler").unwrap();
        let snapshot = pending(&history).unwrap();
        {
            let db = history.db().unwrap();
            crate::helpers::worktree::remember(&db, 2, &plan).unwrap();
            db.execute(
                "UPDATE helpers SET chain_review_base='main' WHERE launch=2",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,detail,at_ms)
                 VALUES('core','child-key','helper','reply','received','31473 timeout',?1,3)",
                [crate::helpers::STOPPED_SOURCE],
            )
            .unwrap();
        }
        check(&history, "core", &[], snapshot.clone()).unwrap();
        drop(history);
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        crate::history::publish_reply(
            history.file(),
            "child-key",
            "Coder",
            "late final",
            Some("final"),
        )
        .unwrap();
        check(&history, "core", &[], snapshot).unwrap();
        let db = history.db().unwrap();
        let (count, text): (i64, String) = db
            .query_row("SELECT count(*),max(text) FROM bot_outbox", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(count, 1);
        assert!(
            text.contains("31473 timeout") && text.contains(&head),
            "{text}"
        );
        assert_eq!(text.matches("verify first").count(), 1);
        assert!(pending_chain_reviews(&db).unwrap().is_empty());
    }

    #[test]
    fn captured_final_precedes_next_assignment_despite_reverse_insert_order() {
        let (_scratch, history) = pending_assignment();
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,detail,at_ms)
             VALUES('core','child-key','helper','reply','received','partial',?1,3)",
            [crate::helpers::CLOSED_SOURCE],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES('core','t2',2,'helper','task','sent','second',4);
             INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms) VALUES
             ('core','child-key','helper','reply','received','second result',5),
             ('core','child-key','helper','reply','received','later capture',6),
             ('core','child-key','helper','reply','received','first result',7);
             INSERT INTO journal_reply_boundaries VALUES(6,3),(7,3);
             INSERT INTO journal_reply_captures VALUES(6,20),(7,10);",
        )
        .unwrap();
        insert_for_launch(&db, 4, 2, "owner", "verify second").unwrap();
        assert!(first_assignment_reply(&db, "child-key", 7).unwrap());
        assert!(!first_assignment_reply(&db, "child-key", 6).unwrap());
        drop(db);
        check(&history, "core", &[], pending(&history).unwrap()).unwrap();
        let db = history.db().unwrap();
        let texts = db
            .prepare("SELECT text FROM bot_outbox ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].contains("first result") && texts[0].contains("verify first"));
        assert!(texts[1].contains("second result") && texts[1].contains("verify second"));
    }

    /// Every row of `READY_SQL` for the core: the assignment, its reply and whether an earlier reply may cover it.
    fn ready_rows(db: &rusqlite::Connection, ended: &str) -> Vec<(i64, Option<i64>, bool)> {
        db.prepare(READY_SQL)
            .unwrap()
            .query_map(
                params![
                    "core",
                    ended,
                    crate::helpers::STOPPED_SOURCE,
                    crate::helpers::CLOSED_SOURCE,
                    WHITESPACE
                ],
                |row| Ok((row.get(0)?, row.get(5)?, row.get(8)?)),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn several_assignments_find_their_replies_without_reading_every_reply() {
        let (_scratch, history) = pending_assignment();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (3,'core','t2',2,'helper','task','sent','second',3),
                  (4,'core','t2',2,'helper','task','sent','third',4),
                  (5,'core','t2',2,'helper','task','sent','fourth',5);",
        )
        .unwrap();
        for (task, step) in [(3, "verify second"), (4, "verify third"), (5, "verify fourth")] {
            insert_for_launch(&db, task, 2, "owner", step).unwrap();
        }
        // Reply 10 was captured before 9 at the same boundary, so it comes first. Reply 11 has no boundary row.
        db.execute_batch(
            "INSERT INTO journal(id,core_id,reply_for,agent,kind,state,text,at_ms) VALUES
                  (9,'core','child-key','helper','reply','received','second result',9),
                  (10,'core','child-key','helper','reply','received','first result',10),
                  (11,'core','child-key','helper','reply','received','third result',11);
             INSERT INTO journal_reply_boundaries VALUES(9,4),(10,4);
             INSERT INTO journal_reply_captures VALUES(9,20),(10,10);",
        )
        .unwrap();
        // Assignment 2 takes reply 10, 3 the next one, 4 the one after it; 5 has no reply of its own.
        assert_eq!(
            ready_rows(&db, "[5]"),
            [(2, Some(10), false), (3, Some(9), true), (4, Some(11), true), (5, None, true)]
        );

        let steps = db
            .prepare(&format!("EXPLAIN QUERY PLAN {READY_SQL}"))
            .unwrap()
            .query_map(
                params![
                    "core",
                    "[]",
                    crate::helpers::STOPPED_SOURCE,
                    crate::helpers::CLOSED_SOURCE,
                    WHITESPACE
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        // The view names the journal `j`: it is only ever searched, never read from end to end.
        assert!(
            !steps.iter().any(|step| step.contains("MATERIALIZE helper_replies")
                || step == "SCAN j"
                || step.starts_with("SCAN j ")),
            "{steps:#?}"
        );
        assert!(
            steps.iter().any(|step| step.starts_with("SEARCH prev_b USING INTEGER PRIMARY KEY")),
            "{steps:#?}"
        );
    }

    #[test]
    fn provisional_without_terminal_coordinates_stays_with_its_assignment() {
        for missing_launch_coords in [false, true] {
            let (scratch, history) = pending_assignment();
            let db = history.db().unwrap();
            let repo = setup_chain_repo(
                &scratch,
                "helper/sampler",
                "sampler",
                &"1".repeat(40),
                &"2".repeat(40),
                true,
            );
            crate::helpers::worktree::remember(
                &db,
                2,
                &crate::helpers::worktree::Plan {
                    repo,
                    dir: "sampler".into(),
                    branch: "helper/sampler".into(),
                },
            )
            .unwrap();
            db.execute(
                "UPDATE helpers SET chain_review_base='main' WHERE launch=2",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,detail,at_ms)
                 VALUES('core','child-key','helper','reply','received','partial',?1,3)",
                [crate::helpers::CLOSED_SOURCE],
            )
            .unwrap();
            db.execute(
                "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES('core','t2',2,'helper','task','sent','second',4)",
                [],
            )
            .unwrap();
            insert_for_launch(&db, 4, 2, "owner", "verify second").unwrap();
            if missing_launch_coords {
                db.execute(
                    "UPDATE journal SET address=NULL,created_ms=NULL WHERE id=2",
                    [],
                )
                .unwrap();
            }
            drop(db);
            crate::history::publish_reply(
                history.file(),
                "child-key",
                "Coder",
                "second result",
                Some("final"),
            )
            .unwrap();
            let snapshot = pending(&history).unwrap();
            check(&history, "core", &[], snapshot).unwrap();
            let db = history.db().unwrap();
            let texts = db
                .prepare("SELECT text FROM bot_outbox ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(pending_chain_reviews(&db).unwrap().is_empty());
            assert_eq!(texts.len(), 2);
            assert!(texts[0].contains("partial") && texts[0].contains("verify first"));
            assert!(texts[1].contains("second result") && texts[1].contains("verify second"));
        }
    }

    #[test]
    fn late_finals_win_over_salvage_once_across_restart_and_replay() {
        for (case, source) in [
            ("30458", crate::helpers::CLOSED_SOURCE),
            ("30462", crate::helpers::STOPPED_SOURCE),
            ("30632", crate::helpers::CLOSED_SOURCE),
        ] {
            let (scratch, history) = pending_assignment();
            let snapshot = pending(&history).unwrap();
            history.db().unwrap().execute(
                "INSERT INTO journal(core_id,address,created_ms,reply_for,agent,kind,state,text,detail,at_ms)
                 VALUES('core','t2',2,'child-key','helper','reply','received','partial',?1,3)",
                [source],
            ).unwrap();
            assert!(has_ready(&history, "core", "[2]").unwrap());
            drop(history);
            let history = History::open_at(&scratch.path().join("workspace")).unwrap();
            for _ in 0..2 {
                crate::history::publish_reply(
                    history.file(),
                    "child-key",
                    "Coder",
                    case,
                    Some(case),
                )
                .unwrap();
                check(&history, "core", &[], snapshot.clone()).unwrap();
            }
            let db = history.db().unwrap();
            let (count, text): (i64, String) = db
                .query_row("SELECT count(*),max(text) FROM bot_outbox", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(count, 1);
            assert!(text.contains(case) && !text.contains("partial"), "{text}");
            assert_eq!(text.matches("verify first").count(), 1);
        }
    }

    #[test]
    fn cancellation_drops_pending_fallback_and_blocks_late_review_replay() {
        for stop_first in [true, false] {
            let (scratch, history) = running_review();
            let snapshot = pending(&history).unwrap();
            history
                .finish(3, crate::history::State::NotSent, None, None)
                .unwrap();
            if !stop_first {
                check(&history, "core", &[], snapshot.clone()).unwrap();
                assert_single_review_outcome(&history, "skipped");
                let deliverable: bool = history.db().unwrap().query_row(
                    "SELECT EXISTS(SELECT 1 FROM helper_followups WHERE task=2 AND cancelled=0 AND outbox IS NOT NULL)",
                    [], |r| r.get(0),
                ).unwrap();
                assert!(deliverable);
            }
            super::super::write(&history, |ctx| {
                let owner = super::super::one(ctx.db, "owner")?.unwrap();
                rules::stop(ctx, &owner, rules::Why::Person)
            })
            .unwrap();
            drop(history);
            let history = History::open_at(&scratch.path().join("workspace")).unwrap();
            crate::history::publish_reply(
                history.file(),
                "review-key",
                "Reviewer",
                "PASS",
                Some("late"),
            )
            .unwrap();
            check(&history, "core", &[], snapshot).unwrap();
            let db = history.db().unwrap();
            let active: i64 = db
                .query_row(
                    "SELECT count(*) FROM bot_outbox WHERE state!='dropped'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(active, 0);
            assert!(pending_chain_reviews(&db).unwrap().is_empty());
        }
    }

    #[test]
    fn failed_reviewer_is_skipped_once_across_concurrent_and_restarted_sweeps() {
        for state in [crate::history::State::NotSent, crate::history::State::StartNotObserved] {
            let (scratch, history) = running_review();
            let snapshot = pending(&history).unwrap();
            let reason = match state {
                crate::history::State::NotSent => {
                    let failure = core::Failure::Rejected("spawn_failed".into(), "spawn refused".into());
                    crate::record_failure(&history, 3, &failure).unwrap();
                    "spawn refused"
                }
                _ => {
                    history.finish(3, state, None, None).unwrap();
                    "start was not observed"
                }
            };
            // Both sweepers saw the same assignment before the failure was recorded.
            let barrier = std::sync::Barrier::new(2);
            let sweep = |h: &History| {
                assert!(has_ready(h, "core", "[]").unwrap());
                barrier.wait();
                super::super::write(h, |ctx| stage_with_live(ctx, "core", "[]", None)).unwrap()
            };
            std::thread::scope(|scope| {
                let concurrent = scope.spawn(|| sweep(&history));
                assert_ne!(sweep(&history), concurrent.join().unwrap());
            });
            check(&history, "core", &[], snapshot).unwrap();
            drop(history);
            let history = History::open_at(&scratch.path().join("workspace")).unwrap();
            super::super::write(&history, |ctx| stage(ctx, "core", "[3]")).unwrap();
            assert!(pending(&history).unwrap().is_empty());
            assert_single_review_outcome(&history, reason);
            let skipped: bool = history.db().unwrap().query_row(
                "SELECT state='skipped' FROM helper_review_chains WHERE source_launch=2", [], |r| r.get(0),
            ).unwrap();
            assert!(skipped);
        }
    }

    #[test]
    fn lost_review_ack_keeps_claim_and_delivers_late_verdict_once() {
        let (_scratch, history) = running_review();
        crate::record_failure(&history, 3, &core::Failure::Uncertain).unwrap();
        let live = [serde_json::from_value(serde_json::json!({
            "address": "t3", "state": "live", "created_ms": 3,
            "labels": {"swarmhub.launch": "review-key"},
        })).unwrap()];
        for _ in 0..2 {
            check(&history, "core", &live, pending(&history).unwrap()).unwrap();
            assert!(!super::super::write(&history, |ctx| {
                fallback_chain_review_wakeup(ctx, 2, Some(3), "stale failure")
            }).unwrap());
            assert!(pending_chain_reviews(&history.db().unwrap()).unwrap().is_empty());
            assert_eq!(pending(&history).unwrap(), vec![(3, Some("review-key".into()))]);
        }
        history.db().unwrap().execute_batch(
            "INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
             VALUES('core','review-key','reviewer','reply','received','VERDICT',4);"
        ).unwrap();
        super::super::write(&history, |ctx| stage(ctx, "core", "[]")).unwrap();
        super::super::write(&history, |ctx| stage(ctx, "core", "[3]")).unwrap();
        assert_single_review_outcome(&history, "UNVERIFIED");
    }

    #[test]
    fn stale_failure_cannot_replace_a_staged_or_cancelled_review() {
        for staged in [false, true] {
            let (_scratch, history) = running_review();
            if staged {
                super::super::write(&history, |ctx| stage(ctx, "core", "[3]")).unwrap();
                // Simulate an older writer leaving the chain running after staging.
                history.db().unwrap().execute("UPDATE helper_review_chains SET state='running'", []).unwrap();
            } else {
                history.db().unwrap().execute("UPDATE helper_followups SET cancelled=1 WHERE task=3", []).unwrap();
            }
            history.finish(3, crate::history::State::NotSent, None, None).unwrap();
            assert!(!super::super::write(&history, |ctx| {
                fallback_chain_review_wakeup(ctx, 2, Some(3), "late failure")
            }).unwrap());
            let count: i64 = history.db().unwrap().query_row(
                "SELECT count(*) FROM bot_outbox", [], |r| r.get(0),
            ).unwrap();
            assert_eq!(count, i64::from(staged));
        }
    }

    #[test]
    fn stale_spawn_failure_cannot_skip_a_running_review() {
        let (_scratch, history) = running_review();
        let woke = super::super::write(&history, |ctx| {
            fallback_chain_review_wakeup(ctx, 2, None, "stale sweep")
        }).unwrap();
        assert!(!woke);
        let state: String = history.db().unwrap().query_row(
            "SELECT state FROM helper_review_chains WHERE source_launch=2", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(state, "running");
        assert_eq!(pending(&history).unwrap().len(), 1);
        // Only a definitive failure of this specific launch can retire its saved step.
        history.db().unwrap().execute("UPDATE journal SET state='not_sent' WHERE id=3", []).unwrap();
        let fallback = |review| super::super::write(&history, |ctx| {
            fallback_chain_review_wakeup(ctx, 2, Some(review), "spawn failed")
        }).unwrap();
        assert!(!fallback(4));
        assert!(fallback(3));
        assert!(!fallback(3));
        assert!(pending(&history).unwrap().is_empty());
        super::super::write(&history, |ctx| stage(ctx, "core", "[3]")).unwrap();
        let count: i64 = history.db().unwrap().query_row(
            "SELECT count(*) FROM bot_outbox WHERE bot='owner'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn chain_review_spawn_failure_falls_back_to_waking_parent_with_coding_summary() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        db.execute_batch(
            "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Jarvis','jarvis',1,1);
             INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                  (1,'parent-key','core','t1',1,'jarvis','task','sent','parent work',1),
                  (2,'child-key','core','t2',2,'coder-t1','task','sent','code task',2);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review,chain_review_base)
                  VALUES(2,'parent-key','coder','medium','claude','sonnet',0,'main');
             INSERT INTO helper_review_chains(source_launch,source_task,bot,base,source_name,source_summary,instruction,state,created_ms)
                  VALUES(2,2,'owner','main','coder','Done coding!','Merge when ready','pending',10);
             INSERT INTO helper_followups(task,launch,bot,instruction,cancelled)
                 VALUES(2,2,'owner','Merge when ready',1);",
        )
        .unwrap();
        drop(db);

        let set = crate::bots::Settings::default();
        let woke = crate::bots::testing::at(&history, 50, &set, |ctx| {
            fallback_chain_review_wakeup(ctx, 2, None, "no alternate AI provider available")
        });
        assert!(woke);

        let db = history.db().unwrap();
        let state: String = db
            .query_row("SELECT state FROM helper_review_chains WHERE source_launch=2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "skipped");
        let text: String = db
            .query_row("SELECT text FROM bot_outbox WHERE bot='owner'", [], |r| r.get(0))
            .unwrap();
        assert!(text.contains("Done coding!"), "{text}");
        assert!(text.contains("Merge when ready"), "{text}");
        assert!(text.contains("no alternate AI provider available"), "{text}");
    }
}
