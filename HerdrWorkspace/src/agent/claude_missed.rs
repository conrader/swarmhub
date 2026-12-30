//! Replies of earlier Claude turns that the Stop hook could not save, read back from Claude's own transcript.
//!
//! The hook has 30 seconds. When the journal stayed locked that long, the finished reply was lost and the
//! person's message looked unanswered for good. The next turn's hook finds it here.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use rusqlite::{TransactionBehavior, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::history;

type Error = Box<dyn std::error::Error>;

const READ_LIMIT: u64 = 32 * 1024 * 1024;
/// An older message is left alone: a very late answer would look like a new one.
const WINDOW_MS: i64 = 2 * 60 * 60 * 1_000;
const TAG: &str = "[SwarmHub message #";

/// Names one reply of one prompt, so saving it again changes nothing.
pub(super) fn event_key(session: Option<&str>, prompt: Option<&str>, text: &str) -> Option<String> {
    let session = session.map(str::trim).filter(|s| !s.is_empty())?;
    let prompt = prompt.map(str::trim).filter(|s| !s.is_empty())?;
    Some(format!("claude:{session}:{prompt}:{:x}", Sha256::digest(text)))
}

fn recover_turn_on_tx(
    tx: rusqlite::Transaction<'_>,
    journal: &Path,
    key: &str,
    tasks: &[i64],
    task: i64,
    msg_id: &str,
    text: &str,
) -> Result<bool, Error> {
    // The turn's own hook or spool drain may have finished meanwhile (or saved the exact reply under a Stop event_key).
    let live_open = unanswered(&tx, key)?;
    if !tasks.iter().all(|t| live_open.contains(t)) {
        return Ok(false);
    }
    let clean = history::clean_reply_text(text);
    let duplicate_text: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM journal WHERE reply_for=?1 AND kind='reply' AND id>?2 AND trim(text)=trim(?3))",
        params![key, task, clean],
        |row| row.get(0),
    )?;
    if duplicate_text {
        return Ok(false);
    }
    let event = if msg_id.is_empty() {
        format!("claude-recovered:{task}")
    } else {
        format!("claude-recovered:{msg_id}:{task}")
    };
    let (stored, evidence) =
        history::publish_recovered_hook_reply_on(&tx, key, "Claude Code", text, &event, task, None)?;
    history::commit_hook_reply(tx, journal, key, evidence)?;
    Ok(stored)
}

/// Saves the finished reply of each earlier turn whose message from the person still has none.
pub(super) fn recover(journal: &Path, key: &str, transcript: &Path) -> Result<usize, Error> {
    let open = unanswered(&history::connection(journal)?, key)?;
    if open.is_empty() {
        return Ok(0);
    }
    let mut saved = 0;
    for (tasks, msg_id, text) in finished_turns(&read_tail(transcript)?) {
        if text.len() > super::MAX_TEXT {
            continue;
        }
        // Only recover when ALL tasks in the batched prompt are still unanswered (avoid re-publishing
        // for an earlier tag in the same batch after the rightmost tag was already answered).
        if !tasks.iter().all(|task| open.contains(task)) {
            continue;
        }
        let Some(&task) = tasks.last() else { continue };
        let mut db = history::connection(journal)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if recover_turn_on_tx(tx, journal, key, &tasks, task, &msg_id, &text)? {
            saved += 1;
        }
    }
    if saved > 0 {
        crate::live_reply::notify_reply(journal, key);
        crate::bots::desk::kick();
    }
    Ok(saved)
}

/// Same as [`recover`], but persists through the daemon's serialized `History` writer.
pub(super) fn recover_on_history(
    history: &history::History,
    key: &str,
    transcript: &Path,
) -> Result<usize, Error> {
    let open = {
        let reader = history.reader()?;
        unanswered(&reader, key)?
    };
    if open.is_empty() {
        return Ok(0);
    }
    let turns = finished_turns(&read_tail(transcript)?);
    let mut saved = 0;
    for (tasks, msg_id, text) in turns {
        if text.len() > super::MAX_TEXT {
            continue;
        }
        if !tasks.iter().all(|task| open.contains(task)) {
            continue;
        }
        let Some(&task) = tasks.last() else { continue };
        let stored = {
            let mut db = history
                .db()
                .map_err(|_| io::Error::other("workspace journal writer unavailable"))?;
            // `tx` borrows `&mut *db`, so the mutex guard stays held across `commit_hook_reply`
            // and is explicitly dropped right after commit before any notification or next turn.
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let res = recover_turn_on_tx(tx, history.file(), key, &tasks, task, &msg_id, &text);
            drop(db);
            res?
        };
        if stored {
            saved += 1;
        }
    }
    if saved > 0 {
        crate::live_reply::notify_reply(history.file(), key);
        crate::bots::desk::kick();
    }
    Ok(saved)
}

