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
    // The short steer now says what it answers, which was about the garden too.
    assert_eq!((found(&db, "obsolete"), found(&db, "garden"), found(&db, "roses")), (0, 4, 1));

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

/// The app's note on asking for a bot (`HerdrBotRelay.note`), as it stands in a launch.
const BOT_NOTE: &str = r#"You cannot create bots yourself: only the main bot, Jarvis, can. End your reply with one fenced block like this:

```swarmhub
{"op":"request_bot","name":"Research","purpose":"What the new bot is for and why it is needed."}
```

SwarmHub hides the block, passes your request on, and later sends you a message that starts with "[Answer" with the outcome."#;
/// The app's note on helpers (`HerdrHelpers.text`), shortened inside its lines.
const HELPER_NOTE: &str = r#"Delegate a self-contained task in your shell (human msgs: reply <20s):
/opt/bin/swarmhub-herdr helper start --difficulty easy|medium|hard [--name NAME] [--dir PATH|--here] "TASK"

After a background helper starts, its result appears in chat. Pass `--after "NEXT STEP"` on `helper start`.
Choose easy for small mechanical edits, medium for normal features and fixes, hard for design-heavy or risky work.
If an optional helper is unavailable, continue authorized work directly. Ask for a decision only when it blocks."#;

#[test]
fn the_bot_request_and_helper_notes_leave_nothing_behind() {
    let clean = |raw: &str| {
        let text = ingest::distill_task_text(raw);
        assert!(!ingest::has_launch_notes(&text), "{text}");
        assert_eq!(ingest::distill_task_text(&text), text, "cleaning twice changes nothing");
        text
    };
    assert_eq!(clean(&format!("{BOT_NOTE}\n\n{HELPER_NOTE}\n\nBook the quiet room.")), "Book the quiet room.");
    assert_eq!(clean(&format!("Book the quiet room.\n\n{HELPER_NOTE}\n\n{BOT_NOTE}")), "Book the quiet room.");
    // What an earlier version left, clipped in the middle of a line.
    for left in ["```swarmhub\n{\"op\":\"request_bot\",\"name\":\"Research\",\"purpose\":\"What the n…",
        "SwarmHub hides the block, passes y…", "After a background helper starts, its result…"] {
        assert!(ingest::has_launch_notes(left), "{left}");
        assert_eq!(ingest::clean_launch(&format!("Book the quiet room.\n\n{left}")), "Book the quiet room.");
        assert_eq!(ingest::clean_launch(left), "");
    }
    // Requests somebody really made, and talk about these commands, stay as they are.
    for said in ["Ask for it.\n\n```swarmhub\n{\"op\":\"request_bot\",\"name\":\"Invoices\",\"purpose\":\"Books every invoice.\"}\n```",
        "swarmhub-herdr helper start --difficulty hard \"Fix the queue\"",
        "Why does it say that SwarmHub hides the block, passes your request on?",
        "SwarmHub hides…"] {
        assert_eq!(clean(said), said);
    }
}

/// The notes that are one line: `projects::launch_hint`, the approvals of older servers, and the app's note on model
/// changes (`HerdrModelRequest.elsewhere`).
const LINE_NOTES: [&str; 3] = [
    "You may work on these projects: Project Garden (on web), Project Shed (on mini). Run `swarmhub-herdr project list` to see them and how to run commands and edit files there.",
    "Standing operational approvals: routine restarts and test deployments are approved. Ask before anything is deleted or paid for.",
    "Only if the person is asking you to change which agent program or model a bot runs on (yours or another bot's): you cannot. The main bot, Jarvis, can have SwarmHub do it; say that in a sentence. If they are asking for anything else, ignore this note.",
];

#[test]
fn the_one_line_notes_are_not_stored_and_take_nothing_else_along() {
    assert!(LINE_NOTES[0].starts_with(crate::projects::LAUNCH_HINT_LEAD));
    for note in LINE_NOTES {
        assert!(ingest::has_launch_notes(note) && ingest::has_launch_notes(&ingest::clip_chars(note, 120)), "{note}");
        for raw in [format!("{note}\n\nBook the quiet room."), format!("{note}\nBook the quiet room."), format!("Book the quiet room.\n\n{note}")] {
            assert_eq!(ingest::distill_task_text(&raw), "Book the quiet room.", "{raw}");
        }
        assert_eq!(ingest::distill_task_text(note), "");
    }
    let said = "Is this right: \"You may work on these projects: garden, shed\"?";
    assert!(!ingest::has_launch_notes(said));
    assert_eq!(ingest::distill_task_text(said), said, "talk about a note stays");
}

