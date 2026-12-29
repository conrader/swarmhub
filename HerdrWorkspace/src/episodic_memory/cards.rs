//! Index cards for what the person said, written by a small local model while nothing else is to do.
//!
//! "And I don't want the other ones left out" shares no word with "may we skip some of the unfinished branches?": the
//! message is a few words in one language, the question is asked weeks later in another. A card says the same in full
//! sentences, in English and in Polish, with what "it" or "yes" stood for, and names a question that the message answers.
//! Its words go into the full-text index behind those of the episode (`ingest::index_text`), so a search reads the same
//! rows as before and never waits for the model. The card itself is not kept.
//!
//! - All text passes the secret gate of `ingest` before it leaves the process, whole and before anything is cut.
//! - The model is a local one: the address passes the same check as the embedder's.
//! - Without the model there are no cards and everything else goes on: the search, new episodes, their vectors.
//! - One message at a time, newest first, and a search that comes in stops the writing.
//!
//! In a replay of 80 real questions the words found 65 instead of 62, and lost none of the questions about what a bot
//! had reported. A vector of the card as one more way to search lost eight of 19 of those, so there is none.

use super::{embed, ingest, is_allowed_local_or_tailscale_url, ranking::Voice, search, steers};
use crate::{history::History, project_notes::embedder::EmbedError};
use regex::Regex;
use reqwest::header::CONTENT_TYPE;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    pin::Pin,
    sync::{LazyLock, OnceLock},
    time::Duration,
};
use tokio::time::Instant;

/// Gemma 3 4B without its image part, 2.5 GB. In a replay smaller models mixed up who said what.
pub(super) const DEFAULT_MODEL: &str = "hf.co/MaziyarPanahi/gemma-3-4b-it-GGUF:Q4_K_M";
/// Another model of the same Ollama, or `off`.
const ENV_MODEL: &str = "SWARMHUB_EPISODIC_CARD_MODEL";
/// An Ollama `/api/chat` address, or `off`. Without it: the Ollama that embeds.
const ENV_URL: &str = "SWARMHUB_EPISODIC_CARD_URL";
/// Another number here writes every card again. For another prompt, and when the secret gate learns a new kind of secret.
const FORMAT: &str = "card-1";
/// Loading the model takes a few seconds and a card about four.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_SAID_CHARS: usize = 800;
const MAX_BEFORE_CHARS: usize = 500;
const MAX_AFTER_CHARS: usize = 300;
const MAX_LINE_CHARS: usize = 600;
/// How many episodes are looked at for one card.
const LOOK: i64 = 40;
/// A message that several replies answered has several episodes, stored close together. One card does for all of them.
const TWINS_KEPT: usize = 16;

/// Which episodes have a card, and from which model. Created at every start like `INDEXES`, so an older server can still
/// open the database: it leaves the cards alone.
pub(super) const TABLE: &str = "CREATE TABLE IF NOT EXISTS bot_episode_cards(
         episode_id INTEGER PRIMARY KEY REFERENCES bot_episodes(id) ON DELETE CASCADE,
         format TEXT NOT NULL,
         model TEXT NOT NULL
     );";

const RULES: &str = r#"You write index cards for short chat messages, so that each message can be found later by somebody who remembers only its meaning.
A person writes to an assistant, in Polish or in English. You get what the assistant said BEFORE, the MESSAGE of the person, and sometimes what the assistant said AFTER.
The card is only about the MESSAGE: what the person decided, asked for, explained or complained about. BEFORE and AFTER only tell what "it", "yes" or "the second one" means.
Name the subject in plain everyday words, also when the message uses a nickname, slang or a product name. Never add facts.
Write exactly four lines:
EN: one or two sentences in English
PL: the same in Polish
Q-EN: a question somebody could ask later that the message answers, in other words
Q-PL: another such question, in Polish"#;

