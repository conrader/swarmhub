//! Messages a person sends while a bot works. A reply is linked only to the task it answers, so a
//! steer that is not linked never entered a turn pair. Each one gets its own episode (keyed by its
//! journal id, dated when it was sent) unless a stored turn already holds its whole text.

use super::{DEFAULT_MAX_BOT_STORAGE_BYTES, ingest, is_feature_enabled, is_pilot_bot, search};
use crate::bots::{self, Bot, Who};
use rusqlite::{Connection, OptionalExtension, params};

struct Steer {
    text: String,
    at_ms: i64,
    launch_key: Option<String>,
    bot: Bot,
}

fn load(db: &Connection, id: i64) -> rusqlite::Result<Option<Steer>> {
    let row = db.query_row(
        "SELECT s.agent, s.text, s.at_ms,
                (SELECT l.launch_key FROM journal l
                  WHERE l.core_id=s.core_id AND l.address=s.address AND l.created_ms=s.created_ms
                    AND l.launch_key IS NOT NULL ORDER BY l.id DESC LIMIT 1)
           FROM journal s
          WHERE s.id=?1 AND s.kind='task' AND s.detail='steer' AND s.state!='not_sent'
            AND (s.task_origin IS NULL OR s.task_origin='user')",
        [id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get::<_, Option<String>>(3)?)),
    ).optional()?;
    let Some((agent, raw, at_ms, launch_key)) = row else { return Ok(None) };
    let owner = match launch_key.as_deref() {
        Some(key) => bots::of_launch(db, key)?,
        None => Who::Nobody,
    };
    let bot = match owner {
        Who::Bot(bot) => Some(*bot),
        Who::Helper => None,
        Who::Nobody => bots::of_agent(db, &agent)?,
    };
    let text = ingest::steer_text(&raw);
    Ok(bot.filter(|_| !text.is_empty()).map(|bot| Steer { text, at_ms, launch_key, bot }))
}

/// Whether a stored turn that answered this steer holds its full text.
fn covered(db: &Connection, id: i64, text: &str) -> rusqlite::Result<bool> {
    let said = ingest::sanitize_text(text).text;
    let mut stmt = db.prepare_cached(
        "SELECT e.body FROM bot_episodes e
          WHERE e.archived_ms IS NULL AND e.source_journal_id IN (
                SELECT reply_id FROM journal_reply_links WHERE task_id=?1)
         UNION ALL
         SELECT e.body FROM bot_episodes e
          WHERE e.archived_ms IS NULL AND e.source_task_id=?1 AND e.source_journal_id IN (
                SELECT r.id FROM journal s JOIN journal r
                    ON r.core_id=s.core_id AND r.address=s.address AND r.created_ms=s.created_ms
                 WHERE s.id=?1 AND r.kind='reply' AND r.id>s.id)",
    )?;
    let mut rows = stmt.query([id])?;
    while let Some(row) = rows.next()? {
        if row.get_ref(0)?.as_str()?.contains(&said) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_own_episode(db: &Connection, id: i64) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM bot_episodes WHERE source_journal_id=?1)", [id], |r| r.get(0))
}

pub(super) fn owner(db: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    Ok(load(db, id)?.map(|steer| steer.bot.id))
}

/// The steer's owner when it is not stored yet.
pub(super) fn missing(db: &Connection, id: i64) -> rusqlite::Result<Option<Bot>> {
    if has_own_episode(db, id)? {
        return Ok(None);
    }
    let Some(steer) = load(db, id)? else { return Ok(None) };
    Ok((!covered(db, id, &steer.text)?).then_some(steer.bot))
}

pub(super) fn store(db: &Connection, id: i64, max_bot_bytes: usize) -> rusqlite::Result<Option<i64>> {
    if has_own_episode(db, id)? {
        return Ok(None);
    }
    let Some(steer) = load(db, id)?.filter(|steer| is_pilot_bot(&steer.bot)) else { return Ok(None) };
    if covered(db, id, &steer.text)? {
        return Ok(None);
    }
    ingest::insert_steer(db, &steer.bot.id, id, steer.at_ms, steer.launch_key.as_deref(), &steer.text, max_bot_bytes)
}

/// Follows a steer's delivery state: stored once it may have reached the bot, taken out again when
/// it turns out it did not (it is then sent as an ordinary task, which is stored with its reply).
pub(crate) fn sync(db: &Connection, id: i64, state: &str) -> rusqlite::Result<()> {
    if !is_feature_enabled() {
        return Ok(());
    }
    if state == "not_sent" {
        remove(db, id)
    } else {
        store(db, id, DEFAULT_MAX_BOT_STORAGE_BYTES).map(|_| ())
    }
}

fn remove(db: &Connection, id: i64) -> rusqlite::Result<()> {
    let gone: Option<(i64, String)> = db.query_row(
        "DELETE FROM bot_episodes WHERE source_journal_id=?1 AND source_task_id=?1 RETURNING id, bot_id",
        [id], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    if let Some((episode, bot)) = gone {
        search::update_bot_cache(&bot, &[episode], &[]);
    }
    Ok(())
}

/// After a turn is stored: a steer whose full text is in it does not stay a second time.
pub(super) fn drop_covered(db: &Connection, bot_id: &str, reply_id: i64) -> rusqlite::Result<()> {
    let own: Vec<i64> = db.prepare_cached(
        "SELECT s.source_journal_id FROM bot_episodes s
          WHERE s.bot_id=?1 AND s.source_task_id=s.source_journal_id AND s.source_journal_id IN (
                SELECT task_id FROM journal_reply_links WHERE reply_id=?2
                UNION SELECT source_task_id FROM bot_episodes WHERE source_journal_id=?2)",
    )?.query_map(params![bot_id, reply_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for id in own {
        if let Some(steer) = load(db, id)? && covered(db, id, &steer.text)? {
            remove(db, id)?;
        }
    }
    Ok(())
}
