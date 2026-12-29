//! Messages of a person that are in no stored turn. A reply is linked only to the task it answers, so
//! a message sent while the bot works (a steer) never entered a turn pair, and neither did one whose
//! reply never came or was too short to keep, such as an approval the bot simply acted on. Each one
//! gets its own episode (keyed by its journal id, dated when it was sent) unless a stored turn already
//! holds it.
//!
//! "Yes, buy it" says nothing alone, and neither does "use the ones from the scenes". Every short message is
//! stored with what the bot said before it.

use super::{DEFAULT_MAX_BOT_STORAGE_BYTES, ingest, is_feature_enabled, is_pilot_bot, ranking::{self, Voice}, search, secrets};
use crate::bots::{self, Bot, Who};
use rusqlite::{Connection, OptionalExtension, params};

/// A longer message explains itself.
const SHORT_CHARS: usize = 240;
/// A message without a known context must say at least this much to be worth an episode of its own.
const MIN_ALONE_CHARS: usize = 12;
/// What the bot said longer ago than this is not what a message answers.
const CONTEXT_MAX_AGE_MS: i64 = 24 * 60 * 60_000;
/// How long an ordinary message waits for its reply before it is stored alone. A reply that comes
/// later takes its place (`drop_covered`).
pub(super) const REPLY_WAIT_MS: i64 = 30 * 60_000;
/// A steer whose delivery is still open after this long gets no answer about it any more.
const DELIVERY_WAIT_MS: i64 = 10 * 60_000;
/// So much of an ordinary message proves that a turn holds it: turns clip long requests.
const PROOF_CHARS: usize = 200;
pub(super) const CONTEXT_LEAD: &str = "\n\nAnswering:\n";

struct Message {
    text: String,
    at_ms: i64,
    launch_key: Option<String>,
    bot: Bot,
    steer: bool,
}

fn load(db: &Connection, id: i64) -> rusqlite::Result<Option<Message>> {
    // An ordinary message must be known to have reached the bot. Whether a steer did is often never
    // confirmed.
    let row = db.query_row(
        "SELECT s.agent, s.text, s.at_ms,
                (SELECT l.launch_key FROM journal l
                  WHERE l.core_id=s.core_id AND l.address=s.address AND l.created_ms=s.created_ms
                    AND l.launch_key IS NOT NULL ORDER BY l.id DESC LIMIT 1),
                s.detail IS 'steer'
           FROM journal s
          WHERE s.id=?1 AND s.kind='task' AND (
                (s.detail IS 'steer' AND s.state!='not_sent' AND (s.task_origin IS NULL OR s.task_origin='user'))
             OR (s.detail IS NOT 'steer' AND s.state='sent' AND s.task_origin='user'))",
        [id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get::<_, Option<String>>(3)?, r.get(4)?)),
    ).optional()?;
    let Some((agent, raw, at_ms, launch_key, steer)) = row else { return Ok(None) };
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
    Ok(bot.filter(|_| !text.is_empty()).map(|bot| Message { text, at_ms, launch_key, bot, steer }))
}