/// Invented examples: a request and the card for it.
const EXAMPLES: &[(&str, &str)] = &[
    (
        "BEFORE: The oven repair costs 900 PLN, a new oven 4,200 PLN. Which one should I order?\nMESSAGE: naprawiamy, nowy dopiero po swietach\nAFTER: I booked the repair for Tuesday.",
        "EN: The person wants the broken oven repaired now for 900 PLN and a new oven bought only after the holidays.\nPL: Osoba chce teraz naprawić zepsuty piec za 900 zł, a nowy piec kupić dopiero po świętach.\nQ-EN: Should we fix the bakery equipment or replace it?\nQ-PL: Kiedy możemy kupić nowe urządzenie do pieczenia?",
    ),
    (
        "BEFORE: All 14 pupils are on the list. The bus leaves at 8:00.\nMESSAGE: dont forget the ones from the other class, they come too",
        "EN: The person says the pupils of the other class are also going on the school trip and must not be left off the list.\nPL: Osoba mówi, że uczniowie z drugiej klasy też jadą na wycieczkę i nie wolno ich pominąć na liście.\nQ-EN: Can we leave some of the children out of the trip?\nQ-PL: Kto jeszcze ma jechać autobusem?",
    ),
    (
        "BEFORE: The hotel in Lisbon is booked.\nMESSAGE: ta karta firmowa jest po to zeby nie placic prowizji za waluty",
        "EN: The person explains that the company card is used to avoid paying currency conversion fees.\nPL: Osoba wyjaśnia, że kartą firmową płaci się po to, żeby uniknąć opłat za przewalutowanie.\nQ-EN: Why do we pay for foreign bookings with the business card?\nQ-PL: Jaki jest powód używania służbowej karty za granicą?",
    ),
];

const LINES: [&str; 4] = ["EN", "PL", "Q-EN", "Q-PL"];

/// What the secret gate leaves in the place of a secret.
static HIDDEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\[[^\]\n]*(?:hidden|redacted)[^\]\n]*\]").unwrap());

pub(super) type WriteFuture<'a> = Pin<Box<dyn Future<Output = Result<String, EmbedError>> + Send + 'a>>;

/// Whoever writes the cards. The text it gets has passed the secret gate.
pub(super) trait Writer: Send + Sync {
    fn model(&self) -> &str;
    fn write<'a>(&'a self, request: &'a str) -> WriteFuture<'a>;
}

pub(super) struct HttpWriter {
    url: String,
    model: String,
    client: reqwest::Client,
}

impl HttpWriter {
    pub(super) fn new(url: String, model: String) -> Option<Self> {
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().ok()?;
        Some(Self { url, model, client })
    }

    /// `keep_alive` is left out, as for the embedder: the Ollama server decides how long a model stays loaded.
    pub(super) fn payload(&self, request: &str) -> Value {
        let mut messages = vec![json!({"role": "system", "content": RULES})];
        for (asked, card) in EXAMPLES {
            messages.push(json!({"role": "user", "content": asked}));
            messages.push(json!({"role": "assistant", "content": card}));
        }
        messages.push(json!({"role": "user", "content": request}));
        json!({
            "model": self.model,
            "stream": false,
            "messages": messages,
            "options": {"temperature": 0, "num_ctx": 4096, "num_predict": 200},
        })
    }

    async fn ask(&self, request: &str) -> Result<String, EmbedError> {
        #[derive(Deserialize)]
        struct Answer {
            message: Message,
        }
        #[derive(Deserialize)]
        struct Message {
            content: String,
        }
        let body = serde_json::to_vec(&self.payload(request)).map_err(|e| EmbedError::Unavailable(format!("serialize error: {e}")))?;
        let exchange = async {
            let resp = self.client.post(&self.url).header(CONTENT_TYPE, "application/json").body(body).send().await?;
            let status = resp.status();
            Ok::<_, reqwest::Error>((status, resp.bytes().await?))
        };
        let (status, bytes) = match tokio::time::timeout(WRITE_TIMEOUT, exchange).await {
            Err(_) => return Err(EmbedError::Timeout),
            Ok(Err(e)) => return Err(EmbedError::Unavailable(e.without_url().to_string())),
            Ok(Ok(found)) => found,
        };
        if !status.is_success() {
            // 404: this Ollama does not have the model.
            return Err(EmbedError::Unavailable(format!("HTTP {}", status.as_u16())));
        }
        serde_json::from_slice::<Answer>(&bytes)
            .map(|answer| answer.message.content)
            .map_err(|e| EmbedError::Unavailable(format!("invalid answer: {e}")))
    }
}

impl Writer for HttpWriter {
    fn model(&self) -> &str {
        &self.model
    }

    fn write<'a>(&'a self, request: &'a str) -> WriteFuture<'a> {
        Box::pin(self.ask(request))
    }
}

fn is_off(raw: &str) -> bool {
    matches!(raw.to_ascii_lowercase().as_str(), "off" | "none" | "disabled" | "false" | "0")
}