/// The app's two notes for the main bot on model changes (`HerdrModelRequest.how` and `.brief`), the first one shortened
/// inside its lines.
const MODEL_NOTES: [&str; 2] = [
    r#"The person may be asking you to change which agent program or model bots run on. That is a setting of SwarmHub, the app they are chatting from, and you have it changed by ending your reply with a fenced block like this:

```swarmhub
{"op":"set_model","decision":"decided","bots":"all","runtime":"Codex","model":"sol 6.2"}
```

"bots" is "all" (every bot on your server, you included) or a list of bot names. "runtime" names the agent program. An answer already running finishes on its current model.
Tell the person which choice you requested. The app hides the block. Do not edit files or restart agents yourself to change a model."#,
    r#"For a model change, end with this block. Use "decided" only for an explicit request. "bots" is "all" or a name list.
```swarmhub
{"op":"set_model","decision":"decided","bots":"all","runtime":"Codex","model":"sol 6.2"}
```"#,
];

#[test]
fn the_notes_on_model_changes_go_with_their_example_and_a_real_request_stays() {
    for note in MODEL_NOTES {
        assert!(ingest::has_launch_notes(note) && ingest::has_launch_notes(&ingest::clip_chars(note, 120)), "{note}");
        for raw in [format!("{note}\n\nPut Leon on Opus."), format!("{note}\nPut Leon on Opus."), format!("Put Leon on Opus.\n\n{note}")] {
            let text = ingest::distill_task_text(&raw);
            assert_eq!(text, "Put Leon on Opus.", "{raw}");
            assert!(!ingest::has_launch_notes(&text));
        }
        assert_eq!(ingest::distill_task_text(note), "");
        assert_eq!(ingest::clean_launch(&ingest::clip_chars(note, 100)), "", "the title an earlier version made of it");
        // The reply behind it is kept with the block the bot wrote, also when that is the one of the example.
        let block = "Every bot moves to Codex.\n\n```swarmhub\n{\"op\":\"set_model\",\"decision\":\"decided\",\"bots\":\"all\",\"runtime\":\"Codex\",\"model\":\"sol 6.2\"}\n```";
        let (mut title, mut body) = (ingest::clip_chars(note, 100), format!("Request:\n{note}\n\nMove all bots.\n\nReply:\n{block}"));
        ingest::clean_episode(&mut title, &mut body);
        assert_eq!((title.as_str(), body), ("Move all bots.", format!("Move all bots.\n\nReply:\n{block}")));
    }
    let said = "The person may be asking you to wait. Is the model change done?";
    assert!(!ingest::has_launch_notes(said));
    assert_eq!(ingest::distill_task_text(said), said, "talk about it stays");
}

