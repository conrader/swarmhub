//! The gates of hand-off #14351: secrets stay out on every way in, the older episodes get their own-words vectors
//! without a stop, a large noisy memory still gives the right episode, and measuring reads without a trace.
use super::tests::{embed_test_lock, insert_bot, insert_launch, insert_reply, temp_history, wait_for_events};
use super::*;
use crate::project_notes::embedder::{EmbedFuture, Embedder, encode_f16_le};
use rusqlite::params;
use std::time::Duration;

const CAP: usize = DEFAULT_MAX_BOT_STORAGE_BYTES;
const DAY: i64 = 86_400_000;

/// Made up. Put together here so that no scanner takes this file for a leak.
fn fake_key() -> String {
    format!("{}:{}", "00000000-aaaa-4bbb-8ccc-111111111111", "0123456789abcdef".repeat(2))
}

fn texts(db: &Connection) -> String {
    let all = |sql: &str| -> String { db.query_row(sql, [], |r| r.get::<_, Option<String>>(0)).unwrap().unwrap_or_default() };
    all("SELECT group_concat(title||' '||body, char(10)) FROM bot_episodes")
        + &all("SELECT group_concat(title||' '||body, char(10)) FROM bot_episodes_fts")
}

fn assert_no_secret(db: &Connection) {
    let all = texts(db);
    assert!(!all.contains("0123456789abcdef") && !all.contains("0000 again") && !all.contains("used 0000"), "{all}");
}

/// Puts text into a stored row the way an earlier version, which did not know the secret, left it.
fn as_before(db: &Connection, id: i64, title: &str, body: &str) {
    db.execute("UPDATE bot_episodes SET title=?2, body=?3, embed_state='embedded' WHERE id=?1", params![id, title, body]).unwrap();
    db.execute("DELETE FROM bot_episodes_fts WHERE rowid=?1", [id]).unwrap();
    db.execute("INSERT INTO bot_episodes_fts(rowid,bot_id,title,body) SELECT id,bot_id,title,body FROM bot_episodes WHERE id=?1", [id]).unwrap();
}

