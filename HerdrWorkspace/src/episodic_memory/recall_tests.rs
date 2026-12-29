//! What `memory_search` puts first, the person's messages that got no reply, and what a search reads.
use super::tests::{embed_test_lock, insert_bot, insert_launch, insert_reply, temp_history, wait_for_events};
use super::*;
use crate::project_notes::embedder::{EmbedFuture, Embedder, encode_f16_le};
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
fn a_short_steer_passes_the_messages_that_are_a_bit_close_to_every_question() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let (bot, agent) = ("recall-centre", "swarmhub-centre");
    insert_bot(&db, bot, "SwarmHub", agent);
    let now = T0 + 10 * DAY;
    // The first axis is what all of the person's messages share, the second what the question is about.
    let vectors = |id: i64, own: [f32; 4]| {
        let length = own.iter().map(|value| value * value).sum::<f32>().sqrt();
        for (index, vector) in [(0, [0.85, 0.0, 0.0, 0.526_78]), (embed::OWN_WORDS_CHUNK, own.map(|value| value / length))] {
            db.execute("INSERT INTO bot_episode_chunks VALUES(?1,?2,?3,0,9,'h','m',4,?4)", params![id, bot, index, encode_f16_le(&vector)]).unwrap();
        }
        db.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
    };
    for n in 0..60_i64 {
        let body = format!("Request:\nPlease look at page {n} again\n\nReply:\nPage {n} is in order.");
        let id = ingest::insert_episode(&db, bot, "turn_pair", None, None, Some("user"), now - n * MIN, None,
            &format!("Please look at page {n} again"), &body, CAP).unwrap().unwrap();
        vectors(id, [0.93, 0.25, if n % 2 == 0 { 0.2 } else { -0.2 }, if n % 4 < 2 { 0.15 } else { -0.15 }]);
    }
    let journal = task(&db, "a", agent, Some("steer"), "Mowę puść na zapasowej maszynie", now - 3 * DAY);
    task_delivered(&db, journal, Some("steer"), "sent");
    let steer = own_episode(&db, journal).expect("stored");
    vectors(steer, [0.55, 0.6, 0.55, 0.0]);

    // Another language, so no word leads to it. By the plain cosine all sixty others are closer: 0.839 to 0.828.
    let cmd = SearchCommand::parse_mcp(&json!({"query": "Which computer does the transcription?"})).unwrap();
    let query = [std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2, 0.0, 0.0];
    let hits = search::search_sync_on_db(&db, bot, &cmd, Some(&query), now).unwrap();
    assert_eq!((hits.len(), hits[0].episode_id), (5, steer), "{:?}", ids(&hits));
    assert_eq!(hits[0].evidence, "semantic");
}

#[test]
fn of_two_messages_with_close_words_the_one_whose_whole_turn_fits_comes_first() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let bot = "recall-both";
    insert_bot(&db, bot, "SwarmHub", "swarmhub-both");
    let now = T0 + 10 * DAY;
    let add = |request: &str, reply: &str, at_ms: i64, whole: [f32; 4], own: [f32; 4]| -> i64 {
        let body = format!("Request:\n{request}\n\nReply:\n{reply}");
        let id = ingest::insert_episode(&db, bot, "turn_pair", None, None, Some("user"), at_ms, None, request, &body, CAP).unwrap().unwrap();
        for (index, vector) in [(0, whole), (embed::OWN_WORDS_CHUNK, own)] {
            let length = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
            db.execute("INSERT INTO bot_episode_chunks VALUES(?1,?2,?3,0,9,'h','m',4,?4)",
                params![id, bot, index, encode_f16_le(&vector.map(|value| value / length))]).unwrap();
        }
        db.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
        id
    };
    for n in 0..40_i64 {
        let page = [0.93, 0.25, if n % 2 == 0 { 0.2 } else { -0.2 }, if n % 4 < 2 { 0.15 } else { -0.15 }];
        add(&format!("Please look at page {n} again"), &format!("Page {n} is in order."), now - n * MIN, page, page);
    }
    let fits = add("Mowę puść na zapasowej maszynie", "Przeniosłem.", now - 3 * DAY, [0.6, 0.6, 0.5, 0.0], [0.6, 0.6, 0.52, 0.0]);
    // Its words are a hair closer, but the turn was about something else.
    let other = add("Puść to jeszcze raz", "Gotowe.", now - 3 * DAY, [0.9, 0.1, 0.0, -0.4], [0.6, 0.62, 0.5, 0.0]);
    let cmd = SearchCommand::parse_mcp(&json!({"query": "Which computer does the transcription?"})).unwrap();
    let query = [std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2, 0.0, 0.0];
    let hits = search::search_sync_on_db(&db, bot, &cmd, Some(&query), now).unwrap();
    assert_eq!(ids(&hits)[..2], [fits, other], "{:?}", ids(&hits));
}

