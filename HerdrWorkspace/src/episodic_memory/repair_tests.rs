//! Steers, launch notes and the repair command.
use super::tests::{insert_bot, insert_launch, insert_reply, temp_history};
use super::*;
use rusqlite::params;
use std::time::Duration;

const T0: i64 = 1_798_000_000_000;
const RULES: &str = "[Standing Rules — follow on every turn]";

fn setup() -> (tempfile::TempDir, History) {
    let (dir, history) = temp_history();
    let db = history.db().unwrap();
    insert_bot(&db, "bot-leon", "Leon", "leon-1");
    insert_bot(&db, "bot-other", "Other", "other-1");
    drop(db);
    (dir, history)
}

fn steer(db: &Connection, address: &str, agent: &str, text: &str, state: &str, at_ms: i64) -> i64 {
    db.execute(
        "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,detail,at_ms)
         VALUES('c',?1,1,?2,'task',?3,?4,'steer',?5)",
        params![address, agent, state, text, at_ms],
    ).unwrap();
    db.last_insert_rowid()
}

fn episodes(db: &Connection) -> Vec<(i64, Option<i64>, i64, String, String)> {
    db.prepare("SELECT id, source_journal_id, created_ms, body, embed_state FROM bot_episodes WHERE archived_ms IS NULL ORDER BY id")
        .unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap()
        .collect::<rusqlite::Result<_>>().unwrap()
}

fn options(dry_run: bool) -> repair::Options {
    repair::Options { dry_run, batch: 1, pause: Duration::ZERO, max_pending: 1000, ..Default::default() }
}

fn found(db: &Connection, word: &str) -> i64 {
    db.query_row("SELECT count(*) FROM bot_episodes_fts WHERE bot_episodes_fts MATCH ?1", [word], |r| r.get(0)).unwrap()
}

#[test]
fn every_steer_is_stored_once_with_its_own_time() {
    let (_dir, history) = setup();
    let db = history.db().unwrap();
    let task = insert_launch(&db, "k1", "c", "a", 1, "leon-1", "Prepare the weekly plan.", T0);
    let first = steer(&db, "a", "leon-1", "Always answer in the group.", "sent", T0 + 10);
    let again = steer(&db, "a", "leon-1", "Always answer in the group.", "unconfirmed", T0 + 20);
    let secret = steer(&db, "a", "leon-1", concat!("Use ", "gh", "p_", "0123456789abcdefghijABCDEFGHIJ012345", " today"), "sent", T0 + 30);
    let other = steer(&db, "b", "other-1", "Not a pilot bot.", "sent", T0 + 40);
    for id in [first, again, secret, other, first] {
        task_delivered(&db, id, Some("steer"), "sent");
    }
    let rows = episodes(&db);
    assert_eq!(rows.iter().map(|r| (r.1.unwrap(), r.2)).collect::<Vec<_>>(),
        [(first, T0 + 10), (again, T0 + 20), (secret, T0 + 30)]);
    assert_eq!(rows[0].3, "Request:\nAlways answer in the group.");
    assert!(!rows[2].3.contains("ghp_0123"));

    // The reply is linked to the task alone: the steers keep their own episodes.
    let reply = insert_reply(&db, "k1", "c", "a", 1, "leon-1", "The weekly plan is ready for review.", T0 + 50, Some(task));
    ingest::ingest_journal_reply_by_id(&db, reply).unwrap();
    assert_eq!(episodes(&db).len(), 4);

    // A reply that answers a steer holds its text: the steer is not kept twice.
    let answered = steer(&db, "a", "leon-1", "What is the total for March?", "sent", T0 + 60);
    task_delivered(&db, answered, Some("steer"), "sent");
    assert_eq!(episodes(&db).len(), 5);
    let reply = insert_reply(&db, "k1", "c", "a", 1, "leon-1", "The total for March is twelve orders.", T0 + 70, Some(answered));
    ingest::ingest_journal_reply_by_id(&db, reply).unwrap();
    let rows = episodes(&db);
    assert_eq!(rows.len(), 5);
    assert!(rows[4].1 == Some(reply) && rows[4].3.contains("total for March?"));

    // Not delivered after all: it goes out again as an ordinary task.
    let failed = steer(&db, "a", "leon-1", "Try this one.", "unconfirmed", T0 + 80);
    task_delivered(&db, failed, Some("steer"), "unconfirmed");
    task_delivered(&db, failed, Some("steer"), "not_sent");
    assert_eq!(episodes(&db).len(), 5);
}