#[test]
fn secrets_stay_out_on_every_way_into_the_memory() {
    let (dir, history) = temp_history();
    let now = history::now();
    let key_text = format!("Use {} for the renders.", fake_key());
    let (key_body, code_body) = (
        format!("Request:\n{key_text}\n\nReply:\nThe renders run with the new account now."),
        "Request:\n0000 again\n\nReply:\nI used 0000 and the payment went through.",
    );
    {
        let db = history.db().unwrap();
        insert_bot(&db, "bot-op", "Operator", "op-1");
        for (n, said, reply) in [(1, key_text.as_str(), "The renders run with the new account now."),
            (2, "0000 again", "I used 0000 and the payment went through.")] {
            let (launch, address) = (format!("k{n}"), format!("a{n}"));
            let task = insert_launch(&db, &launch, "c", &address, n, "op-1", said, now - DAY + n);
            insert_reply(&db, &launch, "c", &address, n, "op-1", reply, now - DAY + n + 10, Some(task));
        }
        // The backfill reads the raw journal.
        assert_eq!(ingest::backfill_recent_days(&db, now, 14, None, false, CAP).unwrap().turn_pairs_inserted, 2);
        assert_no_secret(&db);
        assert!(texts(&db).contains("the payment went through"), "the rest of the turn stays");
    }
    let ids: Vec<i64> = {
        let db = history.db().unwrap();
        let mut stmt = db.prepare("SELECT id FROM bot_episodes ORDER BY id").unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    let spoil = |db: &Connection| {
        as_before(db, ids[0], &key_text, &key_body);
        as_before(db, ids[1], "0000 again", code_body);
    };

    // At start: rows of an earlier version, embedded and searchable.
    spoil(&history.db().unwrap());
    assert_eq!(repair::hide_stored_secrets(&history).unwrap(), 2);
    assert_no_secret(&history.db().unwrap());
    assert_eq!(repair::hide_stored_secrets(&history).unwrap(), 0, "nothing left to do");
    assert_eq!(ingest::backfill_beside_requests(&history, now, 14).unwrap(), 0, "the rows are still there, so nothing is read again");
    assert_no_secret(&history.db().unwrap());

    // The repair, its backup and its undo.
    let mut db = history.db().unwrap();
    spoil(&db);
    let mut backup = repair::open_backup(&dir.path().join("backup.sqlite3")).unwrap();
    let opts = repair::Options { batch: 1, pause: Duration::ZERO, max_pending: 1000, ..Default::default() };
    let report = repair::run(&mut db, Some(&mut backup), now, &opts).unwrap();
    assert_eq!(report.bots["Operator"].secrets_hidden, 2);
    assert_no_secret(&db);
    let kept: String = backup.query_row("SELECT group_concat(title||' '||body) FROM episodes", [], |r| r.get(0)).unwrap();
    assert!(!kept.contains("0123456789abcdef") && !kept.contains("0000"), "{kept}");
    // A backup from before the repair knew these secrets.
    backup.execute("UPDATE episodes SET title='0000 again', body=?1", [code_body]).unwrap();
    repair::undo(&mut db, &backup, &opts).unwrap();
    assert_no_secret(&db);
}

#[test]
fn the_start_hides_a_code_of_wait_code_and_leaves_years_and_message_numbers() {
    let (_dir, history) = temp_history();
    let said = "Request:\nSign in to the store for todo-7230\n\nReply:\nOn 9 December 2026";
    {
        let db = history.db().unwrap();
        insert_bot(&db, "bot-op", "Operator", "op-1");
        let id = ingest::insert_episode(&db, "bot-op", "turn_pair", None, None, Some("user"), 1000, None, "Sign in", "Request:\nSign in", CAP).unwrap().unwrap();
        as_before(&db, id, "Sign in", &format!("{said} `sb-mail wait-code` gave `000913`, see msg 12345."));
    }
    assert_eq!(repair::hide_stored_secrets(&history).unwrap(), 1);
    let db = history.db().unwrap();
    let body: String = db.query_row("SELECT body FROM bot_episodes", [], |r| r.get(0)).unwrap();
    assert_eq!(body, format!("{said} `sb-mail wait-code` gave `[secret hidden: passcode]`, see msg 12345."));
    assert!(!texts(&db).contains("000913"));
    drop(db);
    assert_eq!(repair::hide_stored_secrets(&history).unwrap(), 0);
}

struct Plane;

impl Embedder for Plane {
    fn model(&self) -> &str { "plane" }
    fn embed_batch<'a>(&'a self, texts: &'a [String], _: bool) -> EmbedFuture<'a> {
        Box::pin(async move { Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect()) })
    }
}

#[test]
fn a_new_episode_does_not_end_the_work_on_the_older_ones() {
    let mut backlog = embed::Backlog::new(0);
    assert_eq!(backlog.next(0, true), embed::Step::OwnWords(i64::MAX));
    backlog.own_words_done(Some(500));
    assert_eq!(backlog.next(1, true), embed::Step::New, "new ones first, and at once: the model is loaded");
    backlog.new_done(&embed::DrainStats { episodes_embedded: 1, chunks_embedded: 1, ..Default::default() });
    assert!(backlog.waiting(), "this is where the worker went to sleep for five minutes");
    assert!(matches!(embed::plan_worker_wait(0, backlog.waiting(), false), embed::WorkerWait::BacklogPace(d) if d <= Duration::from_millis(500)));
    assert_eq!(backlog.next(0, true), embed::Step::OwnWords(500), "and it goes on where it was");
    // A new episode that cannot be embedded does not block them either.
    assert_eq!(backlog.next(1, true), embed::Step::New);
    backlog.new_done(&embed::DrainStats::default());
    assert_eq!(backlog.next(1, true), embed::Step::OwnWords(500));
    backlog.own_words_done(None);
    assert!(!backlog.waiting());
    assert_eq!(backlog.next(1, true), embed::Step::Rest, "now a few new ones wait for more");
    assert_eq!(backlog.next(1, false), embed::Step::New);
}

