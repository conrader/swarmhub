//! What `memory_search` puts first, the person's messages that got no reply, and what a search reads.
use super::tests::{insert_bot, insert_launch, insert_reply, temp_history};
use super::*;
use crate::project_notes::embedder::encode_f16_le;
use rusqlite::params;

const T0: i64 = 1_798_000_000_000;
const MIN: i64 = 60_000;
const DAY: i64 = 24 * 60 * MIN;
const CAP: usize = DEFAULT_MAX_BOT_STORAGE_BYTES;

/// Gives an episode a meaning: a direction in the plane. The query below points along the first axis.
fn embed(db: &Connection, bot: &str, id: i64, meaning: [f32; 2]) {
    let size = (meaning[0] * meaning[0] + meaning[1] * meaning[1]).sqrt();
    let unit = [meaning[0] / size, meaning[1] / size];
    db.execute("INSERT INTO bot_episode_chunks VALUES(?1,?2,0,0,9,'h','m',2,?3)", params![id, bot, encode_f16_le(&unit)]).unwrap();
    db.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
}

fn turn(db: &Connection, bot: &str, origin: &str, request: &str, reply: &str, at_ms: i64, meaning: [f32; 2]) -> i64 {
    let title = ingest::extract_title(request, reply);
    let body = format!("Request:\n{request}\n\nReply:\n{reply}");
    let id = ingest::insert_episode(db, bot, "turn_pair", None, None, Some(origin), at_ms, None, &title, &body, CAP)
        .unwrap().unwrap();
    embed(db, bot, id, meaning);
    id
}

fn task(db: &Connection, address: &str, agent: &str, detail: Option<&str>, text: &str, at_ms: i64) -> i64 {
    db.execute(
        "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,detail,task_origin,at_ms)
         VALUES('c',?1,1,?2,'task','sent',?3,?4,'user',?5)",
        params![address, agent, text, detail, at_ms],
    ).unwrap();
    db.last_insert_rowid()
}

/// A message sent while the bot works, stored as the server does it.
fn steer(db: &Connection, bot: &str, agent: &str, text: &str, at_ms: i64, meaning: [f32; 2]) -> i64 {
    let journal = task(db, "a", agent, Some("steer"), text, at_ms);
    task_delivered(db, journal, Some("steer"), "sent");
    let id = own_episode(db, journal).expect("stored");
    embed(db, bot, id, meaning);
    id
}

fn own_episode(db: &Connection, journal: i64) -> Option<i64> {
    db.query_row("SELECT max(id) FROM bot_episodes WHERE source_journal_id=?1 AND source_task_id=?1", [journal], |r| r.get(0)).unwrap()
}

fn body(db: &Connection, id: i64) -> String {
    db.query_row("SELECT body FROM bot_episodes WHERE id=?1", [id], |r| r.get(0)).unwrap()
}

/// The five episodes a bot gets for `query`, which means `[1, 0]`.
fn find(db: &Connection, bot: &str, query: &str, now: i64) -> Vec<search::SearchHit> {
    search::invalidate_bot_cache(bot);
    let cmd = SearchCommand::parse_mcp(&json!({"query": query})).unwrap();
    search::search_sync_on_db(db, bot, &cmd, Some(&[1.0, 0.0]), now).unwrap()
}

fn ids(hits: &[search::SearchHit]) -> Vec<i64> {
    hits.iter().map(|hit| hit.episode_id).collect()
}

#[test]
fn a_short_message_from_the_person_passes_long_reports_and_check_ins() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let (bot, agent) = ("recall-noise", "leon-noise");
    insert_bot(&db, bot, "Leon", agent);
    let now = T0 + 10 * DAY;
    for n in 0..70 {
        let request = if n % 3 == 0 {
            format!("Planned check-in #{n}: look at the supplier payment list")
        } else {
            format!("[From SwarmHub] Your helper scan-{n} finished its assignment.")
        };
        turn(&db, bot, "system", &request, &format!("Supplier payment report {n}: payment table, supplier list, payment dates."),
            now - n * MIN, [1.0, 0.02 * n as f32]);
    }
    // Nine days old, no word of the question in it, and about thirty reports closer in meaning.
    let urgent = steer(&db, bot, agent, "Explain the missing advance as fast as possible.", now - 9 * DAY, [1.0, 0.5]);
    let hits = find(&db, bot, "supplier payment urgency", now);
    assert_eq!(hits.len(), 5);
    assert_eq!(hits[0].episode_id, urgent, "{:?}", ids(&hits));
    assert_eq!(hits[0].evidence, "semantic");
    // A report that is asked for by name is still found.
    let asked = find(&db, bot, "scan-68 assignment", now);
    assert!(asked.iter().any(|hit| hit.title.contains("scan-68 ")), "{:?}", ids(&asked));
}