/// Where the cards are written. `embed_url`: the address of the embedder in use.
pub(super) fn resolve_url(card: Option<&str>, embed_url: Option<&str>) -> Result<Option<String>, &'static str> {
    let url = match card.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) if is_off(raw) => return Ok(None),
        Some(raw) => raw.to_owned(),
        None => match embed_url.and_then(|url| url.trim_end_matches('/').strip_suffix("/api/embed")) {
            Some(host) => format!("{host}/api/chat"),
            None => return Ok(None),
        },
    };
    if !is_allowed_local_or_tailscale_url(&url) {
        return Err("Refused a non-local/non-Tailscale address for index cards (PAYG cloud APIs are forbidden).");
    }
    Ok(Some(url))
}

pub(super) fn resolve_model(raw: Option<&str>) -> Option<String> {
    match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) if is_off(raw) => None,
        Some(raw) => Some(raw.to_owned()),
        None => Some(DEFAULT_MODEL.to_owned()),
    }
}

/// The writer of this process, or `None` when cards are switched off or there is no Ollama that embeds.
pub(super) fn configured_writer() -> Option<&'static HttpWriter> {
    static WRITER: OnceLock<Option<HttpWriter>> = OnceLock::new();
    WRITER
        .get_or_init(|| {
            let var = |name: &str| std::env::var(name).ok();
            let embedder = embed::resolve_embed_url(var(super::ENV_EMBED_URL).as_deref(), var("SWARMHUB_NOTE_EMBED_URL").as_deref());
            let url = match resolve_url(var(ENV_URL).as_deref(), embedder.ok().flatten().as_deref()) {
                Ok(url) => url?,
                Err(message) => {
                    eprintln!("SwarmHub episodic memory: {message}");
                    return None;
                }
            };
            HttpWriter::new(url, resolve_model(var(ENV_MODEL).as_deref())?)
        })
        .as_ref()
}

/// The beginning, which names the subject, and the end, where a question or an offer stands.
fn ends(text: &str, max: usize) -> String {
    let chars = text.chars().count();
    if chars <= max {
        return text.to_owned();
    }
    let byte = |at: usize| text.char_indices().nth(at).map_or(text.len(), |(byte, _)| byte);
    format!("{} … {}", text[..byte(max / 3)].trim_end(), text[byte(chars - max * 2 / 3)..].trim_start())
}

fn first(text: &str, max: usize) -> &str {
    text.char_indices().nth(max).map_or(text, |(cut, _)| &text[..cut]).trim_end()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What the model is asked, without any secret. `None`: nothing is left to write a card about.
///
/// The gate sees the whole texts, laid out as in an episode: half a key at a cut is not recognised as one, and what
/// gives a passcode away can stand in another part than its digits.
pub(super) fn request(title: &str, said: &str, before: &str, after: &str) -> Option<String> {
    let said = said.replace(steers::CONTEXT_LEAD, "\n\n Answering:\n").replace("\n\nReply:\n", "\n\n Reply:\n");
    let before = before.replace("\n\nReply:\n", "\n\n Reply:\n");
    let whole = format!("Request:\n{said}{}{before}\n\nReply:\n{after}", steers::CONTEXT_LEAD);
    let (_, clean) = ingest::sanitize_episode(title, &whole);
    if clean.fail_closed {
        return None;
    }
    let (said, rest) = clean.text.strip_prefix("Request:\n")?.split_once(steers::CONTEXT_LEAD)?;
    let (before, after) = rest.split_once("\n\nReply:\n").unwrap_or((rest, ""));
    if HIDDEN.replace_all(said, "").chars().filter(|c| c.is_alphanumeric()).count() < 1 {
        return None;
    }
    let (said, before, after) = (first(said.trim(), MAX_SAID_CHARS), ends(&one_line(before), MAX_BEFORE_CHARS), one_line(after));
    let subject = format!("BEFORE: {}\nMESSAGE: {said}", if before.is_empty() { "(nothing)" } else { before.as_str() });
    let after = first(&after, MAX_AFTER_CHARS);
    let request = if after.is_empty() { subject } else { format!("{subject}\nAFTER: {after}") };
    // Putting lines together must not have made a new one.
    let last = ingest::sanitize_text(&request);
    (!last.fail_closed).then_some(last.text)
}

/// The words of a card for the index. `None`: the answer is not a card.
pub(super) fn parse(answer: &str) -> Option<String> {
    let mut card: [Option<&str>; 4] = [None; 4];
    for line in answer.lines() {
        let line = line.trim_start_matches(['*', '-', '#', ' ', '\t']);
        for (slot, label) in card.iter_mut().zip(LINES) {
            let text = line
                .strip_prefix(label)
                .and_then(|rest| rest.trim_start_matches(['*', ' ']).strip_prefix(':'))
                .map(|text| first(text.trim_matches(['*', ' ', '\t']), MAX_LINE_CHARS))
                .filter(|text| !text.is_empty());
            if slot.is_none() && text.is_some() {
                *slot = text;
            }
        }
    }
    // The sentence itself, in both languages. A card without a question is still one.
    (card[0].is_some() && card[1].is_some()).then(|| card.into_iter().flatten().collect::<Vec<_>>().join("\n"))
}

/// The command line can open a database that no server of this version has started with.
fn has_table(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='bot_episode_cards')", [], |r| r.get(0))
}