#[test]
fn a_decision_right_after_an_answer_moves_up_only_when_the_search_found_it() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let (bot, agent) = ("recall-after", "leon-after");
    insert_bot(&db, bot, "Leon", agent);
    let away = [0.0, 1.0];
    let answer = turn(&db, bot, "user", "How do WhatsApp messages reach me while I work?",
        "WhatsApp messages wait in the queue until your turn ends.", T0, [1.0, 0.0]);
    steer(&db, bot, agent, "The invoice is in the folder.", T0 + 2 * MIN, away);
    let decision = steer(&db, bot, agent, "No, always as steer.", T0 + 9 * MIN, away);
    // Within the hour, short and full of decision words, but about something else.
    steer(&db, bot, agent, "Stop, not on the old printer!", T0 + 20 * MIN, away);
    steer(&db, bot, agent, "Never before nine in the morning.", T0 + 300 * MIN, away);
    let query = "Do WhatsApp messages interrupt my work or wait in the queue?";
    let hits = find(&db, bot, query, T0 + 2 * DAY);
    assert_eq!(ids(&hits), [answer], "neither words nor meaning lead to the others, so they stay out");

    // The search finds the decision itself, below the answer: now it goes above it.
    db.execute("UPDATE bot_episode_chunks SET vector=?2 WHERE episode_id=?1", params![decision, encode_f16_le(&[0.6, 0.8])]).unwrap();
    let hits = find(&db, bot, query, T0 + 2 * DAY);
    assert_eq!(ids(&hits), [decision, answer], "the decision, the answer it changed, and nothing else");
    assert_eq!((hits[0].evidence, hits[1].evidence), ("semantic", "hybrid"));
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
fn an_unrelated_newer_message_does_not_take_the_first_place_and_a_real_change_does() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let bot = "recall-quote";
    insert_bot(&db, bot, "RunStage", "runstage-quote");
    let source = turn(&db, bot, "user", "In reply to “RunStage: How do you want to start the new Director Desk?”\nBuild the working desk with two columns at once",
        "Both tasks are running.", T0, [1.0, 0.0]);
    let script = turn(&db, bot, "user", "In reply to “RunStage: Shall I rewrite the three flagship scripts for production?”\nStart with only the strongest: “Cliff” (no bunkers, no sliders)",
        "The script is ready.", T0 + 21 * MIN, [1.0, 0.3]);
    let query = "Do we build the director desk in stages or at once?";
    let hits = find(&db, bot, query, T0 + 2 * DAY);
    assert_eq!(ids(&hits), [source, script], "it was said soon after, but answers another question");

    let change = turn(&db, bot, "user", "No, build the director desk in stages.", "Understood.", T0 + DAY, [1.0, 0.6]);
    let hits = find(&db, bot, query, T0 + 2 * DAY);
    assert_eq!(ids(&hits)[..2], [change, source], "{:?}", ids(&hits));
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
    let steers = plan(steers::STEERS_SQL, &[&"a", &0_i64, &1_i64]);
    assert!(steers.contains("INDEX journal_steers_by_agent (agent=? AND at_ms>?)"), "{steers}");
    let own_words = plan(search::WITHOUT_OWN_WORDS_SQL, &[&9_i64, &embed::OWN_WORDS_CHUNK, &40_i64]);
    assert!(own_words.contains("USING COVERING INDEX bot_episodes_search_meta (id<?)") && !own_words.contains("TEMP B-TREE"), "{own_words}");
    let cards = plan(search::WITHOUT_CARD_SQL, &[&9_i64, &"card-1", &40_i64]);
    assert!(cards.contains("USING COVERING INDEX bot_episodes_search_meta (id<?)") && !cards.contains("TEMP B-TREE"), "{cards}");
    let turns = plan(telemetry::CONTEXT_SQL, &[&"key", &"b", &1_i64]);
    assert!(turns.contains("journal_session_task_times (core_id=? AND address=? AND created_ms=? AND at_ms>? AND at_ms<?)"), "{turns}");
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