#[test]
fn what_the_person_decided_right_after_an_answer_comes_before_it() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let (bot, agent) = ("recall-after", "leon-after");
    insert_bot(&db, bot, "Leon", agent);
    let away = [0.0, 1.0];
    let answer = turn(&db, bot, "user", "How do WhatsApp messages reach me while I work?",
        "WhatsApp messages wait in the queue until your turn ends.", T0, [1.0, 0.0]);
    steer(&db, bot, agent, "The invoice is in the folder.", T0 + 2 * MIN, away);
    // The search finds neither its words nor its meaning.
    let decision = steer(&db, bot, agent, "No, always as steer.", T0 + 9 * MIN, away);
    steer(&db, bot, agent, "Never before nine in the morning.", T0 + 300 * MIN, away);
    let hits = find(&db, bot, "Do WhatsApp messages interrupt my work or wait in the queue?", T0 + 2 * DAY);
    assert_eq!(ids(&hits), [decision, answer], "the decision, the answer it changed, and nothing else");
    assert_eq!((hits[0].evidence, hits[1].evidence), ("later_decision", "hybrid"));
    assert!(hits[0].score > hits[1].score);

    // The filter for digests asks for no messages.
    let cmd = SearchCommand::parse_mcp(&json!({"query": "WhatsApp queue", "kind": "rotation_summary"})).unwrap();
    assert!(search::search_sync_on_db(&db, bot, &cmd, Some(&[1.0, 0.0]), T0 + 2 * DAY).unwrap().is_empty());
}

#[test]
fn a_newer_decision_on_the_same_subject_comes_before_the_older_answer() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let bot = "recall-newer";
    insert_bot(&db, bot, "Oskar", "oskar-newer");
    let oldest = turn(&db, bot, "user", "No refund, the deadline is over.", "I told the customer about it today.", T0 - 5 * DAY, [1.0, 2.0]);
    let older = turn(&db, bot, "user", "What is the refund deadline for riders?",
        "Riders get a refund for 14 days, that deadline is fixed.", T0, [1.0, 0.0]);
    let newer = turn(&db, bot, "user", "No, the refund deadline is 30 days from now on.", "Noted, the page is changed.", T0 + DAY, [1.0, 0.9]);
    let hits = find(&db, bot, "refund deadline riders", T0 + 2 * DAY);
    assert_eq!(ids(&hits), [newer, older, oldest]);
    assert_eq!(hits[0].evidence, "hybrid");
}

#[test]
fn the_best_hit_of_one_method_alone_stays_in_the_answer() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let bot = "recall-strong";
    insert_bot(&db, bot, "SwarmHub", "swarmhub-strong");
    let now = T0 + DAY;
    // Forty episodes that both methods find, none of them the right one.
    for n in 0..40 {
        turn(&db, bot, "user", &format!("Codex run number {n}"), "The codex run went through without a problem.",
            now - n * MIN, [1.0, 0.1 + 0.01 * n as f32]);
    }
    let by_words = turn(&db, bot, "user", "Effort of codex", "There is a setting for that now.", now - 100 * MIN, [0.0, 1.0]);
    let by_meaning = turn(&db, bot, "user", "How hard should the model think?", "It depends on the model.", now - 100 * MIN, [1.0, 0.0]);
    let hits = find(&db, bot, "codex effort", now);
    assert_eq!(hits.len(), 5);
    let evidence = |id| hits.iter().find(|hit| hit.episode_id == id).map(|hit| hit.evidence);
    assert_eq!((evidence(by_words), evidence(by_meaning)), (Some("lexical"), Some("semantic")), "{:?}", ids(&hits));
}

#[test]
fn an_approval_without_a_reply_is_stored_with_what_it_approves() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    insert_bot(&db, "recall-ask", "Operator", "operator-ask");
    insert_bot(&db, "recall-other", "Infra", "infra-ask");
    let asked = insert_launch(&db, "ask1", "c", "a", 1, "operator-ask", "Find a domain for JetClerk.", T0);
    let offer = "The domain for JetClerk costs $11.17 for one year. Shall I buy it?";
    let question = insert_reply(&db, "ask1", "c", "a", 1, "operator-ask", offer, T0 + MIN, Some(asked));
    ingest::ingest_journal_reply_by_id(&db, question).unwrap();
    let approval = task(&db, "a", "operator-ask", None, "Confirm and purchase", T0 + 2 * MIN);
    task(&db, "a", "operator-ask", None, "thanks", T0 + 3 * MIN);
    let other = task(&db, "b", "infra-ask", None, "Confirm and restart the server", T0 + 2 * MIN);

    assert!(steers::unanswered(&db, T0 + 10 * MIN, 14).unwrap().is_empty(), "its reply may still come");
    let now = T0 + 60 * MIN;
    assert_eq!(steers::unanswered(&db, now, 14).unwrap(), [approval], "no thanks, no answered task, no bot outside the pilot");
    assert_eq!(steers::store(&db, other, CAP).unwrap(), None);
    let id = steers::store(&db, approval, CAP).unwrap().expect("stored");
    assert_eq!(body(&db, id), format!("Request:\nConfirm and purchase\n\nAnswering:\n{offer}"));
    assert_eq!(steers::store(&db, approval, CAP).unwrap(), None, "once");
    assert!(steers::unanswered(&db, now, 14).unwrap().is_empty());

    let cmd = SearchCommand::parse_mcp(&json!({"query": "Did we agree to buy the domain for JetClerk, and at what price?"})).unwrap();
    let hits = search::search_sync_on_db(&db, "recall-ask", &cmd, None, now).unwrap();
    assert_eq!(hits[0].episode_id, id, "before the question that still waited for it");
    assert!(hits[0].snippet.contains("Confirm and purchase") && hits[0].snippet.contains("$11.17"));

    // The reply comes after all: the turn takes the place of the message.
    let reply = insert_reply(&db, "ask1", "c", "a", 1, "operator-ask", "The domain is bought and the receipt is saved.", now + MIN, Some(approval));
    let stored = ingest::ingest_journal_reply_by_id(&db, reply).unwrap().expect("a turn");
    assert!(body(&db, stored).contains("Confirm and purchase"));
    assert_eq!(own_episode(&db, approval), None);
}