#[test]
fn launch_notes_and_wrappers_are_not_stored() {
    let rules = format!("{RULES}\n### Rule (r)\n{}\n[/Standing Rules]\n\n", "Never do this.\n\n".repeat(200));
    let playbook = "[Matched Playbook: deploy | verified 2026-01-01]\n[STALE PLAYBOOK — last verified never; verify paths/accounts before running]\nStep one\n\nStep two\n[/Matched Playbook]\n\n";
    let todos = "\n\nOpen persistent Todos (use `todo_list` for the queue):\n- #1 something";
    let clean = |raw: &str| {
        let text = ingest::distill_task_text(raw);
        assert!(!ingest::has_launch_notes(&text), "{text}");
        assert_eq!(ingest::distill_task_text(&text), text, "cleaning twice changes nothing");
        text
    };
    assert_eq!(clean(&format!("{rules}{playbook}Call the hotel.{todos}")), "Call the hotel.");
    let envelope = format!("{}{}{todos}", crate::profiles::LAUNCH_MESSAGE_PREFIX,
        json!({"standing": "x", "current_task": format!("{rules}Book the \"blue\" room.")}));
    assert_eq!(clean(&envelope), "Book the \"blue\" room.");
    let said = clean(&format!(
        "Messages from other bots (no reply needed):\n\n[Message from the bot Ann, passed on by SwarmHub] tell #7\nStock is low.\n\
         (For your information: Ann expects no answer, so do not write back to it. x) No reply needed.\n\n---\n\n\
         SwarmHub notices (no reply needed):\n\n[From SwarmHub] A notice.\n\n---\n\nYour task:\n\n{rules}Order more paper.{todos}"));
    assert_eq!(said, "Order more paper.\n\nAnn (tell #7):\nStock is low.");
    assert_eq!(clean("[Answer from the bot Ann, passed on by SwarmHub] to your ask #8\nYes, on Monday.\n(This is Ann's answer to what you asked it. The person did not write it. Go on.)"),
        "Ann (answer to your ask #8):\nYes, on Monday.");
    // A rule block that was never closed is something the person wrote.
    assert_eq!(clean(&format!("{RULES}\nWhy do I see this line?")), "Why do I see this line?");
}