/// The text of the episode is another one now, or its words left the index: it gets a new card.
pub(super) fn forget(db: &Connection, episode_id: i64) -> rusqlite::Result<()> {
    if has_table(db)? {
        db.execute("DELETE FROM bot_episode_cards WHERE episode_id=?1", [episode_id])?;
    }
    Ok(())
}

/// How many episodes of a bot have a card.
pub(super) fn count(db: &Connection, bot_id: &str) -> rusqlite::Result<i64> {
    if !has_table(db)? {
        return Ok(0);
    }
    db.query_row(
        "SELECT COUNT(*) FROM bot_episodes e JOIN bot_episode_cards c ON c.episode_id = e.id
         WHERE e.bot_id = ?1 AND e.archived_ms IS NULL AND c.format = ?2",
        params![bot_id, FORMAT], |r| r.get(0),
    )
}

/// One message that needs a card.
struct Asked {
    episode_id: i64,
    bot_id: String,
    source_task_id: Option<i64>,
    body_hash: String,
    request: String,
}

fn prepare(db: &Connection, id: i64) -> rusqlite::Result<Option<Asked>> {
    type Row = (String, String, Option<String>, Option<i64>, Option<i64>, String, String, String);
    let row: Option<Row> = db.prepare_cached(
        "SELECT bot_id, kind, task_origin, source_task_id, source_journal_id, title, body, body_hash
         FROM bot_episodes WHERE id = ?1 AND archived_ms IS NULL AND embed_state = 'embedded'",
    )?
    .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
    .optional()?;
    let Some((bot_id, kind, origin, task, source, title, body, body_hash)) = row else { return Ok(None) };
    if !Voice::of(&kind, origin.as_deref(), task.is_some() && task == source, task.is_some(), &title).is_person() {
        return Ok(None);
    }
    let before = match task {
        Some(task) => steers::answered_in_full(db, task, true)?,
        None => None,
    };
    let before = before
        .map(|raw| ingest::clean_reply(&raw))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| steers::context(&body).to_owned());
    let after = body.split_once("\n\nReply:\n").map_or("", |(_, reply)| reply).trim();
    Ok(request(&title, steers::said(&body), &before, after)
        .map(|request| Asked { episode_id: id, bot_id, source_task_id: task, body_hash, request }))
}