/// Whether a stored turn that answered this message holds it: a steer with its full text, an ordinary
/// message as the turn's own request or with its beginning.
fn covered(db: &Connection, id: i64, message: &Message) -> rusqlite::Result<bool> {
    let mut said = secrets::comparable(&ingest::sanitize_text(&message.text).text);
    if !message.steer && let Some((end, _)) = said.char_indices().nth(PROOF_CHARS) {
        said.truncate(end);
    }
    let mut stmt = db.prepare_cached(
        "SELECT e.body, e.source_task_id FROM bot_episodes e
          WHERE e.archived_ms IS NULL AND e.source_journal_id IN (
                SELECT reply_id FROM journal_reply_links WHERE task_id=?1)
         UNION ALL
         SELECT e.body, e.source_task_id FROM bot_episodes e
          WHERE e.archived_ms IS NULL AND e.source_task_id=?1 AND e.source_journal_id IN (
                SELECT r.id FROM journal s JOIN journal r
                    ON r.core_id=s.core_id AND r.address=s.address AND r.created_ms=s.created_ms
                 WHERE s.id=?1 AND r.kind='reply' AND r.id>s.id)",
    )?;
    let mut rows = stmt.query([id])?;
    while let Some(row) = rows.next()? {
        let request = !message.steer && row.get::<_, Option<i64>>(1)? == Some(id);
        if request || secrets::comparable(row.get_ref(0)?.as_str()?).contains(said.trim_end()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a message answers, cut to what an episode keeps of it.
fn answered(db: &Connection, id: i64, short: bool) -> rusqlite::Result<Option<String>> {
    Ok(answered_in_full(db, id, short)?.map(|said| ingest::context_text(&said)).filter(|said| !said.is_empty()))
}

/// What a message answers: the words the person quoted, or for a short one what the bot last said. As the journal has
/// it: whoever sends it on must put it through the secret gate first.
pub(super) fn answered_in_full(db: &Connection, id: i64, short: bool) -> rusqlite::Result<Option<String>> {
    let row: Option<(String, i64, Option<String>)> = db.query_row(
        "SELECT agent, at_ms, nullif(reply_excerpt,'') FROM journal WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let Some((agent, at_ms, quoted)) = row else { return Ok(None) };
    let mut said = quoted;
    if said.is_none() && short {
        // By agent and not by session: an approval often opens a new session, hours after the question.
        // The first condition on `kind` is the one of the index `journal_conversation_by_agent`.
        let mut stmt = db.prepare_cached(
            "SELECT text, detail FROM journal
              WHERE agent=?1 AND id<?2 AND kind IN ('task','reply') AND kind='reply' AND state='received' AND at_ms>=?3
              ORDER BY id DESC LIMIT 8",
        )?;
        let mut rows = stmt.query(params![agent, id, at_ms - CONTEXT_MAX_AGE_MS])?;
        while let Some(row) = rows.next()? {
            if !ingest::is_synthetic_reply(row.get::<_, Option<String>>(1)?.as_deref()) {
                said = Some(row.get(0)?);
                break;
            }
        }
    }
    Ok(said)
}

/// Title and body of the episode of one message whose cleaned text is `text`.
pub(super) fn episode(db: &Connection, id: i64, text: &str) -> rusqlite::Result<(String, String)> {
    let mut body = format!("Request:\n{text}");
    if let Some(context) = answered(db, id, is_short(text))? {
        body.push_str(CONTEXT_LEAD);
        body.push_str(&context);
    }
    Ok((ingest::extract_title(text, ""), body))
}

/// Whether a message is too short to name its subject. The words in it do not matter: an instruction needs
/// no "yes" or "no" to depend on what was said before.
fn is_short(text: &str) -> bool {
    !text.is_empty() && text.chars().count() <= SHORT_CHARS
}

/// What a stored message answers; empty when it does not say.
pub(super) fn context(body: &str) -> &str {
    body.split_once(CONTEXT_LEAD).map_or("", |(_, context)| context).trim()
}

/// What the person said in a stored episode, without the reply and without what it answers.
pub(super) fn said(body: &str) -> &str {
    if body.starts_with("Reply:") {
        return "";
    }
    let said = body.strip_prefix("Request:\n").unwrap_or(body);
    let said = said.split_once("\nReply:").map_or(said, |(said, _)| said);
    said.split_once(CONTEXT_LEAD).map_or(said, |(said, _)| said).trim()
}

/// Whether a stored message is a short one that should say what it answers, and does not.
pub(super) fn lacks_context(body: &str) -> bool {
    !body.contains(CONTEXT_LEAD) && is_short(said(body))
}

/// The person's own words in an episode that holds more than them: a reply, or what they answer. They get a
/// vector of their own, because two sentences do not show in the vector of a long reply. `None`: not from
/// the person, too short to mean anything alone, or the episode is nothing but these words.
pub(super) fn own_words(voice: Voice, body: &str) -> Option<&str> {
    let said = said(body);
    let all = body.strip_prefix("Request:\n").unwrap_or(body).trim();
    (voice.is_person() && said != all && said.chars().count() >= MIN_ALONE_CHARS).then_some(said)
}

fn has_own_episode(db: &Connection, id: i64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_episodes WHERE source_journal_id=?1 AND source_task_id=?1)", [id], |r| r.get(0),
    )
}

/// The digest of a session is stored under the journal id of the message that opened it.
fn has_digest(db: &Connection, id: i64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_episodes WHERE source_journal_id=?1 AND kind='rotation_summary')", [id], |r| r.get(0),
    )
}

/// The digest takes the journal id, and the message stays without one. The session is over, so no
/// reply can replace the message any more.
pub(super) fn make_room_for_digest(db: &Connection, id: i64) -> rusqlite::Result<()> {
    db.execute("UPDATE bot_episodes SET source_journal_id=NULL WHERE source_journal_id=?1 AND source_task_id=?1", [id])
        .map(|_| ())
}

pub(super) fn owner(db: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    Ok(load(db, id)?.map(|message| message.bot.id))
}