#[test]
fn repair_cleans_old_rows_backfills_steers_continues_and_can_be_undone() {
    let (dir, history) = setup();
    let mut db = history.db().unwrap();
    let mut wrong = Vec::new();
    for n in 0..3 {
        let raw = format!("{RULES}\nobsolete {}\n[/Standing Rules]\n\nQuestion number {n} about the garden.", "word ".repeat(500));
        let (key, address) = (format!("k{n}"), format!("a{n}"));
        let task = insert_launch(&db, &key, "c", &address, 1, "leon-1", &raw, T0 + n);
        let reply = insert_reply(&db, &key, "c", &address, 1, "leon-1", "The garden answer has enough words.", T0 + 100 + n, Some(task));
        // As the earlier version stored it: clipped inside the rules, the question lost.
        let body = format!("Request:\n{}\n\nReply:\nThe garden answer has enough words {n}.", ingest::clip_chars(&raw, 1600));
        let id = ingest::insert_episode(&db, "bot-leon", "turn_pair", Some(reply), Some(task), Some("user"), T0 + 100 + n,
            Some(&key), RULES, &body, 1 << 20).unwrap().unwrap();
        db.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
        db.execute("INSERT INTO bot_episode_chunks VALUES(?1,'bot-leon',0,0,9,'h','m',2,x'00010203')", [id]).unwrap();
        wrong.push(id);
    }
    steer(&db, "a1", "leon-1", "Water the roses first.", "sent", T0 + 200);
    steer(&db, "a1", "leon-1", "Too old.", "sent", T0 - 20 * 86_400_000);
    steer(&db, "a1", "leon-1", "Never left.", "not_sent", T0 + 201);
    let before = episodes(&db);
    let now = T0 + 86_400_000;

    let plan = repair::run(&mut db, None, now, &options(true)).unwrap();
    let counts = plan.bots["Leon"].clone();
    assert_eq!((counts.steers_checked, counts.steers_stored, counts.with_launch_notes, counts.cleaned, counts.still_with_launch_notes), (1, 1, 3, 3, 0));
    assert_eq!(plan.bots.len(), 1, "pilot bots only");
    assert_eq!(episodes(&db), before, "a dry run writes nothing");

    // Stopped after the first row: the queue is over its limit and nothing embeds.
    let path = dir.path().join("backup.sqlite3");
    let mut backup = repair::open_backup(&path).unwrap();
    let stop = repair::Options { max_pending: 1, patience: Duration::ZERO, ..options(false) };
    let part = repair::run(&mut db, Some(&mut backup), now, &stop).unwrap();
    assert!(part.stopped.is_some() && part.bots["Leon"].cleaned < 3);
    let rest = repair::run(&mut db, Some(&mut backup), now, &options(false)).unwrap();
    assert_eq!(part.bots["Leon"].cleaned + rest.bots["Leon"].cleaned, 3);
    let after = episodes(&db);
    assert_eq!(after.len(), 4);
    for (old, new) in before.iter().zip(&after) {
        assert_eq!((old.0, old.1, old.2), (new.0, new.1, new.2), "who and when stay");
        assert!(new.3.contains("about the garden.") && !new.3.contains("obsolete") && new.4 == "pending");
    }
    assert_eq!((found(&db, "obsolete"), found(&db, "garden"), found(&db, "roses")), (0, 3, 1));

    let none = repair::run(&mut db, Some(&mut backup), now, &options(false)).unwrap();
    assert_eq!((none.bots["Leon"].steers_stored, none.bots["Leon"].cleaned), (0, 0));
    assert_eq!(episodes(&db), after, "a second run changes nothing");

    assert_eq!(repair::undo(&mut db, &backup, &options(false)).unwrap(), (3, 1));
    assert_eq!(episodes(&db), before);
    assert_eq!((found(&db, "obsolete"), found(&db, "roses")), (3, 0));
    let vectors: i64 = db.query_row("SELECT count(*) FROM bot_episode_chunks WHERE vector=x'00010203'", [], |r| r.get(0)).unwrap();
    assert_eq!(vectors, 3);
    let _ = wrong;
}

#[test]
fn an_entry_with_nothing_but_launch_notes_leaves_no_vectors_and_comes_back_with_an_undo() {
    let (dir, history) = setup();
    let mut db = history.db().unwrap();
    let body = format!("Request:\n{RULES}\nobsolete rules only\n[/Standing Rules]");
    let id = ingest::insert_episode(&db, "bot-leon", "turn_pair", None, None, Some("user"), T0, None, RULES, &body, 1 << 20)
        .unwrap().unwrap();
    db.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
    db.execute("INSERT INTO bot_episode_chunks VALUES(?1,'bot-leon',0,0,9,'h','m',2,x'00010203')", [id]).unwrap();
    let before = episodes(&db);
    let vectors = |db: &Connection| -> i64 {
        db.query_row("SELECT count(*) FROM bot_episode_chunks", [], |r| r.get(0)).unwrap()
    };
    let mut backup = repair::open_backup(&dir.path().join("backup.sqlite3")).unwrap();
    let done = repair::run(&mut db, Some(&mut backup), T0 + 86_400_000, &options(false)).unwrap();
    assert_eq!(done.bots["Leon"].emptied, 1);
    assert!(episodes(&db).is_empty());
    assert_eq!(vectors(&db), 0);
    assert_eq!(repair::undo(&mut db, &backup, &options(false)).unwrap(), (1, 0));
    assert_eq!(episodes(&db), before);
    assert_eq!(vectors(&db), 1);
}

#[test]
fn the_model_is_loaded_ahead_but_not_hammered() {
    let min = 60_000;
    assert!(embed::warm_due(T0, 0, 0));
    assert!(!embed::warm_due(T0, T0 - 5 * min, 0), "used lately");
    assert!(embed::warm_due(T0, T0 - 11 * min, T0 - 2 * min));
    assert!(!embed::warm_due(T0, T0 - 11 * min, T0 - 1000), "tried a moment ago");
}

/// Prints timings; run by name with `--ignored --nocapture`. One embedder slot that costs what the
/// real one was measured to cost, a queue of episodes to embed, and searches in between.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes a minute"]
async fn mem1_search_latency_beside_indexing() {
    super::bench::run().await;
}