/// The person's recent messages in this session that no reply answers, without a turn that still runs.
fn unanswered(db: &rusqlite::Connection, key: &str) -> rusqlite::Result<Vec<i64>> {
    db.prepare(
        "SELECT t.id FROM journal l JOIN journal t
           ON t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms
         WHERE l.launch_key=?1 AND t.kind='task' AND t.task_origin='user' AND t.state!='not_sent' AND t.at_ms>?2
           AND NOT EXISTS (SELECT 1 FROM session_active_task a WHERE a.launch_key=?1 AND a.task_id=t.id)
           AND NOT EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=t.id)
           AND NOT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=t.id)
           AND NOT EXISTS (SELECT 1 FROM journal WHERE answers_task=t.id)
         ORDER BY t.id",
    )?
    .query_map(params![key, history::now() - WINDOW_MS], |row| row.get(0))?
    .collect()
}

fn read_tail(path: &Path) -> Result<Vec<Value>, Error> {
    let mut file = fs::File::open(path)?;
    let from = file.metadata()?.len().saturating_sub(READ_LIMIT);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(READ_LIMIT).read_to_end(&mut bytes)?;
    // A line cut at the start is no JSON and drops out here.
    Ok(bytes.split(|b| *b == b'\n').filter_map(|line| serde_json::from_slice(line).ok()).collect())
}

/// Each completed turn that has a later prompt after it: the messages it was given, assistant message id, and final reply.
/// The newest turn is left out, because its own hook saves it.
fn finished_turns(records: &[Value]) -> Vec<(Vec<i64>, String, String)> {
    let mut turns = Vec::new();
    let mut tasks: Vec<i64> = Vec::new();
    // The last assistant message: Claude writes its blocks as separate records with one id.
    let mut reply: Option<(String, String, bool)> = None;
    for record in records.iter().filter(|record| record["isSidechain"] != true) {
        match record["type"].as_str() {
            Some("user") if record["isMeta"] != true => {
                let Some(prompt) = prompt_text(&record["message"]["content"]) else {
                    // A tool result: the assistant text before it was not the end of the turn.
                    reply = None;
                    continue;
                };
                if let Some((msg_id, text, true)) = reply.take()
                    && !tasks.is_empty()
                    && !text.trim().is_empty()
                {
                    turns.push((std::mem::take(&mut tasks), msg_id, text));
                }
                tasks = message_ids(&prompt);
            }
            Some("assistant") => {
                let message = &record["message"];
                let id = message["id"].as_str().unwrap_or_default();
                if reply.as_ref().is_none_or(|(known, ..)| known != id) {
                    reply = Some((id.to_owned(), String::new(), false));
                }
                let Some((_, text, ended)) = reply.as_mut() else { continue };
                *ended = message["stop_reason"] == "end_turn";
                for block in message["content"].as_array().into_iter().flatten() {
                    if let Some(part) = block["text"].as_str().filter(|_| block["type"] == "text") {
                        text.push_str(part);
                    }
                }
            }
            _ => {}
        }
    }
    turns
}

fn prompt_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_owned());
    }
    let blocks = content.as_array()?;
    // Tool-result records can also carry text blocks (e.g. system reminders); never treat them as a new user prompt.
    if blocks.iter().any(|block| block["type"] == "tool_result") {
        return None;
    }
    let texts: Vec<&str> = blocks
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