#[test]
fn a_message_whose_reply_is_too_short_to_keep_is_stored() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    insert_bot(&db, "recall-short", "Operator", "operator-short");
    insert_launch(&db, "short1", "c", "a", 1, "operator-short", "hi", T0);
    let order = task(&db, "a", "operator-short", None, "Always book the early train.", T0 + MIN);
    let reply = insert_reply(&db, "short1", "c", "a", 1, "operator-short", "Done.", T0 + 2 * MIN, Some(order));
    assert_eq!(ingest::ingest_journal_reply_by_id(&db, reply).unwrap(), None);
    assert_eq!(steers::unanswered(&db, T0 + 60 * MIN, 14).unwrap(), [order]);
}

#[test]
fn the_message_that_opened_a_session_and_the_digest_of_that_session_are_both_kept() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let bot = "recall-digest";
    insert_bot(&db, bot, "Operator", "operator-digest");
    let digest = |launch: i64, key: &str| ingest::ingest_rotation_row(&db, launch, bot, Some(key),
        &format!("The session {key} was about the plan for the week."), T0 + DAY, false, CAP).unwrap();
    let count = || -> (i64, i64) {
        db.query_row("SELECT count(*) FILTER (WHERE kind='turn_pair'), count(*) FILTER (WHERE kind='rotation_summary') FROM bot_episodes",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    };
    // The message first, then the digest.
    let one = insert_launch(&db, "digest1", "c", "a", 1, "operator-digest", "Never call before nine in the morning.", T0);
    assert!(steers::store(&db, one, CAP).unwrap().is_some());
    assert!(digest(one, "digest1").is_some());
    assert_eq!(count(), (1, 1));
    // The digest first.
    let two = insert_launch(&db, "digest2", "c", "b", 2, "operator-digest", "Never write on a Sunday, please.", T0 + MIN);
    assert!(digest(two, "digest2").is_some());
    assert_eq!(steers::unanswered(&db, T0 + DAY, 14).unwrap(), [two], "the first one is stored, under no journal id");
    assert!(steers::store(&db, two, CAP).unwrap().is_some());
    assert_eq!(count(), (2, 2));
    assert!(steers::unanswered(&db, T0 + DAY, 14).unwrap().is_empty(), "and stays stored once");
    assert_eq!(steers::store(&db, two, CAP).unwrap(), None);
}

#[test]
fn stored_replies_and_the_look_for_unanswered_messages_read_no_whole_table() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let plan = |sql: &str, values: &[&dyn rusqlite::ToSql]| -> String {
        let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let steps: Vec<String> = stmt.query_map(values, |r| r.get(3)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        steps.join("\n")
    };
    let sizes = plan(ingest::EPISODE_BYTES_SQL, &[&"b", &160_i64]);
    assert!(sizes.contains("USING COVERING INDEX bot_episodes_sizes (bot_id=?)"), "{sizes}");
    let sizes = plan(ingest::CHUNK_BYTES_SQL, &[&"b", &96_i64]);
    assert!(sizes.contains("USING COVERING INDEX bot_episode_chunks_sizes (bot_id=?)"), "{sizes}");
    let unanswered = plan(steers::UNANSWERED_SQL, &[&"a", &0_i64, &1_i64]);
    assert!(unanswered.contains("INDEX todo_person_activity (agent=? AND at_ms>? AND at_ms<?)"), "{unanswered}");
    // An older database gets the indexes at the next start, without a new version.
    db.execute_batch("DROP INDEX bot_episodes_search_meta; DROP INDEX bot_episodes_sizes; DROP INDEX bot_episode_chunks_sizes;").unwrap();
    history::migrate(&db, None).unwrap();
    let made: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='index' AND name IN ('bot_episodes_search_meta','bot_episodes_sizes','bot_episode_chunks_sizes')",
        [], |r| r.get(0)).unwrap();
    assert_eq!(made, 3);
}

#[test]
fn the_pilot_stays_with_its_five_bots() {
    assert_eq!(DEFAULT_PILOT_BOTS, ["Oskar", "Leon", "SwarmHub", "RunStage", "Operator"]);
    for name in ["Jarvis", "Infra", "Admin", "Comms"] {
        assert!(!is_pilot_bot_with_config("id", name, "agent-1", None), "{name}");
    }
}