#[test]
fn every_short_message_is_stored_with_what_it_answers() {
    let (_dir, history) = temp_history();
    let db = history.db().unwrap();
    let (bot, agent) = ("recall-short-steer", "leon-short-steer");
    insert_bot(&db, bot, "Leon", agent);
    let asked = insert_launch(&db, "brochure", "c", "a", 1, agent, "Prepare the brochure.", T0);
    let said = "The brochure is laid out. I still need photographs for the cover.";
    insert_reply(&db, "brochure", "c", "a", 1, agent, said, T0 + MIN, Some(asked));
    let store = |text: &str, at_ms: i64| {
        let journal = task(&db, "a", agent, Some("steer"), text, at_ms);
        task_delivered(&db, journal, Some("steer"), "sent");
        own_episode(&db, journal).expect("stored")
    };
    // None of these holds a decision word.
    for (n, text) in ["Take the ones from the summer folder", "Weź te z folderu letniego", "the blue one"].into_iter().enumerate() {
        assert!(!ranking::is_decision(text), "{text}");
        let id = store(text, T0 + (2 + n as i64) * MIN);
        assert_eq!(body(&db, id), format!("Request:\n{text}\n\nAnswering:\n{said}"));
    }
    let long = "The delivery to the warehouse has to be planned again. ".repeat(6);
    let id = store(long.trim(), T0 + 9 * MIN);
    assert_eq!(body(&db, id), format!("Request:\n{}", long.trim()), "a longer message explains itself");

    // Its own words do not name the subject; what it answers does.
    let cmd = SearchCommand::parse_mcp(&json!({"query": "photographs for the brochure cover"})).unwrap();
    let hits = search::search_sync_on_db(&db, bot, &cmd, None, T0 + DAY).unwrap();
    assert!(hits.iter().any(|hit| hit.snippet.contains("summer folder")), "{hits:?}");
}

/// A text means `[1, 0]` as far as its words are about the harbour, so a long text dilutes it.
struct Harbour;

impl Embedder for Harbour {
    fn model(&self) -> &str { "harbour" }

    fn embed_batch<'a>(&'a self, texts: &'a [String], _: bool) -> EmbedFuture<'a> {
        Box::pin(async move {
            Ok(texts.iter().map(|text| {
                let all = text.split_whitespace().count().max(1) as f32;
                let share = text.matches("harbour").count() as f32 / all;
                vec![share, (1.0 - share * share).max(0.0).sqrt()]
            }).collect())
        })
    }
}

