//! Index cards (`cards`): no secret reaches the model, one message at a time, searches first, and everything works without it.
use super::cards::{self, Cards, HttpWriter, Round, WriteFuture, Writer};
use super::embed::ForegroundQueryGuard;
use super::tests::{embed_test_lock, insert_bot, insert_launch, insert_reply, temp_history};
use super::*;
use crate::project_notes::embedder::{EmbedError, EmbedFuture, Embedder, encode_f16_le};
use rusqlite::params;
use std::{sync::Mutex, time::Duration};

const CAP: usize = DEFAULT_MAX_BOT_STORAGE_BYTES;
const CARD: &str = "EN: The person wants the berth in the north harbour.\nPL: Osoba chce miejsce w porcie.\nQ-EN: Where do we moor?\nQ-PL: Gdzie cumujemy?";

/// Made up. Put together here so that no scanner takes this file for a leak.
fn fake_key() -> String {
    format!("{}:{}", "00000000-aaaa-4bbb-8ccc-111111111111", "0123456789abcdef".repeat(2))
}

/// The same vector for every text: only words tell the episodes apart.
struct Flat;

impl Embedder for Flat {
    fn model(&self) -> &str { "flat" }
    fn embed_batch<'a>(&'a self, texts: &'a [String], _: bool) -> EmbedFuture<'a> {
        Box::pin(async move { Ok(vec![vec![1.0, 0.0]; texts.len()]) })
    }
}

/// Gives the same answer to everything and keeps what it was asked. No answer: it never comes back.
struct Clerk {
    answer: Option<Result<&'static str, EmbedError>>,
    asked: Mutex<Vec<String>>,
}