#[test]
fn the_start_takes_the_one_line_notes_out_of_older_episodes() {
    let (_dir, history) = setup();
    let answer = "The garden answer has enough words.";
    {
        let db = history.db().unwrap();
        let add = |kind: &str, reply: Option<i64>, task: Option<i64>, title: &str, body: &str, at_ms: i64| {
            let id = ingest::insert_episode(&db, "bot-leon", kind, reply, task, Some("user"), at_ms, None, title, body, 1 << 20).unwrap().unwrap();
            db.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
            db.execute("INSERT INTO bot_episode_chunks VALUES(?1,'bot-leon',0,0,9,'h','m',2,x'00010203')", [id]).unwrap();
        };
        // As the earlier version stored them: the note is the title and the first line.
        for (n, note) in (0_i64..).zip(LINE_NOTES) {
            let (key, raw) = (format!("l{n}"), format!("{note}\n\nQuestion number {n} about the garden."));
            let task = insert_launch(&db, &key, "c", &key, 1, "leon-1", &raw, T0 + n);
            let reply = insert_reply(&db, &key, "c", &key, 1, "leon-1", answer, T0 + 100 + n, Some(task));
            add("turn_pair", Some(reply), Some(task), &ingest::clip_chars(note, 120), &format!("Request:\n{raw}\n\nReply:\n{answer}"), T0 + 100 + n);
        }
        add("rotation_summary", None, None, "Session rotation 2026-12-10", &format!("We planted roses.\n\n{}\n\nWater them next.", LINE_NOTES[1]), T0 + 200);
        add("turn_pair", None, None, LINE_NOTES[0], &format!("Request:\n{}", LINE_NOTES[0]), T0 + 201);
        add("turn_pair", None, None, "Where are the roses?", "Request:\nWhere are the roses?\n\nReply:\nThey stand by the gate.", T0 + 202);
    }
    assert_eq!(repair::clean_stored_notes(&history).unwrap(), 5);
    let after = {
        let db = history.db().unwrap();
        let rows = episodes(&db);
        let bodies: Vec<&str> = rows.iter().map(|row| row.3.as_str()).collect();
        let garden = |n: usize| format!("Request:\nQuestion number {n} about the garden.\n\nReply:\n{answer}");
        assert_eq!(bodies, [garden(0), garden(1), garden(2), "We planted roses.\n\nWater them next.".to_owned(),
            "Request:\nWhere are the roses?\n\nReply:\nThey stand by the gate.".to_owned()]);
        assert!(rows[..4].iter().all(|row| row.4 == "pending") && rows[4].4 == "embedded", "only the changed ones are embedded again");
        let left: i64 = db.query_row(
            "SELECT count(*) FROM bot_episodes WHERE archived_ms IS NULL AND (title LIKE 'You may work%' OR title LIKE 'Standing op%' OR title LIKE 'Only if the%')",
            [], |r| r.get(0)).unwrap();
        assert_eq!((left, found(&db, "projects"), found(&db, "approvals"), found(&db, "Jarvis")), (0, 0, 0, 0));
        assert_eq!((found(&db, "garden"), found(&db, "roses")), (3, 2));
        let vectors: i64 = db.query_row("SELECT count(*) FROM bot_episode_chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(vectors, 1, "the old vectors went with the old text");
        rows
    };
    assert_eq!(repair::clean_stored_notes(&history).unwrap(), 0, "nothing left to do");
    assert_eq!(episodes(&history.db().unwrap()), after);
}

#[test]
fn repair_strips_left_over_notes_stores_approvals_and_says_what_they_approve() {
    let (dir, history) = setup();
    let mut db = history.db().unwrap();
    let raw = format!("{BOT_NOTE}\n\n{HELPER_NOTE}\n\nBook the quiet room.");
    let answer = "The quiet room is booked for Monday.";
    let task = insert_launch(&db, "n1", "c", "n1", 1, "leon-1", &raw, T0);
    let reply = insert_reply(&db, "n1", "c", "n1", 1, "leon-1", answer, T0 + 10, Some(task));
    // As the earlier version stored it: only the first line of each note is gone.
    let left = raw.lines().filter(|line| !line.starts_with("You cannot create") && !line.starts_with("Delegate a "))
        .collect::<Vec<_>>().join("\n");
    ingest::insert_episode(&db, "bot-leon", "turn_pair", Some(reply), Some(task), Some("user"), T0 + 10, Some("n1"),
        "```swarmhub", &format!("Request:\n{}\n\nReply:\n{answer}", left.trim()), 1 << 20).unwrap().unwrap();
    ingest::insert_episode(&db, "bot-leon", "rotation_summary", None, None, Some("system"), T0 + 20, None,
        "Session rotation 2026-12-26", &format!("We booked a room.\n\n{HELPER_NOTE}"), 1 << 20).unwrap().unwrap();
    let agreed = steer(&db, "n1", "leon-1", "Yes, that one.", "sent", T0 + 30);
    ingest::insert_message(&db, "bot-leon", Some(agreed), agreed, T0 + 30, Some("n1"), "Yes, that one.",
        "Request:\nYes, that one.", 1 << 20, false).unwrap().unwrap();
    let order = insert_launch(&db, "n2", "c", "n2", 1, "leon-1", "Confirm and purchase", T0 + 40);
    insert_launch(&db, "o1", "c", "o1", 1, "other-1", "Confirm and delete the old rows", T0 + 40);
    let before = episodes(&db);
    let now = T0 + 86_400_000;

    let mut backup = repair::open_backup(&dir.path().join("backup.sqlite3")).unwrap();
    let done = repair::run(&mut db, Some(&mut backup), now, &options(false)).unwrap();
    let counts = done.bots["Leon"].clone();
    assert_eq!((counts.steers_checked, counts.steers_stored, counts.unanswered_stored), (1, 0, 1));
    assert_eq!((counts.with_launch_notes, counts.cleaned, counts.still_with_launch_notes, counts.context_added), (2, 2, 0, 1));
    assert_eq!(done.bots.len(), 1, "pilot bots only");
    let after = episodes(&db);
    let bodies: Vec<&str> = after.iter().map(|row| row.3.as_str()).collect();
    assert_eq!(bodies, [
        format!("Request:\nBook the quiet room.\n\nReply:\n{answer}"),
        "We booked a room.".to_owned(),
        format!("Request:\nYes, that one.\n\nAnswering:\n{answer}"),
        format!("Request:\nConfirm and purchase\n\nAnswering:\n{answer}"),
    ]);
    assert_eq!((after[3].1, after[3].2), (Some(order), T0 + 40));
    assert_eq!((found(&db, "hides"), found(&db, "mechanical"), found(&db, "purchase")), (0, 0, 1));

    let none = repair::run(&mut db, Some(&mut backup), now, &options(false)).unwrap().bots["Leon"].clone();
    assert_eq!((none.unanswered_stored, none.cleaned, none.context_added), (0, 0, 0));
    assert_eq!(episodes(&db), after, "a second run changes nothing");
    assert_eq!(repair::undo(&mut db, &backup, &options(false)).unwrap(), (3, 1));
    assert_eq!(episodes(&db), before);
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

#[test]
fn a_steer_cut_off_by_a_restart_is_stored_and_stays_one_episode() {
    let (dir, history) = setup();
    let id = {
        let db = history.db().unwrap();
        insert_launch(&db, "r1", "c", "a", 1, "leon-1", "Prepare the weekly plan.", T0);
        // Written to the journal, and then the server stopped before it knew whether the bot got it.
        steer(&db, "a", "leon-1", "Bring the new layout to the tablet app as well", "pending", T0 + 10)
    };
    drop(history);
    let history = History::open_at(&dir.path().join("data")).unwrap();
    let db = history.db().unwrap();
    let state: String = db.query_row("SELECT state FROM journal WHERE id=?1", [id], |r| r.get(0)).unwrap();
    assert_eq!(state, "unconfirmed");
    let rows = episodes(&db);
    assert_eq!((rows.len(), rows[0].1, rows[0].2), (1, Some(id), T0 + 10));

    // Confirmed later, by whatever way: still one.
    for state in ["start_not_observed", "sent"] {
        db.execute("UPDATE journal SET state=?2 WHERE id=?1", params![id, state]).unwrap();
        task_delivered(&db, id, Some("steer"), state);
        assert_eq!(episodes(&db), rows);
    }
    let reply = insert_reply(&db, "r1", "c", "a", 1, "leon-1", "The tablet app has the new layout now.", T0 + 70, Some(id));
    ingest::ingest_journal_reply_by_id(&db, reply).unwrap();
    let rows = episodes(&db);
    assert!(rows.len() == 1 && rows[0].1 == Some(reply) && rows[0].3.contains("Bring the new layout"), "{rows:?}");
}

#[test]
fn the_regular_look_finds_steers_in_every_state_but_not_sent() {
    let (_dir, history) = setup();
    let now = history::now();
    let min = 60_000;
    let (expected, late) = {
        let db = history.db().unwrap();
        insert_launch(&db, "s1", "c", "a", 1, "leon-1", "Prepare the weekly plan.", now - 90 * min);
        // Its state was changed without `task_delivered`.
        let add = |text: &str, state: &str, age: i64| steer(&db, "a", "leon-1", text, state, now - age * min);
        let expected = vec![add("Add the tablet pages", "unconfirmed", 80), add("Add the phone pages", "start_not_observed", 70),
            add("Add the watch pages", "sent", 60), add("Add the desktop pages", "pending", 50)];
        add("Never arrived there", "not_sent", 40);
        let late = add("Still on its way there", "pending", 1);
        steer(&db, "b", "other-1", "To a bot outside the pilot", "unconfirmed", now - 30 * min);
        assert_eq!(steers::missed(&db, now, 2).unwrap(), expected);
        assert!(steers::unanswered(&db, now, 2).unwrap().iter().all(|id| !expected.contains(id)));
        (expected, late)
    };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    for _ in 0..2 {
        runtime.block_on(embed::store_missed(&history, 2));
        let db = history.db().unwrap();
        let stored: Vec<i64> = episodes(&db).iter().filter_map(|row| row.1).filter(|id| expected.contains(id) || *id == late).collect();
        assert_eq!(stored, expected, "each one once");
        assert!(steers::missed(&db, now, 2).unwrap().is_empty());
    }
}

#[test]
fn repair_gives_every_short_message_what_it_answers() {
    let (dir, history) = setup();
    let mut db = history.db().unwrap();
    let answer = "The tent for the summer party can be white or green.";
    let task = insert_launch(&db, "p1", "c", "p1", 1, "leon-1", "Find a tent for the party.", T0);
    insert_reply(&db, "p1", "c", "p1", 1, "leon-1", answer, T0 + 10, Some(task));
    let short = steer(&db, "p1", "leon-1", "take the green tent", "sent", T0 + 20);
    // As the earlier version stored it: no decision word, so no context.
    ingest::insert_message(&db, "bot-leon", Some(short), short, T0 + 20, Some("p1"), "take the green tent",
        "Request:\ntake the green tent", 1 << 20, false).unwrap().unwrap();
    let before = episodes(&db);
    let mut backup = repair::open_backup(&dir.path().join("backup.sqlite3")).unwrap();
    let now = T0 + 60_000;
    let mut run = |db: &mut Connection| repair::run(db, Some(&mut backup), now, &options(false)).unwrap().bots["Leon"].context_added;
    assert_eq!(run(&mut *db), 1);
    let after = episodes(&db);
    assert_eq!(after[0].3, format!("Request:\ntake the green tent\n\nAnswering:\n{answer}"));
    assert_eq!((after[0].0, after[0].1, after[0].4.as_str()), (before[0].0, Some(short), "pending"), "the same row, to be embedded again");
    assert_eq!(run(&mut *db), 0, "a second run changes nothing");
    assert_eq!(repair::undo(&mut db, &backup, &options(false)).unwrap(), (1, 0));
    assert_eq!(episodes(&db), before);
}

#[test]
fn repair_stops_cleanly_while_another_process_writes() {
    let (dir, history) = setup();
    let id = steer(&history.db().unwrap(), "a", "leon-1", "Water the roses first.", "unconfirmed", T0);
    let mut own = history::connect(history.file(), Duration::from_millis(1)).unwrap();
    let mut backup = repair::open_backup(&dir.path().join("backup.sqlite3")).unwrap();
    let marked = |backup: &Connection| -> i64 { backup.query_row("SELECT count(*) FROM steers", [], |r| r.get(0)).unwrap() };
    let writer = history.db().unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let report = repair::run(&mut own, Some(&mut backup), T0 + 60_000, &options(false)).unwrap();
    assert!(report.stopped.is_some());
    assert_eq!((report.bots["Leon"].steers_stored, marked(&backup)), (0, 0), "an undo must not take what it did not store");
    writer.execute_batch("COMMIT").unwrap();
    let report = repair::run(&mut own, Some(&mut backup), T0 + 60_000, &options(false)).unwrap();
    assert_eq!((report.stopped, report.bots["Leon"].steers_stored, marked(&backup)), (None, 1, 1));
    assert_eq!(episodes(&writer)[0].1, Some(id));
}

#[test]
fn the_backfill_of_the_running_server_stores_what_is_missing_once() {
    let (_dir, history) = setup();
    {
        let db = history.db().unwrap();
        for n in 0..20 {
            let task = insert_launch(&db, &format!("b{n}"), "c", &format!("b{n}"), 1, "leon-1", &format!("Question {n}?"), T0 + n);
            insert_reply(&db, &format!("b{n}"), "c", &format!("b{n}"), 1, "leon-1", &format!("The answer to question {n} is long enough."), T0 + 50 + n, Some(task));
        }
        let _ = insert_launch(&db, "o1", "c", "o", 1, "other-1", "Non-pilot question", T0 + 98);
        insert_reply(&db, "o1", "c", "o", 1, "other-1", "A bot outside the pilot answers this.", T0 + 99, None);
    }
    assert_eq!(ingest::backfill_beside_requests(&history, T0 + 1000, 14).unwrap(), 20);
    assert_eq!(ingest::backfill_beside_requests(&history, T0 + 1000, 14).unwrap(), 0);
}

#[test]
fn backfill_filters_non_pilot_helper_and_synthetic_replies_on_reader() {
    let (_dir, history) = setup();
    let expected_ids = {
        let db = history.db().unwrap();
        // 1. Pilot reply resolved via launch_key (`bots.noted_launch`), even with a stale agent name.
        let t_launch = insert_launch(&db, "lk-noted", "c", "a-noted", 1, "stale-leon", "Question via noted launch?", T0 + 1);
        db.execute("UPDATE bots SET noted_launch = 'lk-noted' WHERE id = 'bot-leon'", []).unwrap();
        let r_launch = insert_reply(&db, "lk-noted", "c", "a-noted", 1, "stale-leon", "Answer resolved through noted launch_key.", T0 + 20, Some(t_launch));

        // 2. Pilot reply resolved via exact agent_name (no reply_for).
        db.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES ('c', 'a-exact', 1, 'leon-1', 'reply', 'received', 'Answer resolved through exact agent name.', ?1)",
            [T0 + 21],
        ).unwrap();
        let r_exact = db.last_insert_rowid();

        // 3. Pilot reply resolved via renamed agent suffix (no reply_for). Use a unique suffix
        // so `bots::of_agent` does not depend on sort order between `leon-1` and `other-1`.
        insert_bot(&db, "bot-oskar", "Oskar", "oskar-7");
        db.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES ('c', 'a-renamed', 1, 'renamed-7', 'reply', 'received', 'Answer resolved through renamed agent suffix.', ?1)",
            [T0 + 22],
        ).unwrap();
        let r_renamed = db.last_insert_rowid();

        // 4. Non-pilot reply with launch_key -> must be filtered out before History::db().
        let _ = insert_launch(&db, "lk-other", "c", "a-other", 1, "other-1", "Non-pilot question?", T0 + 2);
        insert_reply(&db, "lk-other", "c", "a-other", 1, "other-1", "Non-pilot answer that must be skipped.", T0 + 23, None);

        // 5. Non-pilot reply with agent only (no reply_for) -> must be filtered out.
        db.execute(
            "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms)
             VALUES ('c', 'a-other2', 1, 'other-1', 'reply', 'received', 'Another non-pilot answer to skip.', ?1)",
            [T0 + 24],
        ).unwrap();

        // 6. Helper reply launched by pilot bot -> must be filtered out.
        let helper_launch = insert_launch(&db, "lk-helper", "c", "a-helper", 1, "helper-9", "Helper task", T0 + 3);
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (?1, 'lk-noted', 'h1', 'easy', 't', 'm')",
            [helper_launch],
        ).unwrap();
        insert_reply(&db, "lk-helper", "c", "a-helper", 1, "helper-9", "Helper answer that must not become a bot episode.", T0 + 25, Some(helper_launch));

        // 7. Synthetic reply for pilot bot -> must be filtered out.
        db.execute(
            "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
             VALUES ('lk-noted', 'c', 'a-noted', 1, 'leon-1', 'reply', 'received', 'Synthetic card message from SwarmHub.', 'fast_desk', ?1)",
            [T0 + 26],
        ).unwrap();

        vec![r_launch, r_exact, r_renamed]
    };

    let selected = history
        .read_snapshot(|db| {
            let target_ids: std::collections::HashSet<String> = bots::all(db)?
                .into_iter()
                .filter(is_pilot_bot)
                .map(|b| b.id)
                .collect();
            ingest::pilot_reply_ids_since(db, T0, &target_ids)
        })
        .unwrap();
    assert_eq!(selected, expected_ids);

    assert_eq!(ingest::backfill_beside_requests(&history, T0 + 1000, 14).unwrap(), 3);
    assert_eq!(ingest::backfill_beside_requests(&history, T0 + 1000, 14).unwrap(), 0);
    let db = history.db().unwrap();
    let stored: Vec<i64> = db
        .prepare("SELECT source_journal_id FROM bot_episodes WHERE archived_ms IS NULL ORDER BY source_journal_id ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(stored, expected_ids);
}