#[tokio::test]
async fn the_persons_own_words_have_a_vector_beside_a_long_reply() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let bot = "recall-own-words";
    let request = "Meet at the harbour, harbour gate";
    let (turn, report, whole) = {
        let db = history.db().unwrap();
        insert_bot(&db, bot, "Leon", "leon-own-words");
        let add = |origin: &str, body: &str, at_ms: i64| ingest::insert_episode(&db, bot, "turn_pair", None, None, Some(origin),
            at_ms, None, "Meeting", body, CAP).unwrap().unwrap();
        let reply = "Some unrelated sentence of a report. ".repeat(60);
        (add("user", &format!("Request:\n{request}\n\nReply:\n{reply}"), T0),
            add("system", &format!("Request:\n{request} again\n\nReply:\n{reply}"), T0 + 1),
            add("user", "Lunch is at noon today.", T0 + 2))
    };
    while embed::drain_one_batch(&history, &Harbour, 6, CAP).await.unwrap().has_more {}
    let own = |id: i64| -> Option<(i64, i64)> {
        history.db().unwrap().query_row("SELECT max(byte_start), max(byte_end) FROM bot_episode_chunks WHERE episode_id=?1 AND chunk_index=?2",
            params![id, embed::OWN_WORDS_CHUNK], |r| Ok(r.get::<_, Option<i64>>(0)?.zip(r.get::<_, Option<i64>>(1)?))).unwrap()
    };
    let (start, end) = own(turn).expect("a vector of the request");
    assert_eq!(&body(&history.db().unwrap(), turn)[start as usize..end as usize], request);
    assert_eq!((own(report), own(whole)), (None, None), "not for a report, and not twice for the same text");

    let cmd = SearchCommand::parse_mcp(&json!({"query": "where shall we see each other"})).unwrap();
    let look = || ids(&search::search_sync_on_db(&history.db().unwrap(), bot, &cmd, Some(&[1.0, 0.0]), T0 + DAY).unwrap());
    assert_eq!(look(), [turn]);

    // As an earlier version left it: the long reply hides the request.
    let vectors = || -> Vec<(i64, Vec<u8>)> {
        history.db().unwrap().prepare("SELECT chunk_index, vector FROM bot_episode_chunks WHERE episode_id=?1 ORDER BY chunk_index")
            .unwrap().query_map([turn], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    let complete = vectors();
    history.db().unwrap().execute("DELETE FROM bot_episode_chunks WHERE chunk_index=?1", [embed::OWN_WORDS_CHUNK]).unwrap();
    search::invalidate_bot_cache(bot);
    assert!(look().is_empty());

    // No room: the vector is left out, and no episode goes for it.
    let used = ingest::bot_storage_bytes(&history.db().unwrap(), bot).unwrap();
    let (stats, _) = embed::drain_own_words(&history, &Harbour, i64::MAX, 4, used).await.unwrap();
    assert_eq!((stats.chunks_embedded, own(turn)), (0, None));
    let (stats, next) = embed::drain_own_words(&history, &Harbour, i64::MAX, 4, CAP).await.unwrap();
    assert_eq!(stats.chunks_embedded, 1);
    assert_eq!(vectors(), complete, "beside the others, which stay");
    assert_eq!(look(), [turn], "in the resident index too");
    let (stats, next) = embed::drain_own_words(&history, &Harbour, next.expect("looked at some"), 4, CAP).await.unwrap();
    assert_eq!((stats.chunks_embedded, next), (0, None), "done");
    let left: i64 = history.db().unwrap().query_row("SELECT count(*) FROM bot_episodes WHERE embed_state='embedded'", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 3);
}

#[test]
fn a_search_answers_while_the_writer_is_held() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let _serial = runtime.block_on(embed_test_lock().lock());
    let (_dir, history) = temp_history();
    let id = {
        let db = history.db().unwrap();
        insert_bot(&db, "recall-writer", "Leon", "leon-writer");
        insert_launch(&db, "writer", "c", "a", 1, "leon-writer", "hi", history::now() - MIN);
        turn(&db, "recall-writer", "user", "Where is the ladder?", "The ladder is in the shed.", history::now() - MIN, [1.0, 0.0])
    };
    let cmd = SearchCommand::parse_mcp(&json!({"query": "ladder"})).unwrap();
    // Both locks at once: the mutex of the server's writer and SQLite's own.
    let writer = history.db().unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    let answer = runtime.block_on(bot_command_async_with_embedder(&history, "writer", cmd, Some(&Harbour))).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    assert!(answer.contains("in the shed"));
    let count = || -> i64 {
        history.read_snapshot(|db| db.query_row("SELECT count(*) FROM bot_episode_search_events", [], |r| r.get(0))).unwrap()
    };
    assert_eq!(count(), 0, "the log waits, the bot does not");
    writer.execute_batch("COMMIT").unwrap();
    drop(writer);
    wait_for_events(&history, 1);
    let (turns, seen): (i64, i64) = history.read_snapshot(|db| db.query_row(
        "SELECT (SELECT turn FROM bot_episode_search_events), (SELECT last_accessed_ms > created_ms FROM bot_episodes WHERE id=?1)",
        [id], |r| Ok((r.get(0)?, r.get(1)?)))).unwrap();
    assert_eq!((turns, seen), (1, 1));
}