/// The message and its episode when it is not stored yet and should be.
fn unstored(db: &Connection, id: i64) -> rusqlite::Result<Option<(Message, String, String)>> {
    if has_own_episode(db, id)? {
        return Ok(None);
    }
    let Some(message) = load(db, id)? else { return Ok(None) };
    if covered(db, id, &message)? {
        return Ok(None);
    }
    let (title, body) = episode(db, id, &message.text)?;
    // "thanks", or "ok" to nothing we know of. A steer is kept whatever it says.
    let says_enough = message.text.chars().count() >= MIN_ALONE_CHARS
        || (body.contains(CONTEXT_LEAD) && ranking::is_decision(&message.text));
    if !message.steer && (!says_enough || ingest::is_stored_text(db, &message.bot.id, &title, &body)?)
    {
        return Ok(None);
    }
    Ok(Some((message, title, body)))
}

/// The owner of a message that is not stored yet.
pub(super) fn missing(db: &Connection, id: i64) -> rusqlite::Result<Option<Bot>> {
    Ok(unstored(db, id)?.map(|(message, ..)| message.bot))
}

/// Stores a message that is in no turn. Pilot bots only.
pub(super) fn store(db: &Connection, id: i64, max_bot_bytes: usize) -> rusqlite::Result<Option<i64>> {
    let Some((message, title, body)) = unstored(db, id)?.filter(|(message, ..)| is_pilot_bot(&message.bot)) else {
        return Ok(None);
    };
    let source = (!has_digest(db, id)?).then_some(id);
    ingest::insert_message(db, &message.bot.id, source, id, message.at_ms, message.launch_key.as_deref(), &title, &body,
        max_bot_bytes, !message.steer)
}

/// Ordinary messages to pilot bots from the last `days` that waited long enough for a reply and are in
/// no stored turn.
pub(super) fn unanswered(db: &Connection, now_ms: i64, days: i64) -> rusqlite::Result<Vec<i64>> {
    let mut found = Vec::new();
    for bot in bots::all(db)?.iter().filter(|bot| is_pilot_bot(bot)) {
        let sent: Vec<i64> = db.prepare_cached(UNANSWERED_SQL)?
            .query_map(params![bot.agent_name, now_ms.saturating_sub(days.saturating_mul(86_400_000)), now_ms - REPLY_WAIT_MS],
                |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        for id in sent {
            if missing(db, id)?.is_some() {
                found.push(id);
            }
        }
    }
    Ok(found)
}

/// Steers to pilot bots from the last `days` that are in no episode. The server learns of most deliveries as they
/// happen (`sync`); this finds those whose state changed another way, such as at a restart.
pub(super) fn missed(db: &Connection, now_ms: i64, days: i64) -> rusqlite::Result<Vec<i64>> {
    let mut found = Vec::new();
    for bot in bots::all(db)?.iter().filter(|bot| is_pilot_bot(bot)) {
        let sent: Vec<i64> = db.prepare_cached(STEERS_SQL)?
            .query_map(params![bot.agent_name, now_ms.saturating_sub(days.saturating_mul(86_400_000)), now_ms - DELIVERY_WAIT_MS],
                |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        for id in sent {
            if missing(db, id)?.is_some() {
                found.push(id);
            }
        }
    }
    Ok(found)
}

/// Whether a steer reached the bot is often never confirmed, so every state but `not_sent` counts. Served by the
/// index `journal_steers_by_agent` (`super::INDEXES`).
pub(super) const STEERS_SQL: &str = "SELECT id FROM journal
  WHERE agent=?1 AND kind='task' AND detail='steer' AND at_ms>=?2
    AND state!='not_sent' AND (state!='pending' OR at_ms<?3)
  ORDER BY at_ms";

/// Served by the index `todo_person_activity`: the journal holds every bot's tasks and replies.
pub(super) const UNANSWERED_SQL: &str = "SELECT id FROM journal
  WHERE agent=?1 AND task_origin='user' AND state='sent' AND at_ms>=?2 AND at_ms<?3
    AND kind='task' AND detail IS NOT 'steer'
  ORDER BY at_ms";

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

/// After a turn is stored: a message that is in it does not stay a second time.
pub(super) fn drop_covered(db: &Connection, bot_id: &str, reply_id: i64) -> rusqlite::Result<()> {
    let own: Vec<i64> = db.prepare_cached(
        "SELECT s.source_journal_id FROM bot_episodes s
          WHERE s.bot_id=?1 AND s.source_task_id=s.source_journal_id AND s.source_journal_id IN (
                SELECT task_id FROM journal_reply_links WHERE reply_id=?2
                UNION SELECT source_task_id FROM bot_episodes WHERE source_journal_id=?2)",
    )?.query_map(params![bot_id, reply_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for id in own {
        if let Some(message) = load(db, id)? && covered(db, id, &message)? {
            remove(db, id)?;
        }
    }
    Ok(())
}