impl Clerk {
    fn new(answer: Option<Result<&'static str, EmbedError>>) -> Self {
        Self { answer, asked: Mutex::new(Vec::new()) }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl Writer for Clerk {
    fn model(&self) -> &str { "clerk" }
    fn write<'a>(&'a self, request: &'a str) -> WriteFuture<'a> {
        self.asked.lock().unwrap().push(request.to_owned());
        Box::pin(async move {
            match self.answer.clone() {
                Some(answer) => answer.map(str::to_owned),
                None => std::future::pending().await,
            }
        })
    }
}

/// An embedded episode.
fn episode(db: &Connection, bot: &str, task: Option<i64>, origin: &str, said: &str, reply: &str) -> i64 {
    let id = ingest::insert_episode(db, bot, "turn_pair", None, task, Some(origin), history::now(), None, said,
        &format!("Request:\n{said}\n\nReply:\n{reply}"), CAP).unwrap().unwrap();
    db.execute("INSERT INTO bot_episode_chunks VALUES(?1,?2,0,0,9,'h','flat',2,?3)", params![id, bot, encode_f16_le(&[1.0, 0.0])]).unwrap();
    db.execute("UPDATE bot_episodes SET embed_state='embedded' WHERE id=?1", [id]).unwrap();
    id
}

fn with_card(history: &History) -> Vec<i64> {
    let db = history.db().unwrap();
    let mut stmt = db.prepare("SELECT episode_id FROM bot_episode_cards ORDER BY episode_id").unwrap();
    stmt.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

/// The episodes whose full-text row holds a word.
fn found(history: &History, word: &str) -> Vec<i64> {
    let db = history.db().unwrap();
    let mut stmt = db.prepare("SELECT rowid FROM bot_episodes_fts WHERE bot_episodes_fts MATCH ?1 ORDER BY rowid").unwrap();
    stmt.query_map([format!("\"{word}\"")], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

/// Goes on until nothing is left to look at.
async fn all_rounds(cards: &mut Cards, history: &History, writer: &Clerk) {
    for _ in 0..50 {
        if !cards.waiting() {
            return;
        }
        cards.work_once(history, writer).await;
    }
    panic!("no end: {cards:?}");
}

#[test]
fn no_secret_reaches_the_model() {
    let key = fake_key();
    // Whole texts are looked at: at the cut only half of this key would be left, and half a key looks like nothing.
    for shift in 0..60 {
        let before = format!("{} {key} {}", "a".repeat(140 + shift), "The renders run again. ".repeat(40));
        let request = cards::request("Renders", &format!("use {key} for it"), &before, &format!("I use {key} now.")).unwrap();
        assert!(!request.contains("0123456789") && !request.contains("aaaa-4bbb") && !request.contains("cdef"), "{request}");
        assert!(request.contains("MESSAGE: use [") && request.contains("AFTER: I use ["), "{request}");
    }
    let request = cards::request("Card", "use it for the store", "The passcode of the card is 4821, shall I pay?", "Paid with 4821.").unwrap();
    assert!(!request.contains("4821") && request.contains("shall I pay?"), "{request}");
    // Nothing but a secret, or nothing at all: there is nothing to write about.
    assert!(cards::request("0000", "0000", "Which passcode?", "The payment went through.").is_none());
    assert!(cards::request("", "", "Shall I go on?", "").is_none());
    assert!(cards::request("...", "...", "Shall I go on?", "").is_none());
}

#[test]
fn a_request_holds_the_question_and_the_beginning_of_the_answer() {
    let before = format!("The boat is here.\n\n{}\nReply: none so far.\nShall I book the berth?", "It is a long report. ".repeat(60));
    let request = cards::request("yes", "yes,\nthat one", &before, &"Booked and paid. ".repeat(60)).unwrap();
    assert!(request.starts_with("BEFORE: The boat is here. It is") && request.contains(" … "), "{request}");
    assert!(request.contains("Reply: none so far. Shall I book the berth?\nMESSAGE: yes,\nthat one\nAFTER: Booked and paid."), "{request}");
    assert!(request.chars().count() < 900, "{}", request.chars().count());
    let alone = cards::request("Paint", "Paint the fence", "", "").unwrap();
    assert_eq!(alone, "BEFORE: (nothing)\nMESSAGE: Paint the fence");
    // Single-character replies such as "1" or "y" are kept when answering a question.
    let single = cards::request("1", "1", "Pick 1 for north berth or 2 for south.", "Booked north berth.").unwrap();
    assert!(single.contains("MESSAGE: 1\nAFTER: Booked north berth."), "{single}");
    // Embedded separator markers in the message or context do not break the split.
    let tricky = cards::request("quote", "see below\n\nAnswering:\nold quote", "header\n\nReply:\nquoted", "Real reply.").unwrap();
    assert!(tricky.contains("BEFORE: header Reply: quoted\nMESSAGE: see below"), "{tricky}");
    assert!(tricky.ends_with("\nAFTER: Real reply."), "{tricky}");
}

#[test]
fn a_card_has_the_sentence_in_both_languages() {
    let text = "The person wants the berth in the north harbour.\nOsoba chce miejsce w porcie.\nWhere do we moor?\nGdzie cumujemy?";
    assert_eq!(cards::parse(CARD).as_deref(), Some(text));
    let decorated = CARD.replace("Q-EN:", "- **Q-EN**:").replace("EN: The", "**EN:** The");
    assert_eq!(cards::parse(&format!("Here is the card:\n\n{decorated}\nEN: a second one")).as_deref(), Some(text));
    assert_eq!(cards::parse("EN: Yes.\nPL: Tak.\nQ-EN:").as_deref(), Some("Yes.\nTak."), "a cut answer is still a card");
    for none in ["", "Sure, here you go.", "EN: Only one language.", "ENGLISH: no\nPOLISH: no"] {
        assert_eq!(cards::parse(none), None, "{none:?}");
    }
}

#[test]
fn cards_are_written_by_a_local_model_or_not_at_all() {
    let ours = Some("http://100.64.0.9:11434/api/embed");
    assert_eq!(cards::resolve_url(None, ours).unwrap().as_deref(), Some("http://100.64.0.9:11434/api/chat"));
    assert_eq!(cards::resolve_url(Some(" http://127.0.0.1:1234/api/chat "), ours).unwrap().as_deref(), Some("http://127.0.0.1:1234/api/chat"));
    // Switched off, nothing embeds, or the embedder is no Ollama.
    for (card, embedder) in [(Some("off"), ours), (None, None), (None, Some("http://127.0.0.1:8080/v1/embeddings"))] {
        assert_eq!(cards::resolve_url(card, embedder), Ok(None));
    }
    for cloud in ["https://api.openai.com/v1/chat/completions", "http://8.8.8.8/api/chat", "file:///etc/hosts"] {
        assert!(cards::resolve_url(Some(cloud), ours).is_err(), "{cloud}");
    }
    assert_eq!(cards::resolve_model(None).as_deref(), Some(cards::DEFAULT_MODEL));
    assert_eq!((cards::resolve_model(Some("Off")), cards::resolve_model(Some("other:1b")).as_deref()), (None, Some("other:1b")));

    let payload = HttpWriter::new("http://127.0.0.1:1/api/chat".into(), "other:1b".into()).unwrap().payload("MESSAGE: hi");
    assert_eq!((&payload["model"], &payload["stream"]), (&json!("other:1b"), &json!(false)));
    assert!(payload.get("keep_alive").is_none(), "the Ollama server decides that");
    let messages = payload["messages"].as_array().unwrap();
    assert_eq!((messages.len(), &messages[messages.len() - 1]["content"]), (8, &json!("MESSAGE: hi")));
    // The examples in the prompt are cards themselves.
    for example in messages.iter().filter(|message| message["role"] == "assistant") {
        assert_eq!(cards::parse(example["content"].as_str().unwrap()).unwrap().lines().count(), 4);
    }
}

#[tokio::test]
async fn a_short_yes_is_found_by_what_it_answered() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let (bot, agent, now) = ("cards-flow", "leon-cards", history::now());
    let (first, second, report, other) = {
        let db = history.db().unwrap();
        insert_bot(&db, bot, "Leon", agent);
        insert_launch(&db, "k0", "c", "a0", 1, agent, "check the harbour", now - 3000);
        insert_reply(&db, "k0", "c", "a0", 1, agent, "Shall I book the berth in the north harbour?", now - 2000, None);
        let task = insert_launch(&db, "k1", "c", "a1", 2, agent, "yes, that one", now - 1000);
        // Two replies answered it, so it stands in two episodes.
        (episode(&db, bot, Some(task), "user", "yes, that one", "Booked."),
            episode(&db, bot, Some(task), "user", "yes, that one", "The berth is paid as well."),
            episode(&db, bot, None, "system", "nightly report", "All is quiet."),
            episode(&db, bot, None, "user", "paint the fence green", "Painted."))
    };
    let cmd = SearchCommand::parse_mcp(&json!({"query": "Gdzie cumujemy?"})).unwrap();
    let look = || -> Vec<i64> {
        search::search_sync_on_db(&history.db().unwrap(), bot, &cmd, None, now).unwrap().iter().map(|hit| hit.episode_id).collect()
    };
    assert!(look().is_empty(), "no episode has these words");

    let clerk = Clerk::new(Some(Ok(CARD)));
    let mut cards = Cards::new();
    all_rounds(&mut cards, &history, &clerk).await;
    assert_eq!(with_card(&history), [first, second, other], "not for the report {report}");
    let asked = clerk.asked();
    assert_eq!(asked.len(), 2, "one card for both episodes of the same message: {asked:?}");
    assert!(asked[0].contains("MESSAGE: paint the fence green"), "newest first: {asked:?}");
    assert!(asked[1].starts_with("BEFORE: Shall I book the berth in the north harbour?\nMESSAGE: yes, that one\nAFTER: The berth"), "{asked:?}");
    let hits = look();
    assert!(hits.contains(&first) && hits.contains(&second) && !hits.contains(&report), "{hits:?}");
    // The words of the episode are still there, and its text does not show the card.
    assert_eq!((found(&history, "painted"), found(&history, "paid")), (vec![other], vec![second]));
    let shown: i64 = history.db().unwrap().query_row("SELECT count(*) FROM bot_episodes WHERE body LIKE '%cumujemy%'", [], |r| r.get(0)).unwrap();
    assert_eq!(shown, 0);

    // A new episode comes first, and nothing is written twice.
    let new = episode(&history.db().unwrap(), bot, None, "user", "sell the old sail", "Sold.");
    assert!(!cards.waiting());
    cards.look_again();
    all_rounds(&mut cards, &history, &clerk).await;
    assert_eq!((with_card(&history), clerk.asked().len()), (vec![first, second, other, new], 3));
    let status = ingest::status_report(&history.db().unwrap(), Some(bot)).unwrap();
    assert_eq!((status[0].cards, status[0].chunks_total), (4, 5), "a card is no vector");

    // After an update, cards of an earlier format are written again.
    history.db().unwrap().execute("UPDATE bot_episode_cards SET format='card-0' WHERE episode_id=?1", [new]).unwrap();
    all_rounds(&mut Cards::new(), &history, &Clerk::new(Some(Ok("EN: Sell the canvas.\nPL: Sprzedaj płótno.")))).await;
    assert_eq!((found(&history, "canvas"), found(&history, "plotno")), (vec![new], vec![new]));
    assert!(!found(&history, "cumujemy").contains(&new) && found(&history, "sail") == [new], "in the place of the old one");
}

#[tokio::test]
async fn a_card_goes_when_its_episode_changes_and_brings_no_secret_in() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let bot = "cards-secret";
    let id = {
        let db = history.db().unwrap();
        insert_bot(&db, bot, "Leon", "leon-secret");
        episode(&db, bot, None, "user", "paint the fence green", "Painted.")
    };
    // A model that makes up a key. The gate looks at what it wrote as well.
    let answer: &'static str = Box::leak(format!("EN: Use {} for the harbour.\nPL: Osoba maluje.", fake_key()).into_boxed_str());
    let mut cards = Cards::new();
    all_rounds(&mut cards, &history, &Clerk::new(Some(Ok(answer)))).await;
    assert_eq!((with_card(&history), found(&history, "harbour")), (vec![id], vec![id]));
    assert!(found(&history, &"0123456789abcdef".repeat(2)).is_empty());

    // The gate learned a new kind of secret: the old text leaves the index, and with it the card about it.
    history.db().unwrap().execute("UPDATE bot_episodes SET body=?2 WHERE id=?1",
        params![id, format!("Request:\npaint the fence with {}\n\nReply:\nPainted.", fake_key())]).unwrap();
    assert_eq!(repair::hide_stored_secrets(&history).unwrap(), 1);
    assert!(with_card(&history).is_empty() && found(&history, "harbour").is_empty());
    // Not before its new text is embedded, which is also what clears it.
    let clerk = Clerk::new(Some(Ok(CARD)));
    cards.look_again();
    all_rounds(&mut cards, &history, &clerk).await;
    assert!(clerk.asked().is_empty());
    assert_eq!(embed::drain_one_batch(&history, &Flat, 6, CAP).await.unwrap().episodes_embedded, 1);
    cards.look_again();
    all_rounds(&mut cards, &history, &clerk).await;
    assert_eq!((with_card(&history), clerk.asked().len()), (vec![id], 1));
    assert!(!clerk.asked()[0].contains("0123456789"), "{:?}", clerk.asked());

    // With the episode goes its card.
    history.db().unwrap().execute("DELETE FROM bot_episodes WHERE id=?1", [id]).unwrap();
    assert!(with_card(&history).is_empty() && found(&history, "cumujemy").is_empty());
}

#[tokio::test]
async fn without_the_model_everything_else_goes_on() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let bot = "cards-none";
    let id = {
        let db = history.db().unwrap();
        insert_bot(&db, bot, "Leon", "leon-none");
        episode(&db, bot, None, "user", "paint the fence green", "Painted.")
    };
    let missing = Clerk::new(Some(Err(EmbedError::Unavailable("HTTP 404".into()))));
    let mut cards = Cards::new();
    assert_eq!(cards.work_once(&history, &missing).await, Round::Failed);
    cards.look_again();
    assert!(!cards.waiting(), "a new episode does not make it ask again at once");
    assert_eq!(cards.work_once(&history, &missing).await, Round::Nothing);
    assert_eq!(missing.asked().len(), 1);
    // The next vectors do not wait for the model, and neither does a search.
    ingest::insert_episode(&history.db().unwrap(), bot, "turn_pair", None, None, Some("user"), history::now(), None, "sail",
        "Request:\nsell the old sail\n\nReply:\nSold.", CAP).unwrap().unwrap();
    assert_eq!(embed::drain_one_batch(&history, &Flat, 6, CAP).await.unwrap().episodes_embedded, 1);
    let cmd = SearchCommand::parse_mcp(&json!({"query": "fence"})).unwrap();
    let hits = search::search_for_bot(&history, bot, &cmd, Some(&Flat), history::now()).await.unwrap();
    assert!(hits.meta.degraded.is_empty() && hits.hits.iter().any(|hit| hit.episode_id == id), "{hits:?}");

    // An answer that is no card is not asked for again.
    let chatty = Clerk::new(Some(Ok("Sure, here you go.")));
    let mut cards = Cards::new();
    all_rounds(&mut cards, &history, &chatty).await;
    cards.look_again();
    all_rounds(&mut cards, &history, &chatty).await;
    assert_eq!((chatty.asked().len(), with_card(&history).len()), (2, 0));

    // The command line can open a database that no server of this version has started with.
    let db = history.db().unwrap();
    db.execute_batch("DROP TABLE bot_episode_cards").unwrap();
    assert_eq!(ingest::status_report(&db, Some(bot)).unwrap()[0].cards, 0);
    cards::forget(&db, id).unwrap();
}

#[tokio::test]
async fn a_search_stops_the_writing_of_a_card() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let id = {
        let db = history.db().unwrap();
        insert_bot(&db, "cards-yield", "Leon", "leon-yield");
        episode(&db, "cards-yield", None, "user", "paint the fence green", "Painted.")
    };
    let slow = Clerk::new(None);
    let mut cards = Cards::new();
    let search = async {
        while slow.asked().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let _guard = ForegroundQueryGuard::enter();
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let writing = async { tokio::time::timeout(Duration::from_secs(20), cards.work_once(&history, &slow)).await };
    let (round, ()) = tokio::join!(writing, search);
    assert_eq!(round.expect("it does not wait for the model"), Round::Yielded);
    // The same message is tried again afterwards.
    assert!(cards.waiting());
    all_rounds(&mut cards, &history, &Clerk::new(Some(Ok(CARD)))).await;
    assert_eq!(with_card(&history), [id]);
}

#[tokio::test]
async fn separate_short_turns_do_not_reuse_twins_and_reply_split_ignores_inline_reply() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let bot = "cards-twins";
    let (turn_a, turn_b, inline_reply) = {
        let db = history.db().unwrap();
        insert_bot(&db, bot, "Leon", "leon-twins");
        // Two unrelated "yes" turns with different AFTER replies (and no shared source_task_id).
        let a = episode(&db, bot, None, "user", "yes", "Booked the berth.");
        let b = episode(&db, bot, None, "user", "yes", "Sent the invoice.");
        // A message whose request contains "\nReply: none so far." before the real "\n\nReply:\n".
        let c = episode(&db, bot, None, "user", "check status\nReply: none so far.", "Status is green.");
        (a, b, c)
    };
    let clerk = Clerk::new(Some(Ok(CARD)));
    let mut cards = Cards::new();
    all_rounds(&mut cards, &history, &clerk).await;
    assert_eq!(with_card(&history), [turn_a, turn_b, inline_reply]);
    let asked = clerk.asked();
    assert_eq!(asked.len(), 3, "distinct turns must not reuse each other's card: {asked:?}");
    assert!(asked[0].ends_with("\nAFTER: Status is green."), "split on \\n\\nReply:\\n only: {}", asked[0]);
    assert!(asked[1].ends_with("\nAFTER: Sent the invoice."), "{}", asked[1]);
    assert!(asked[2].ends_with("\nAFTER: Booked the berth."), "{}", asked[2]);
}

#[tokio::test]
async fn timeout_skips_slow_episode_and_stale_body_hash_does_not_store() {
    let _serial = embed_test_lock().lock().await;
    let (_dir, history) = temp_history();
    let bot = "cards-timeout";
    let id = {
        let db = history.db().unwrap();
        insert_bot(&db, bot, "Leon", "leon-timeout");
        episode(&db, bot, None, "user", "paint the fence green", "Painted.")
    };
    // Timeout skips the slow episode and enters backoff.
    let timeout = Clerk::new(Some(Err(EmbedError::Timeout)));
    let mut cards = Cards::new();
    assert_eq!(cards.work_once(&history, &timeout).await, Round::Failed);
    assert!(!cards.waiting());
    assert!(with_card(&history).is_empty());

    // A body_hash change while the writer is running causes store() to skip writing the stale card.
    struct MutatingWriter {
        history: History,
        id: i64,
    }
    impl Writer for MutatingWriter {
        fn model(&self) -> &str { "mutating" }
        fn write<'a>(&'a self, _: &'a str) -> WriteFuture<'a> {
            self.history.db().unwrap().execute("UPDATE bot_episodes SET body_hash='changed' WHERE id=?1", [self.id]).unwrap();
            Box::pin(async { Ok(CARD.to_owned()) })
        }
    }
    let mut fresh = Cards::new();
    let round = fresh.work_once(&history, &MutatingWriter { history: history.clone(), id }).await;
    assert_eq!(round, Round::Nothing);
    assert!(with_card(&history).is_empty());
}