#[tokio::test]
async fn every_older_episode_gets_its_own_words_vector_while_new_ones_arrive() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let add = |n: i64, state: &str| {
        let db = history.db().unwrap();
        let body = format!("Request:\nPlease look at garden number {n}\n\nReply:\nThe garden {n} is watered and the gate is closed.");
        let id = ingest::insert_episode(&db, "own", "turn_pair", None, None, Some("user"), n, None, &format!("garden {n}"), &body, CAP).unwrap().unwrap();
        db.execute("UPDATE bot_episodes SET embed_state=?2 WHERE id=?1", params![id, state]).unwrap();
    };
    insert_bot(&history.db().unwrap(), "own", "Leon", "leon-own");
    (0..50).for_each(|n| add(n, "embedded"));
    let mut backlog = embed::Backlog::new(0);
    let mut rounds = 0;
    while backlog.waiting() {
        rounds += 1;
        assert!(rounds < 60, "{backlog:?}");
        if rounds % 3 == 0 && rounds <= 15 {
            add(1000 + rounds, "pending");
        }
        let done = embed::work_once(&history, &Plane, &mut backlog, true, CAP).await;
        assert!(!done.failed);
    }
    let db = history.db().unwrap();
    let count = |sql: &str| -> i64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM bot_episode_chunks WHERE chunk_index=-1"), 55, "50 older and 5 new ones");
    assert_eq!(count("SELECT count(*) FROM bot_episodes WHERE embed_state='pending'"), 0);
}

fn close_by(similarity: f32) -> Vec<u8> {
    encode_f16_le(&[similarity, (1.0 - similarity * similarity).sqrt()])
}

/// `whole`: how close the episode is to every query below. `own`: the same of the person's words alone.
fn stored(db: &Connection, origin: &str, said: &str, reply: &str, at_ms: i64, whole: f32, own: Option<f32>) -> i64 {
    let body = format!("Request:\n{said}\n\nReply:\n{reply}");
    let id = ingest::insert_episode(db, "large", "turn_pair", None, None, Some(origin), at_ms, None, said, &body, 1 << 30).unwrap().unwrap();
    for (index, similarity) in [(0, Some(whole)), (-1, own)] {
        if let Some(similarity) = similarity {
            db.execute("INSERT INTO bot_episode_chunks VALUES(?1,'large',?2,0,9,'h','m',2,?3)", params![id, index, close_by(similarity)]).unwrap();
        }
    }
    db.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
    id
}

#[test]
fn a_large_noisy_memory_still_gives_what_the_person_said() {
    let (_dir, history) = temp_history();
    let mut guard = history.db().unwrap();
    insert_bot(&guard, "large", "SwarmHub", "swarmhub-large");
    let now = 1_798_000_000_000;
    let db = guard.transaction().unwrap();
    // Reports closer in meaning than the right episode, each with a name the question has too.
    for n in 0..900 {
        stored(&db, "system", &format!("Bot report {n}"), &format!("Konrad gets the summary of run {n}, all checks passed."),
            now - n * 60_000, 0.99 - 0.00005 * n as f32, None);
    }
    // Turns of the person where only the long reply of the bot is close.
    for n in 0..45 {
        stored(&db, "user", &format!("Next step {n} please"), &format!("Done with step {n}, the page is ready."), now - n * 60_000, 0.95, Some(0.4));
    }
    let right = stored(&db, "user", "Take the spare machine for speech, hardly anything runs there.", "Noted, moved it.", now - 12 * DAY, 0.6, Some(0.93));
    let exact = stored(&db, "user", "Invoice FV-2217 goes to Berlin", "Sent it there.", now - 20 * DAY, 0.2, Some(0.2));
    let find = |query: &str| {
        search::invalidate_bot_cache("large");
        let cmd = SearchCommand::parse_mcp(&json!({"query": query})).unwrap();
        let started = std::time::Instant::now();
        let hits = search::search_sync_on_db(&db, "large", &cmd, Some(&[1.0, 0.0]), now).unwrap();
        eprintln!("{query}: {} ms", started.elapsed().as_millis());
        hits.iter().map(|hit| hit.episode_id).collect::<Vec<_>>()
    };
    // Another language: the only word in common with anything is the name, and that is in 900 reports.
    let hits = find("Gdzie Konrad kazał uruchomić rozpoznawanie mowy?");
    assert_eq!(hits.first(), Some(&right), "{hits:?}");
    // Exact words still win, old and far in meaning as the episode is.
    let hits = find("invoice FV-2217 Berlin");
    assert_eq!(hits.first(), Some(&exact), "{hits:?}");
}