/// Returns as soon as a search is running.
async fn a_search_starts() {
    while !embed::foreground_query_active() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Round {
    Written,
    /// Nothing to write for the episodes that were looked at.
    Nothing,
    /// A search came first; the same message is tried again.
    Yielded,
    Failed,
}

/// A card written lately, for the other episodes of the same message.
#[derive(Debug)]
struct Twin {
    bot_id: String,
    source_task_id: i64,
    card: String,
}

/// Which messages still need a card, and since when the model does not answer. A failure here never slows down the
/// embedding of new episodes, which has a count of its own.
#[derive(Debug)]
pub(super) struct Cards {
    /// Looked at next: episodes below this id. `None`: all were.
    before: Option<i64>,
    /// Episodes that get no card, so that `look_again` does not try them each time. Until the next start.
    skipped: HashSet<i64>,
    /// Newest first, at most `TWINS_KEPT`.
    twins: VecDeque<Twin>,
    failures: u32,
    retry_at: Option<Instant>,
}

impl Cards {
    pub(super) fn new() -> Self {
        Self { before: Some(i64::MAX), skipped: HashSet::new(), twins: VecDeque::new(), failures: 0, retry_at: None }
    }

    /// New episodes were embedded: they come first, and then it goes on with the older ones that have no card.
    pub(super) fn look_again(&mut self) {
        self.before = Some(i64::MAX);
    }

    pub(super) fn waiting(&self) -> bool {
        self.before.is_some() && self.retry_at.is_none_or(|at| Instant::now() >= at)
    }

    fn failed(&mut self, reason: &str) -> Round {
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(Instant::now() + embed::backoff_duration(self.failures));
        if self.failures == 1 {
            eprintln!("SwarmHub episodic memory: no index cards for now, the search goes on without them ({reason}).");
        }
        Round::Failed
    }

    /// Writes at most one card.
    pub(super) async fn work_once(&mut self, history: &History, writer: &dyn Writer) -> Round {
        let Some(before) = self.before.filter(|_| self.waiting()) else { return Round::Nothing };
        if embed::foreground_query_active() {
            return Round::Yielded;
        }
        let (reader, mut skipped) = (history.clone(), std::mem::take(&mut self.skipped));
        let look = tokio::task::spawn_blocking(move || {
            let found = reader.read_snapshot(|db| {
                let ids: Vec<i64> = db.prepare_cached(search::WITHOUT_CARD_SQL)?
                    .query_map(params![before, FORMAT, LOOK], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                let mut asked = None;
                for &id in &ids {
                    if skipped.contains(&id) {
                        continue;
                    }
                    asked = prepare(db, id)?;
                    if asked.is_some() {
                        break;
                    }
                    skipped.insert(id);
                }
                Ok((asked, ids))
            });
            (skipped, found.map(|(asked, ids)| (asked, ids.last().copied())).map_err(|e| e.to_string()))
        });
        let Ok((skipped, found)) = look.await else { return self.failed("reading the episodes failed") };
        self.skipped = skipped;
        let asked = match found {
            Ok((Some(asked), _)) => asked,
            Ok((None, next)) => {
                self.before = next;
                return Round::Nothing;
            }
            Err(error) => return self.failed(&error),
        };
        let id = asked.episode_id;
        // This one again, until it is done.
        self.before = Some(id.saturating_add(1));
        let twin = asked.source_task_id.and_then(|task| {
            self.twins.iter().find(|twin| twin.bot_id == asked.bot_id && twin.source_task_id == task)
        });
        let card = match twin.map(|twin| twin.card.clone()) {
            Some(card) => card,
            None => {
                let answer = tokio::select! {
                    biased;
                    () = a_search_starts() => return Round::Yielded,
                    answer = writer.write(&asked.request) => answer,
                };
                let card = match answer {
                    Ok(answer) => parse(&answer).map(|card| ingest::sanitize_text(&card)).filter(|card| !card.fail_closed),
                    Err(error) => {
                        if error == EmbedError::Timeout {
                            // It may be this message. The others must not wait for it for ever.
                            self.skip(id);
                        }
                        return self.failed(&error.to_string());
                    }
                };
                let Some(card) = card else {
                    self.skip(id);
                    return Round::Nothing;
                };
                if let Some(task) = asked.source_task_id {
                    self.twins.truncate(TWINS_KEPT - 1);
                    self.twins.push_front(Twin { bot_id: asked.bot_id.clone(), source_task_id: task, card: card.text.clone() });
                }
                card.text
            }
        };
        let (history, model) = (history.clone(), writer.model().to_owned());
        match tokio::task::spawn_blocking(move || store(&history, &asked, &model, &card)).await {
            Ok(Ok(stored)) => {
                (self.failures, self.retry_at) = (0, None);
                self.before = Some(id);
                if stored { Round::Written } else { Round::Nothing }
            }
            Ok(Err(error)) => self.failed(&error),
            Err(_) => self.failed("storing a card failed"),
        }
    }

    fn skip(&mut self, id: i64) {
        self.skipped.insert(id);
        self.before = Some(id);
    }
}

/// `false`: the episode changed while its card was written. It is looked at again once its new text is embedded.
fn store(history: &History, asked: &Asked, model: &str, card: &str) -> Result<bool, String> {
    let failed = |e: rusqlite::Error| format!("storing a card failed: {e}");
    let mut db = history.db().map_err(|_| "could not open the database for a card".to_owned())?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(failed)?;
    let same: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_episodes
          WHERE id = ?1 AND body_hash = ?2 AND embed_state = 'embedded' AND archived_ms IS NULL)",
        params![asked.episode_id, asked.body_hash], |r| r.get(0),
    ).map_err(failed)?;
    if !same {
        return Ok(false);
    }
    ingest::index_text(&tx, asked.episode_id, card).map_err(failed)?;
    tx.execute(
        "INSERT OR REPLACE INTO bot_episode_cards(episode_id, format, model) VALUES(?1, ?2, ?3)",
        params![asked.episode_id, FORMAT, model],
    ).map_err(failed)?;
    tx.commit().map_err(failed)?;
    Ok(true)
}