fn message_ids(prompt: &str) -> Vec<i64> {
    prompt.lines()
        .filter_map(|line| line.trim().strip_prefix(TAG)?.strip_suffix(']')?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prompt(task: i64) -> Value {
        json!({"type":"user","isSidechain":false,"message":{"role":"user",
            "content":format!("\n<pasted_content id=\"a\">\n{TAG}{task}]\nWhat now?\n</pasted_content>")}})
    }

    fn reply(id: &str, text: &str, stop: &str) -> Value {
        json!({"type":"assistant","isSidechain":false,"message":{"id":id,"stop_reason":stop,
            "content":[{"type":"text","text":text}]}})
    }

    fn fixture() -> (tempfile::TempDir, history::History, String, i64, i64) {
        let tmp = tempfile::tempdir().unwrap();
        let db = history::History::open_at(&tmp.path().join("db")).unwrap();
        let (launch, key) = db
            .start_launch("core", "bot", "Start", None, r#"{"harness":"Claude Code"}"#, "")
            .unwrap()
            .unwrap();
        let terminal: crate::core::Terminal = serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
        db.finish(launch, history::State::Sent, None, Some(&terminal)).unwrap();
        let send = |text: &str| {
            let (task, _) = db.start_task("core", &terminal, text, None, false, &[]).unwrap();
            db.finish(task, history::State::Sent, None, None).unwrap();
            db.db().unwrap().execute("UPDATE journal SET task_origin='user' WHERE id=?", [task]).unwrap();
            task
        };
        let (first, second) = (send("One"), send("Two"));
        db.db().unwrap().execute("DELETE FROM session_active_task", []).unwrap();
        (tmp, db, key, first, second)
    }

    #[test]
    fn only_completed_turns_with_a_later_prompt_count() {
        let tool = json!({"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}});
        let records = [
            prompt(1), reply("a", "Looking.", "tool_use"), tool, reply("b", "Done ", "end_turn"), reply("b", "now.", "end_turn"),
            prompt(2), reply("c", "Cut off", "tool_use"),
            prompt(3), reply("d", "Still the newest turn", "end_turn"),
        ];
        assert_eq!(finished_turns(&records), [(vec![1], "b".to_owned(), "Done now.".to_owned())]);
    }

    #[test]
    fn a_reply_the_hook_lost_is_saved_once_for_its_own_message() {
        let (tmp, db, key, first, second) = fixture();
        let file = tmp.path().join("session.jsonl");
        let lines = [prompt(first), reply("a", "The lost answer.", "end_turn"), prompt(second), reply("b", "Later.", "end_turn")];
        fs::write(&file, lines.iter().map(|line| format!("{line}\n")).collect::<String>()).unwrap();
        assert_eq!(recover(db.file(), &key, &file).unwrap(), 1);
        assert_eq!(recover(db.file(), &key, &file).unwrap(), 0);
        let conn = db.db().unwrap();
        let saved: (String, i64, i64) = conn.query_row(
            "SELECT j.text,l.task_id,r.task FROM journal j JOIN journal_reply_links l ON l.reply_id=j.id
             JOIN task_reply_receipts r ON r.reply=j.id WHERE j.kind='reply'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(saved, ("The lost answer.".to_owned(), first, first));
        assert_eq!(unanswered(&conn, &key).unwrap(), [second]);
    }

    #[test]
    fn a_busy_journal_is_tried_again_and_the_reply_is_stored_once() {
        let (_tmp, db, key, ..) = fixture();
        let event = event_key(Some("s"), Some("p"), "Answer").unwrap();
        let mut blocker =
            history::connect(db.file(), std::time::Duration::from_millis(50)).unwrap();
        let writer = blocker
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let (file, launch, retried) = (db.file().to_path_buf(), key.clone(), event.clone());
        let hook = std::thread::spawn(move || {
            super::super::publish_with_retry(
                &file,
                &launch,
                "Claude Code",
                "Answer",
                Some(&retried),
                std::time::Duration::from_secs(8),
            )
            .is_ok_and(|saved| saved)
        });
        std::thread::sleep(std::time::Duration::from_millis(250));
        writer.commit().unwrap();
        drop(blocker);
        assert!(hook.join().unwrap());
        assert!(
            super::super::publish_with_retry(
                db.file(),
                &key,
                "Claude Code",
                "Answer",
                Some(&event),
                std::time::Duration::ZERO
            )
            .is_ok()
        );
        let count: i64 = db
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM journal WHERE kind='reply'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn recover_on_history_deduplicates_reply_to_tagged_text_against_cleaned_saved_reply() {
        let (tmp, db, key, first, second) = fixture();
        // Insert an unlinked reply with already-cleaned text after `first` so `first` stays
        // in `unanswered()` and recovery must rely on `clean_reply_text` duplicate matching.
        {
            let conn = db.db().unwrap();
            conn.execute(
                "INSERT INTO journal(reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms, event_key)
                 SELECT launch_key, core_id, address, created_ms, agent, 'reply', 'received', 'Status is green.', 'Claude Code', ?2, 'claude:direct:1'
                 FROM journal WHERE launch_key = ?1",
                params![key, history::now()],
            )
            .unwrap();
        }

        let dup_file = tmp.path().join("tagged-dup.jsonl");
        let dup_lines = [
            prompt(first),
            reply("m1", &format!("[reply-to:{first}] Status is green."), "end_turn"),
            prompt(second),
            reply("m2", "Next turn.", "end_turn"),
        ];
        fs::write(
            &dup_file,
            dup_lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        assert_eq!(recover_on_history(&db, &key, &dup_file).unwrap(), 0);
        let count_after_dup: i64 = db
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count_after_dup, 1);

        // A genuinely different tagged reply for `first` is NOT skipped and is saved cleanly.
        let fresh_file = tmp.path().join("tagged-fresh.jsonl");
        let fresh_lines = [
            prompt(first),
            reply("m3", &format!("[reply-to:{first}] Updated status."), "end_turn"),
            prompt(second),
            reply("m4", "Next turn.", "end_turn"),
        ];
        fs::write(
            &fresh_file,
            fresh_lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        assert_eq!(recover_on_history(&db, &key, &fresh_file).unwrap(), 1);
        let saved: Vec<String> = db
            .db()
            .unwrap()
            .prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
            .unwrap()
            .query_map([&key], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            saved,
            vec!["Status is green.".to_owned(), "Updated status.".to_owned()]
        );
    }
}