#[test]
fn a_bot_without_memory_can_measure_another_ones_and_leaves_no_trace() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let _serial = rt.block_on(embed_test_lock().lock());
    let (_dir, history) = temp_history();
    let id = {
        let db = history.db().unwrap();
        insert_bot(&db, "bot-leon", "Leon", "leon-1");
        insert_bot(&db, "bot-eff", "Swarm Efficiency", "eff-1");
        insert_launch(&db, "eff-key", "c", "a", 1, "eff-1", "Measure it", history::now() - 1000);
        ingest::insert_episode(&db, "bot-leon", "turn_pair", None, None, Some("user"), 1000, None, "Gummies first",
            "Request:\nGummies first\n\nReply:\nGummies come first then.", CAP).unwrap().unwrap()
    };
    let state = || -> (i64, String) {
        history.db().unwrap().query_row("SELECT last_accessed_ms, embed_state FROM bot_episodes WHERE id=?1", [id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    };
    let before = state();
    let ask = |key: &str, bot: Option<&str>| {
        let mut args = vec!["--query", "gummies"];
        if let Some(bot) = bot {
            args.extend(["--bot", bot]);
        }
        let cmd = parse_search_cli_args(args.into_iter().map(Into::into)).unwrap();
        rt.block_on(bot_command_async_with_embedder(&history, key, cmd, None))
    };
    for (n, name) in ["leon", "BOT-LEON"].into_iter().enumerate() {
        let found: Value = serde_json::from_str(&ask("eff-key", Some(name)).unwrap()).unwrap();
        assert_eq!((found["hits"][0]["episode_id"].as_i64(), found["meta"]["bot_id"].as_str()), (Some(id), Some("bot-leon")));
        assert!(found["meta"]["read_only"]["server_elapsed_ms"].is_u64() && found["meta"]["read_only"]["embed_ms"].is_u64());
        wait_for_events(&history, n as i64 + 1);
    }
    let event: (String, String, i64, i64) = history.db().unwrap().query_row(
        "SELECT bot_id, reader_bot_id, hit_count, total_latency_ms FROM bot_episode_search_events ORDER BY id DESC LIMIT 1", [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
    assert_eq!((event.0.as_str(), event.1.as_str(), event.2), ("bot-leon", "bot-eff", 1));
    assert_eq!(state(), before, "the search does not count as a use");

    assert_eq!(ask("no-such-key", Some("Leon")).unwrap_err(), UNKNOWN_BOT_ERR);
    assert_eq!(ask("eff-key", Some("Swarm Efficiency")).unwrap_err(), TARGET_NOT_PILOT_ERR);
    assert_eq!(ask("eff-key", Some("Nobody")).unwrap_err(), NO_SUCH_BOT_ERR);
    assert_eq!(ask("eff-key", None).unwrap_err(), NOT_PILOT_ERR);
    assert!(parse_search_cli_args(["--query", "x", "--bot"].into_iter().map(Into::into)).is_err());
    assert!(SearchCommand::parse_mcp(&json!({"query": "x", "bot": "Leon"})).is_err(), "the tool stays with the caller's own memory");
}

#[tokio::test]
async fn startup_backfill_does_not_block_embedding_and_wakes_idle_worker() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let ep_id = {
        let db = history.db().unwrap();
        insert_bot(&db, "bot-leon", "Leon", "leon-1");
        ingest::insert_episode(
            &db,
            "bot-leon",
            "turn_pair",
            None,
            None,
            Some("user"),
            1000,
            None,
            "Pending startup episode",
            "Request:\nCheck deploy status\n\nReply:\nDeploy is green and healthy.",
            CAP,
        )
        .unwrap()
        .unwrap()
    };

    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let started_tx = started.clone();
    let release_rx = release.clone();

    let mut backlog = tokio::time::timeout(
        Duration::from_secs(2),
        embed::prepare_worker_after_repairs(&history, move || async move {
            started_tx.notify_one();
            release_rx.notified().await;
        }),
    )
    .await
    .expect("startup backfill must not block worker initialization");

    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("startup backfill task should start running");

    let done = tokio::time::timeout(
        Duration::from_secs(2),
        embed::work_once(&history, &Plane, &mut backlog, true, CAP),
    )
    .await
    .expect("embedding must not block behind backfill");
    assert!(!done.failed);
    assert!(done.flushed);

    let state: String = history
        .db()
        .unwrap()
        .query_row("SELECT embed_state FROM bot_episodes WHERE id = ?1", [ep_id], |r| r.get(0))
        .unwrap();
    assert_eq!(state, "embedded");

    let _ = tokio::time::timeout(Duration::from_millis(5), embed::worker_notify().notified()).await;
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), embed::worker_notify().notified())
        .await
        .expect("startup backfill completion should notify worker_notify()");
}
