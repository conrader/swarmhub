//! `memory repair`: stores the person's messages of recent days that are in no turn (steers, and those
//! that got no reply) and takes SwarmHub's launch notes out of stored episodes, reading what was said
//! from the journal again. A short message stored alone gets the words it answers. The server's embedder then
//! gives every changed episode its vectors again, the one of the person's own words included.
//!
//! Work goes in small batches. Every row is compared with what it should be, so a stopped run
//! continues where it was and a finished one changes nothing. The original rows and vectors are
//! kept in a separate file first; `--undo` puts them back.

use super::{DEFAULT_MAX_BOT_STORAGE_BYTES, ingest, is_pilot_bot, steers};
use super::search;
use crate::{bots, history::{self, History}, project_notes::chunker};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path, time::{Duration, Instant}};

pub(super) struct Options {
    pub(super) days: i64,
    pub(super) dry_run: bool,
    pub(super) batch: usize,
    pub(super) pause: Duration,
    /// Wait for the server's embedder while more episodes than this are queued.
    pub(super) max_pending: i64,
    pub(super) patience: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            days: super::DEFAULT_BACKFILL_DAYS, dry_run: false, batch: 5,
            pause: Duration::from_millis(250), max_pending: 60, patience: Duration::from_secs(20 * 60),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub(super) struct Counts {
    pub(super) steers_checked: usize,
    pub(super) steers_stored: usize,
    /// Ordinary messages without a stored reply, such as an approval the bot acted on.
    pub(super) unanswered_stored: usize,
    pub(super) episodes_checked: usize,
    pub(super) with_launch_notes: usize,
    pub(super) cleaned: usize,
    /// Nothing but launch notes was stored; the row is archived.
    pub(super) emptied: usize,
    pub(super) still_with_launch_notes: usize,
    /// Short messages that now say what they answer.
    pub(super) context_added: usize,
    /// Episodes that held a key or passcode the gate of today takes out.
    pub(super) secrets_hidden: usize,
    pub(super) chunks_to_embed: usize,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct Report {
    pub(super) dry_run: bool,
    pub(super) days: i64,
    pub(super) bots: BTreeMap<String, Counts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stopped: Option<&'static str>,
}

const BUSY: &str = "The workspace stayed busy with other work. Run the same command again later.";

/// The connection already waits for its turn (`history::queued_writer`); this tries a few turns. `None`: every
/// one was refused.
fn patiently<T>(pause: Duration, mut work: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<Option<T>> {
    for _ in 0..4 {
        match work() {
            Err(error) if history::is_busy_or_locked(&error) => std::thread::sleep(pause),
            done => return done.map(Some),
        }
    }
    Ok(None)
}

pub(super) fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

pub(super) fn open_backup(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    let mut file = std::fs::OpenOptions::new();
    file.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    file.open(path)?;
    let backup = Connection::open(path)?;
    backup.execute_batch(
        "CREATE TABLE IF NOT EXISTS episodes(id INTEGER PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL,
           body_hash TEXT NOT NULL, embed_state TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS chunks(episode_id INTEGER, bot_id TEXT, chunk_index INTEGER, byte_start INTEGER,
           byte_end INTEGER, input_hash TEXT, model TEXT, dim INTEGER, vector BLOB, PRIMARY KEY(episode_id, chunk_index));
         CREATE TABLE IF NOT EXISTS steers(journal_id INTEGER PRIMARY KEY);",
    )?;
    Ok(backup)
}

struct Episode {
    id: i64,
    kind: String,
    source: Option<i64>,
    title: String,
    body: String,
    /// One message of the person and not a turn.
    own: bool,
}

/// Title and body as they should be stored, or `None` when nothing was said.
fn wanted(db: &Connection, ep: &Episode) -> rusqlite::Result<Option<(String, String)>> {
    if ep.kind == "rotation_summary" {
        let body = ingest::clip_chars(&ingest::clean_launch(&ep.body), ingest::MAX_ROTATION_CHARS);
        return Ok((!body.is_empty()).then(|| (ep.title.clone(), body)));
    }
    type Source = (String, Option<String>, String, Option<String>, Option<i64>, String);
    let source: Option<Source> = match ep.source {
        Some(id) => db.query_row(
            "SELECT kind, reply_for, core_id, address, created_ms, text FROM journal WHERE id=?1", [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        ).optional()?,
        None => None,
    };
    if let (Some(id), Some((kind, reply_for, core, address, created, text))) = (ep.source, &source) {
        if kind == "task" {
            let text = ingest::steer_text(text);
            return if text.is_empty() { Ok(None) } else { steers::episode(db, id, &text).map(Some) };
        }
        if let Some(pair) = ingest::pair_text(db, id, reply_for.as_deref(), core, address.as_deref(), *created, text)? {
            return Ok(Some((pair.title, pair.body)));
        }
    }
    // The journal no longer says it: clean what is stored.
    let (request, reply) = match ep.body.strip_prefix("Reply:\n") {
        Some(reply) => ("", reply),
        None => ep.body.split_once("\n\nReply:\n").unwrap_or((&ep.body, "")),
    };
    let request = ingest::clean_launch(request.strip_prefix("Request:\n").unwrap_or(request));
    let reply = ingest::clean_launch(reply);
    let title = ingest::extract_title(&request, &reply);
    Ok(match (request.is_empty(), reply.is_empty()) {
        (true, true) => None,
        (true, false) => Some((title, format!("Reply:\n{reply}"))),
        (false, true) => Some((title, format!("Request:\n{request}"))),
        (false, false) => Some((title, format!("Request:\n{request}\n\nReply:\n{reply}"))),
    })
}

fn noted(title: &str, body: &str) -> bool {
    ingest::has_launch_notes(title) || ingest::has_launch_notes(body)
}

fn keep_original(db: &Connection, backup: &mut Connection, ids: &[i64]) -> rusqlite::Result<()> {
    let tx = backup.transaction()?;
    for id in ids {
        let row: (String, String, String, String, String) = db.query_row(
            "SELECT kind, title, body, body_hash, embed_state FROM bot_episodes WHERE id=?1", [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
        // A secret does not go into a second file, and neither do vectors made from it.
        let (title, body) = gated(&row.1, &row.2);
        let secret = title != row.1 || body != row.2 || body == ingest::REDACTED;
        let (title, body, hash, state) = if secret {
            let hash = ingest::episode_body_hash(&row.0, &title, &body);
            let state = state_of(&body).to_owned();
            (title, body, hash, state)
        } else {
            (row.1, row.2, row.3, row.4)
        };
        // The first copy is the original; a later run must not replace it.
        if tx.execute("INSERT OR IGNORE INTO episodes VALUES(?1,?2,?3,?4,?5)", params![id, title, body, hash, state])? == 0 || secret {
            continue;
        }
        let mut chunks = db.prepare_cached(
            "SELECT episode_id,bot_id,chunk_index,byte_start,byte_end,input_hash,model,dim,vector
               FROM bot_episode_chunks WHERE episode_id=?1")?;
        let mut rows = chunks.query([id])?;
        while let Some(r) = rows.next()? {
            tx.execute("INSERT OR IGNORE INTO chunks VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![
                r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, i64>(7)?,
                r.get::<_, Vec<u8>>(8)?])?;
        }
    }
    tx.commit()
}

/// The full-text table has no update trigger for text, so its row is written again here.
fn write_text(db: &Connection, id: i64, title: &str, body: &str, hash: &str, state: &str) -> rusqlite::Result<bool> {
    if db.execute(
        "UPDATE bot_episodes SET title=?2, body=?3, body_hash=?4, embed_state=?5, archived_ms=NULL WHERE id=?1",
        params![id, title, body, hash, state],
    )? == 0 {
        return Ok(false);
    }
    db.execute("DELETE FROM bot_episode_chunks WHERE episode_id=?1", [id])?;
    db.execute("DELETE FROM bot_episodes_fts WHERE rowid=?1", [id])?;
    db.execute(
        "INSERT INTO bot_episodes_fts(rowid,bot_id,title,body)
         SELECT id, bot_id, replace(replace(title,'ł','l'),'Ł','l'), replace(replace(body,'ł','l'),'Ł','l')
           FROM bot_episodes WHERE id=?1 AND embed_state!='skipped_secret'",
        [id],
    )?;
    Ok(true)
}

fn pending(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row("SELECT count(*) FROM bot_episodes WHERE embed_state='pending' AND archived_ms IS NULL", [], |r| r.get(0))
}

/// The server embeds; this only keeps its queue short. `false`: the queue stopped moving.
fn wait_for_embedder(db: &Connection, opts: &Options) -> rusqlite::Result<bool> {
    let mut left = pending(db)?;
    if left <= opts.max_pending {
        return Ok(true);
    }
    let mut moved = Instant::now();
    while left > opts.max_pending / 2 {
        if moved.elapsed() > opts.patience {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_secs(5).min(opts.patience));
        let now = pending(db)?;
        if now < left {
            moved = Instant::now();
        }
        left = now;
    }
    Ok(true)
}

/// An episode and its new kind, title and body. `None`: nothing was said in it.
type Change = (i64, Option<(String, String, String)>);

fn state_of(body: &str) -> &'static str {
    if body == ingest::REDACTED { "skipped_secret" } else { "pending" }
}

/// Title and body as the gate leaves them; nothing of either when it could not cut the secret out.
fn gated(title: &str, body: &str) -> (String, String) {
    let (title, body) = ingest::sanitize_episode(title, body);
    if title.fail_closed || body.fail_closed {
        (ingest::REDACTED.to_owned(), ingest::REDACTED.to_owned())
    } else {
        (title.text, body.text)
    }
}

/// Takes secrets out of episodes that an earlier version stored, before the server backfills or embeds anything.
/// Runs at every start: the gate can learn a new kind of secret with any version. The row stays, so no backfill reads
/// the message from the journal again.
pub(super) fn hide_stored_secrets(history: &History) -> Result<usize, String> {
    each_stored(history, |title, body, _| ingest::holds_secret(title, body), hide_in_row)
}

/// Takes SwarmHub's own notes out of episodes that an earlier version stored, at every start for the same reason. What
/// was said is read from the journal again, which keeps the original; an episode with nothing else in it is archived.
/// The changed ones get new vectors from the embedder.
pub(super) fn clean_stored_notes(history: &History) -> Result<usize, String> {
    each_stored(history, |title, body, archived| !archived && noted(title, body), clean_row)
}

/// Looks at every stored episode (title, body, whether it is archived) and changes those that `wants` picks. Reads
/// beside requests and takes the writer for one row at a time. Returns how many were changed.
fn each_stored(
    history: &History, wants: impl Fn(&str, &str, bool) -> bool, change: impl Fn(&mut Connection, i64) -> rusqlite::Result<bool>,
) -> Result<usize, String> {
    const STEP: i64 = 100;
    let (mut after, mut changed) = (0i64, 0);
    loop {
        let (last, found) = history.read_snapshot(|db| {
            let mut rows = db.prepare_cached(
                "SELECT id, title, body, archived_ms IS NOT NULL FROM bot_episodes
                  WHERE id>?1 AND embed_state!='skipped_secret' ORDER BY id LIMIT ?2",
            )?;
            let mut rows = rows.query([after, STEP])?;
            let (mut last, mut found) = (None, Vec::new());
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                last = Some(id);
                if wants(row.get_ref(1)?.as_str()?, row.get_ref(2)?.as_str()?, row.get(3)?) {
                    found.push(id);
                }
            }
            Ok((last, found))
        }).map_err(|e| e.to_string())?;
        let Some(last) = last else { return Ok(changed) };
        after = last;
        for id in found {
            let mut db = history.db().map_err(|_| "database unavailable".to_owned())?;
            changed += usize::from(change(&mut db, id).map_err(|e| e.to_string())?);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn hide_in_row(db: &mut Connection, id: i64) -> rusqlite::Result<bool> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // Read again: the row may have changed or gone since it was looked at.
    let row: Option<(String, String, String, String, bool)> = tx.query_row(
        "SELECT bot_id, kind, title, body, archived_ms IS NOT NULL FROM bot_episodes WHERE id=?1 AND embed_state!='skipped_secret'",
        [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    ).optional()?;
    let Some((bot, kind, old_title, old_body, archived)) = row else { return Ok(false) };
    let (title, body) = gated(&old_title, &old_body);
    if title == old_title && body == old_body {
        return Ok(false);
    }
    let hash = ingest::episode_body_hash(&kind, &title, &body);
    if archived {
        // It has no text index row and no vectors, and it stays archived.
        tx.execute("UPDATE bot_episodes SET title=?2, body=?3, body_hash=?4 WHERE id=?1", params![id, title, body, hash])?;
    } else {
        write_text(&tx, id, &title, &body, &hash, state_of(&body))?;
    }
    tx.commit()?;
    search::update_bot_cache(&bot, &[id], &[]);
    Ok(true)
}

/// Writes one episode without SwarmHub's notes.
fn clean_row(db: &mut Connection, id: i64) -> rusqlite::Result<bool> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // Read again: the row may have changed or gone since it was looked at.
    let row: Option<(String, Episode)> = tx.query_row(
        "SELECT bot_id, id, kind, source_journal_id, title, body, source_task_id IS NOT NULL AND source_task_id IS source_journal_id
           FROM bot_episodes WHERE id=?1 AND archived_ms IS NULL AND embed_state!='skipped_secret'",
        [id], |r| Ok((r.get(0)?, Episode {
            id: r.get(1)?, kind: r.get(2)?, source: r.get(3)?, title: r.get(4)?, body: r.get(5)?, own: r.get(6)?,
        })),
    ).optional()?;
    let Some((bot, ep)) = row.filter(|(_, ep)| noted(&ep.title, &ep.body)) else { return Ok(false) };
    let text = wanted(&tx, &ep)?.map(|(title, body)| gated(&title, &body));
    if text.as_ref().is_some_and(|(title, body)| *title == ep.title && *body == ep.body) {
        return Ok(false);
    }
    write_change(&tx, &(id, text.map(|(title, body)| (ep.kind, title, body))), history::now())?;
    tx.commit()?;
    search::update_bot_cache(&bot, &[id], &[]);
    Ok(true)
}

/// One short transaction for a few rows.
fn apply(db: &mut Connection, changes: &[Change], now_ms: i64) -> rusqlite::Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for change in changes {
        write_change(&tx, change, now_ms)?;
    }
    tx.commit()
}

fn write_change(db: &Connection, (id, change): &Change, now_ms: i64) -> rusqlite::Result<()> {
    if let Some((kind, title, body)) = change {
        return write_text(db, *id, title, body, &ingest::episode_body_hash(kind, title, body), state_of(body)).map(|_| ());
    }
    // If an emptied episode also carried a secret, scrub title/body/hash before archiving.
    let row: Option<(String, String, String)> = db.query_row(
        "SELECT kind, title, body FROM bot_episodes WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    if let Some((kind, old_title, old_body)) = row
        && ingest::holds_secret(&old_title, &old_body)
    {
        let (title, body) = gated(&old_title, &old_body);
        let hash = ingest::episode_body_hash(&kind, &title, &body);
        db.execute(
            "UPDATE bot_episodes SET archived_ms=?2, title=?3, body=?4, body_hash=?5, embed_state=?6 WHERE id=?1",
            params![id, now_ms, title, body, hash, state_of(&body)],
        )?;
    } else {
        db.execute("UPDATE bot_episodes SET archived_ms=?2 WHERE id=?1", params![id, now_ms])?;
    }
    // Left here, its vectors count as searchable. The backup of `memory repair` holds them.
    db.execute("DELETE FROM bot_episode_chunks WHERE episode_id=?1", [id]).map(|_| ())
}

pub(super) fn run(
    db: &mut Connection, mut backup: Option<&mut Connection>, now_ms: i64, opts: &Options,
) -> Result<Report, Box<dyn std::error::Error>> {
    let mut report = Report { dry_run: opts.dry_run, days: opts.days, ..Report::default() };
    let pilots: Vec<_> = bots::all(db)?.into_iter().filter(is_pilot_bot).collect();
    for bot in &pilots {
        report.bots.insert(bot.name.clone(), Counts::default());
    }

    // An unfinished delivery is left to the server.
    let cutoff = now_ms.saturating_sub(opts.days.saturating_mul(86_400_000));
    let sent: Vec<i64> = db.prepare(
        "SELECT id FROM journal WHERE kind='task' AND detail='steer' AND at_ms>=?1
            AND state!='not_sent' AND (state!='pending' OR at_ms<?2) ORDER BY id",
    )?.query_map([cutoff, now_ms - 600_000], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let unanswered = steers::unanswered(db, now_ms, opts.days)?;
    let missed: Vec<(i64, bool)> = sent.iter().map(|&id| (id, true)).chain(unanswered.into_iter().map(|id| (id, false))).collect();
    for part in missed.chunks(opts.batch.max(1)) {
        let mut changed = false;
        for &(id, steer) in part {
            let Some(bot) = steers::missing(db, id)? else { continue };
            let Some(counts) = report.bots.get_mut(&bot.name).filter(|_| is_pilot_bot(&bot)) else { continue };
            if let Some(backup) = backup.as_deref_mut().filter(|_| !opts.dry_run) {
                backup.execute("INSERT OR IGNORE INTO steers VALUES(?1)", [id])?;
                let stored = patiently(opts.pause, || steers::store(db, id, DEFAULT_MAX_BOT_STORAGE_BYTES));
                if !matches!(stored, Ok(Some(Some(_)))) {
                    // Not stored by this command, so an undo must not remove what the server stores later.
                    backup.execute("DELETE FROM steers WHERE journal_id=?1", [id])?;
                    if stored?.is_none() {
                        report.stopped = Some(BUSY);
                        return Ok(report);
                    }
                    continue;
                }
                changed = true;
            }
            if steer {
                counts.steers_stored += 1;
            } else {
                counts.unanswered_stored += 1;
            }
        }
        if changed {
            std::thread::sleep(opts.pause);
        }
    }
    for bot in &pilots {
        let counts = report.bots.get_mut(&bot.name).expect("pilot");
        for &id in &sent {
            counts.steers_checked += usize::from(steers::owner(db, id)?.is_some_and(|owner| owner == bot.id));
        }
    }

    for bot in &pilots {
        let mut after = 0i64;
        loop {
            let part: Vec<Episode> = db.prepare_cached(
                "SELECT id, kind, source_journal_id, title, body, source_task_id IS NOT NULL AND source_task_id IS source_journal_id
                   FROM bot_episodes
                  WHERE bot_id=?1 AND id>?2 AND archived_ms IS NULL AND embed_state!='skipped_secret'
                  ORDER BY id LIMIT ?3",
            )?.query_map(params![bot.id, after, opts.batch.max(1) as i64], |r| Ok(Episode {
                id: r.get(0)?, kind: r.get(1)?, source: r.get(2)?, title: r.get(3)?, body: r.get(4)?, own: r.get(5)?,
            }))?.collect::<rusqlite::Result<_>>()?;
            let Some(last) = part.last() else { break };
            after = last.id;
            let mut changes: Vec<Change> = Vec::new();
            let mut batch_with_notes = 0usize;
            let mut batch_still = 0usize;
            let mut batch_emptied = 0usize;
            let mut batch_cleaned = 0usize;
            let mut batch_context_added = 0usize;
            let mut batch_chunks_to_embed = 0usize;
            let mut batch_secrets = 0usize;
            for ep in &part {
                let has_notes = noted(&ep.title, &ep.body);
                let lacks_context = ep.own && steers::lacks_context(&ep.body);
                let has_secret = ingest::holds_secret(&ep.title, &ep.body);
                if !has_notes && !lacks_context && !has_secret {
                    continue;
                }
                batch_with_notes += usize::from(has_notes);
                batch_secrets += usize::from(has_secret);
                let text = if has_notes || lacks_context { wanted(db, ep)? } else { Some((ep.title.clone(), ep.body.clone())) };
                // A secret goes even where the journal has nothing better to say.
                let Some((title, body)) = text.or_else(|| (has_secret && !has_notes).then(|| (ep.title.clone(), ep.body.clone()))) else {
                    if has_notes {
                        batch_emptied += 1;
                        changes.push((ep.id, None));
                    }
                    continue;
                };
                let (title, body) = gated(&title, &body);
                if title == ep.title && body == ep.body {
                    batch_still += usize::from(has_notes);
                    continue;
                }
                batch_still += usize::from(noted(&title, &body));
                if has_notes {
                    batch_cleaned += 1;
                } else if lacks_context && !steers::lacks_context(&body) {
                    batch_context_added += 1;
                }
                batch_chunks_to_embed += chunker::chunk_body(&body).len();
                changes.push((ep.id, Some((ep.kind.clone(), title, body))));
            }
            if let Some(backup) = backup.as_deref_mut().filter(|_| !opts.dry_run && !changes.is_empty()) {
                keep_original(db, backup, &changes.iter().map(|(id, _)| *id).collect::<Vec<_>>())?;
                if patiently(opts.pause, || apply(db, &changes, now_ms))?.is_none() {
                    report.stopped = Some(BUSY);
                    return Ok(report);
                }
            }
            let counts = report.bots.get_mut(&bot.name).expect("pilot");
            counts.episodes_checked += part.len();
            counts.with_launch_notes += batch_with_notes;
            counts.still_with_launch_notes += batch_still;
            counts.emptied += batch_emptied;
            counts.cleaned += batch_cleaned;
            counts.context_added += batch_context_added;
            counts.secrets_hidden += batch_secrets;
            counts.chunks_to_embed += batch_chunks_to_embed;
            if opts.dry_run || changes.is_empty() {
                continue;
            }
            std::thread::sleep(opts.pause);
            if !wait_for_embedder(db, opts)? {
                report.stopped = Some("The embedder is not working through its queue. Run the same command again later.");
                return Ok(report);
            }
        }
    }
    Ok(report)
}

/// Puts back every changed row with its vectors and removes the messages this command stored.
pub(super) fn undo(db: &mut Connection, backup: &Connection, opts: &Options) -> rusqlite::Result<(usize, usize)> {
    let ids: Vec<i64> = backup.prepare("SELECT id FROM episodes ORDER BY id")?
        .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let (mut restored, mut removed) = (0, 0);
    for part in ids.chunks(opts.batch.max(1)) {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for id in part {
            let row: (String, String, String, String) = backup.query_row(
                "SELECT title, body, body_hash, embed_state FROM episodes WHERE id=?1", [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            let Some(kind): Option<String> = tx.query_row(
                "SELECT kind FROM bot_episodes WHERE id=?1", [id], |r| r.get(0),
            ).optional()? else {
                continue;
            };
            // A backup of an earlier version can hold a secret in full. An undo must not bring it back.
            let (title, body) = gated(&row.0, &row.1);
            let secret = title != row.0 || body != row.1 || body == ingest::REDACTED;
            let hash = if secret { ingest::episode_body_hash(&kind, &title, &body) } else { row.2.clone() };
            let state = if secret { state_of(&body) } else { row.3.as_str() };
            if !write_text(&tx, *id, &title, &body, &hash, state)? {
                continue;
            }
            restored += 1;
            if secret {
                continue;
            }
            let mut chunks = backup.prepare_cached("SELECT * FROM chunks WHERE episode_id=?1")?;
            let mut rows = chunks.query([id])?;
            while let Some(r) = rows.next()? {
                tx.execute(
                    "INSERT INTO bot_episode_chunks(episode_id,bot_id,chunk_index,byte_start,byte_end,input_hash,model,dim,vector)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, i64>(7)?,
                        r.get::<_, Vec<u8>>(8)?])?;
            }
        }
        tx.commit()?;
        std::thread::sleep(opts.pause);
    }
    let stored: Vec<i64> = backup.prepare("SELECT journal_id FROM steers")?
        .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for id in stored {
        // Without a journal id of its own when a session digest has it.
        removed += db.execute(
            "DELETE FROM bot_episodes WHERE source_task_id=?1 AND kind='turn_pair' AND (source_journal_id=?1 OR source_journal_id IS NULL)",
            [id],
        )?;
    }
    Ok((restored, removed))
}
