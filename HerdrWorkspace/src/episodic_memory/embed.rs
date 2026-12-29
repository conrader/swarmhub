//! Async throttled `bge-m3` embedding batcher for Layer 2 episodic memory.
//!
//! Protects `mini-m1` (8 GiB RAM, RSI `#4`/`#2`/`#95`):
//! - Reads `SWARMHUB_EPISODIC_EMBED_URL` (falling back to `SWARMHUB_NOTE_EMBED_URL`,
//!   default `http://127.0.0.1:11434/api/embed`; `off`/`none`/`disabled`/`false` disables).
//! - Rejects any non-local / non-Tailscale URL (zero PAYG cloud APIs).
//! - NEVER sends `keep_alive` to Ollama (preserves `OLLAMA_KEEP_ALIVE=20m`).
//! - Max concurrency = 1, bounded batch size (`<= 6` chunks, default `4`, `<= ~6,000` chars).
//! - Immediately yields when any foreground `memory_search` query is active.
//! - Exponential backoff when embed server is unreachable; FTS5-only stays 100% live.

use super::{
    DEFAULT_BACKFILL_DAYS, DEFAULT_MAX_BOT_STORAGE_BYTES, DEFAULT_RETENTION_DAYS, ENV_EMBED_MODEL,
    ENV_EMBED_QUERY_TIMEOUT_MS, ENV_EMBED_URL, cards, ingest, is_allowed_local_or_tailscale_url,
    is_feature_enabled, ranking::Voice, repair, search, steers,
};
use crate::{
    history::{self, History},
    project_notes::{
        chunker,
        embedder::{
            DEFAULT_EMBED_MODEL, DEFAULT_EMBED_URL, EmbedError, EmbedMode, Embedder, HttpEmbedder,
            encode_f16_le,
        },
        secret_scan,
    },
    secret_mask,
};
use rusqlite::{Connection, params};
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicI64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, Notify};

/// Default foreground query embed timeout. A cold model load or one index chunk already on the
/// embedder's single slot can take over 1.5 s; a complete answer is worth one more second.
pub(crate) const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_millis(2500);
const MIN_QUERY_TIMEOUT_MS: u64 = 200;
const MAX_QUERY_TIMEOUT_MS: u64 = 15_000;

/// Bounded batch sizing (`1..=6` chunks, default `4`, `<= ~6,000` chars) for one SQLite commit.
/// Each chunk is its own request: the embedder has one slot, and a query that arrives behind a
/// four-chunk request waited about 2.5 s.
pub(crate) const DEFAULT_BATCH_CHUNKS: usize = 4;
pub(crate) const MAX_BATCH_CHUNKS: usize = 6;
pub(crate) const MAX_BATCH_CHARS: usize = 6_000;
pub(crate) const MIN_WARM_FLUSH_CHUNKS: usize = 12;
/// `chunk_index` of the vector of the person's own words (`steers::own_words`). It stands beside the vectors of
/// the whole episode, and the best of them counts. A row and not a column: whatever deletes, backs up, caps or
/// loads the vectors of an episode covers it, and an older server can read it.
pub(crate) const OWN_WORDS_CHUNK: i64 = -1;
/// How many older episodes without such a vector are looked at for one batch.
const OWN_WORDS_LOOK: i64 = 40;
pub(crate) const EPISODIC_INDEX_EMBED_TIMEOUT: Duration = Duration::from_secs(20);
/// Enforce the per-bot `<= 32 MiB` storage cap every N committed embed batches per bot (and at
/// drain completion) rather than scanning all episodes inside every 4-chunk write transaction.
pub(crate) const STORAGE_CAP_ENFORCE_EVERY_N_BATCHES: u64 = 10;

const DRAIN_INTERVAL: Duration = Duration::from_secs(5 * 60);
const BACKLOG_PACE_DELAY: Duration = Duration::from_millis(300);
const FOREGROUND_YIELD_RETRY_DELAY: Duration = Duration::from_millis(500);
const MAX_SMALL_QUEUE_WAIT: Duration = Duration::from_secs(30 * 60);
const STARTUP_BACKFILL_DELAY: Duration = Duration::from_secs(15);
/// How often messages without a reply are looked for, and how far back after the first time.
const UNANSWERED_INTERVAL: Duration = Duration::from_secs(10 * 60);
const UNANSWERED_DAYS: i64 = 2;
const BASE_BACKOFF_SECS: u64 = 60;
const MAX_BACKOFF_SECS: u64 = 30 * 60;

static ACTIVE_FOREGROUND_QUERIES: AtomicUsize = AtomicUsize::new(0);
static PENDING_EPISODES_HINT: AtomicUsize = AtomicUsize::new(0);
/// Ollama unloads the model 20 minutes after its last use; loading it again outlasts a query.
const EMBEDDER_WARM_MS: i64 = 10 * 60_000;
/// Keep the model loaded this long after a pilot bot or its helper was last given work.
const ACTIVE_MS: i64 = 30 * 60_000;
const WARM_RETRY_MS: i64 = 60_000;
static LAST_EMBED_MS: AtomicI64 = AtomicI64::new(0);
static LAST_WARM_TRY_MS: AtomicI64 = AtomicI64::new(0);
static ACTIVE_UNTIL_MS: AtomicI64 = AtomicI64::new(0);
static WORKER_NOTIFY: OnceLock<Notify> = OnceLock::new();
static WORKER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static BOT_STORAGE_CAP_COUNTERS: OnceLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
    OnceLock::new();

pub(super) fn worker_notify() -> &'static Notify {
    WORKER_NOTIFY.get_or_init(Notify::new)
}

fn worker_lock() -> &'static Mutex<()> {
    WORKER_LOCK.get_or_init(|| Mutex::new(()))
}

fn bot_storage_cap_counters() -> &'static std::sync::Mutex<std::collections::HashMap<String, u64>> {
    BOT_STORAGE_CAP_COUNTERS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Inspects whether `ingest::enforce_bot_storage_cap` should run for `bot_id` on the current
/// batch without mutating `BOT_STORAGE_CAP_COUNTERS` (so a rolled-back transaction leaves the
/// counter untouched). Call `record_storage_cap_batch_committed` only after `tx.commit()` succeeds.
pub(crate) fn should_enforce_storage_cap_for_bot(bot_id: &str, force_on_drain_end: bool) -> bool {
    if force_on_drain_end {
        return true;
    }
    let Ok(map) = bot_storage_cap_counters().lock() else {
        return true;
    };
    let current = map.get(bot_id).copied().unwrap_or(0);
    current.saturating_add(1) >= STORAGE_CAP_ENFORCE_EVERY_N_BATCHES
}

/// Updates `BOT_STORAGE_CAP_COUNTERS` after a batch transaction commits.
/// When the storage cap was enforced (or the bot's drain ended), removes `bot_id` from the map
/// so idle or deleted bot keys are not retained indefinitely; otherwise increments its counter.
pub(crate) fn record_storage_cap_batch_committed(bot_id: &str, enforced_or_drain_end: bool) {
    let Ok(mut map) = bot_storage_cap_counters().lock() else {
        return;
    };
    if enforced_or_drain_end {
        map.remove(bot_id);
    } else {
        let count = map.entry(bot_id.to_owned()).or_insert(0);
        *count = count.saturating_add(1);
    }
}

#[cfg(test)]
pub(crate) fn reset_storage_cap_counter_for_bot(bot_id: &str) {
    if let Ok(mut map) = bot_storage_cap_counters().lock() {
        map.remove(bot_id);
    }
}

/// RAII guard tracking active foreground `memory_search` queries so the background embedder yields.
pub(crate) struct ForegroundQueryGuard;

impl ForegroundQueryGuard {
    pub(crate) fn enter() -> Self {
        ACTIVE_FOREGROUND_QUERIES.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ForegroundQueryGuard {
    fn drop(&mut self) {
        ACTIVE_FOREGROUND_QUERIES.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn foreground_query_active() -> bool {
    ACTIVE_FOREGROUND_QUERIES.load(Ordering::Acquire) > 0
}

pub(crate) fn embedded_now() {
    LAST_EMBED_MS.store(history::now(), Ordering::Release);
}

/// Whether to load the model now: not used lately, and not tried within the last minute.
pub(crate) fn warm_due(now: i64, last_embed: i64, last_try: i64) -> bool {
    now - last_embed >= EMBEDDER_WARM_MS && now - last_try >= WARM_RETRY_MS
}

/// A pilot bot starts a turn: have the model loaded by the time it searches.
pub(crate) fn note_activity() {
    ACTIVE_UNTIL_MS.store(history::now() + ACTIVE_MS, Ordering::Release);
    warm_if_cold();
}

/// One tiny request with the long index timeout. A query that gives up cancels its own load;
/// this one lets the load finish.
pub(crate) fn warm_if_cold() {
    let now = history::now();
    let tried = LAST_WARM_TRY_MS.load(Ordering::Acquire);
    if cfg!(test) || !warm_due(now, LAST_EMBED_MS.load(Ordering::Acquire), tried) {
        return;
    }
    let (Some(embedder), Ok(runtime)) = (configured_embedder(), tokio::runtime::Handle::try_current()) else {
        return;
    };
    if LAST_WARM_TRY_MS.compare_exchange(tried, now, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        runtime.spawn(async move {
            if embedder.embed_batch(&["warm".to_owned()], false).await.is_ok() {
                embedded_now();
            }
        });
    }
}

/// Embeds chunk by chunk and lets every waiting query go first.
async fn embed_chunks(embedder: &dyn Embedder, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
    let mut vectors = Vec::with_capacity(texts.len());
    for text in texts {
        let waited = std::time::Instant::now();
        while foreground_query_active() && waited.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        vectors.extend(embedder.embed_batch(std::slice::from_ref(text), false).await?);
        embedded_now();
    }
    Ok(vectors)
}

/// Non-blocking signal from ingestion when a new pending episode is committed.
pub(crate) fn notify_pending_episode() {
    let count = PENDING_EPISODES_HINT.fetch_add(1, Ordering::AcqRel) + 1;
    if count >= MIN_WARM_FLUSH_CHUNKS {
        worker_notify().notify_one();
    }
}

pub(crate) fn detect_embed_mode(url: &str) -> EmbedMode {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with("/api/embed") {
        EmbedMode::Ollama
    } else if trimmed.ends_with("/v1/embeddings") {
        EmbedMode::OpenAi
    } else {
        EmbedMode::SbEmbed
    }
}

pub(crate) fn resolve_query_timeout(raw: Option<&str>) -> Duration {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_QUERY_TIMEOUT;
    };
    match trimmed.parse::<u64>() {
        Ok(0) | Err(_) => DEFAULT_QUERY_TIMEOUT,
        Ok(ms) => Duration::from_millis(ms.clamp(MIN_QUERY_TIMEOUT_MS, MAX_QUERY_TIMEOUT_MS)),
    }
}

/// Pure env resolver for episodic embedding URL (allows unit testing without mutating global env).
/// - Explicitly disabled (`off|none|disabled|false|""`) -> `Ok(None)`
/// - Non-local / non-Tailscale URL -> `Err(reason)` (enforcing zero PAYG APIs)
/// - Valid local/Tailscale URL -> `Ok(Some(url))`
pub(crate) fn resolve_embed_url(
    episodic_url: Option<&str>,
    note_url: Option<&str>,
) -> Result<Option<String>, String> {
    let raw = match episodic_url {
        Some(v) => v.trim(),
        None => match note_url {
            Some(v) => v.trim(),
            None => DEFAULT_EMBED_URL,
        },
    };
    if raw.is_empty()
        || matches!(
            raw.to_ascii_lowercase().as_str(),
            "off" | "none" | "disabled" | "false" | "0"
        )
    {
        return Ok(None);
    }
    if !is_allowed_local_or_tailscale_url(raw) {
        return Err(format!(
            "Refused non-local/non-Tailscale episodic embed URL `{raw}` (PAYG cloud APIs are forbidden)."
        ));
    }
    Ok(Some(raw.to_owned()))
}

/// Constructs an `HttpEmbedder` for episodic memory without setting `keep_alive`
/// (preserving local Ollama's `OLLAMA_KEEP_ALIVE=20m`).
pub(crate) fn build_embedder_from_vars(
    episodic_url: Option<&str>,
    note_url: Option<&str>,
    model_env: Option<&str>,
    timeout_env: Option<&str>,
) -> Option<HttpEmbedder> {
    let url = match resolve_embed_url(episodic_url, note_url) {
        Ok(Some(u)) => u,
        Ok(None) => return None,
        Err(msg) => {
            eprintln!("SwarmHub episodic memory: {msg}");
            return None;
        }
    };
    let model = model_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_EMBED_MODEL)
        .to_owned();
    let mode = detect_embed_mode(&url);
    let query_timeout = resolve_query_timeout(timeout_env);
    // Notice: keep_alive is deliberately left `None` so Ollama's OLLAMA_KEEP_ALIVE=20m is never overridden.
    HttpEmbedder::new(url, model, mode, query_timeout, EPISODIC_INDEX_EMBED_TIMEOUT).ok()
}

/// Process-wide configured episodic embedder (cached via `OnceLock`).
pub(crate) fn configured_embedder() -> Option<&'static HttpEmbedder> {
    static EMBEDDER: OnceLock<Option<HttpEmbedder>> = OnceLock::new();
    EMBEDDER
        .get_or_init(|| {
            let ep = std::env::var(ENV_EMBED_URL).ok();
            let note = std::env::var("SWARMHUB_NOTE_EMBED_URL").ok();
            let model = std::env::var(ENV_EMBED_MODEL)
                .ok()
                .or_else(|| std::env::var("SWARMHUB_NOTE_EMBED_MODEL").ok());
            let timeout = std::env::var(ENV_EMBED_QUERY_TIMEOUT_MS).ok();
            build_embedder_from_vars(
                ep.as_deref(),
                note.as_deref(),
                model.as_deref(),
                timeout.as_deref(),
            )
        })
        .as_ref()
}

#[derive(Debug, Clone)]
struct PreparedChunk {
    episode_id: i64,
    bot_id: String,
    chunk_index: i64,
    byte_start: usize,
    byte_end: usize,
    embed_text: String,
    input_hash: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DrainStats {
    pub(crate) episodes_embedded: usize,
    pub(crate) chunks_embedded: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) skipped_secret: usize,
    pub(crate) yielded_to_foreground: bool,
    pub(crate) has_more: bool,
    /// Own-words vectors left out because the bot is at its storage cap.
    pub(crate) no_room: usize,
    pub(crate) embed_error: Option<EmbedError>,
}

const MAX_OWN_WORDS_CHARS: usize = 1_200;

/// The chunk of the person's own words, when the episode holds more than them.
/// Capped to `MAX_OWN_WORDS_CHARS` so a huge pasted prompt never overflows the embedder batch/context.
fn own_words_chunk(episode_id: i64, bot_id: &str, voice: Voice, body: &str, model: &str) -> Option<PreparedChunk> {
    let said_full = steers::own_words(voice, body)?;
    let said = match said_full.char_indices().nth(MAX_OWN_WORDS_CHARS) {
        Some((cut, _)) => said_full[..cut].trim_end(),
        None => said_full,
    };
    if said.is_empty() {
        return None;
    }
    let byte_start = said.as_ptr() as usize - body.as_ptr() as usize;
    Some(PreparedChunk {
        episode_id,
        bot_id: bot_id.to_owned(),
        chunk_index: OWN_WORDS_CHUNK,
        byte_start,
        byte_end: byte_start + said.len(),
        embed_text: said.to_owned(),
        input_hash: chunker::chunk_input_hash(model, said),
    })
}

fn store_chunk(db: &Connection, chunk: &PreparedChunk, model: &str, vector: &[f32]) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT OR REPLACE INTO bot_episode_chunks (
            episode_id, bot_id, chunk_index, byte_start, byte_end,
            input_hash, model, dim, vector
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            chunk.episode_id,
            chunk.bot_id,
            chunk.chunk_index,
            chunk.byte_start as i64,
            chunk.byte_end as i64,
            chunk.input_hash,
            model,
            vector.len() as i64,
            encode_f16_le(vector),
        ],
    )
}

/// Selects up to `batch_chunks` pending chunks across pending episodes, performing a final
/// fail-closed secret re-check on every chunk before returning them for HTTP embedding.
fn prepare_pending_batch(
    db: &Connection,
    model: &str,
    batch_chunks: usize,
) -> rusqlite::Result<(Vec<PreparedChunk>, Vec<i64>, Vec<i64>)> {
    let max_chunks = batch_chunks.clamp(1, MAX_BATCH_CHUNKS);
    let mut stmt = db.prepare_cached(
        "SELECT id, bot_id, kind, title, body, task_origin, source_task_id IS NOT NULL,
                source_task_id IS NOT NULL AND source_task_id IS source_journal_id
         FROM bot_episodes
         WHERE embed_state = 'pending' AND archived_ms IS NULL
         ORDER BY created_ms ASC, id ASC
         LIMIT ?1",
    )?;
    type Candidate = (i64, String, String, String, String, Option<String>, bool, bool);
    let candidates: Vec<Candidate> = stmt
        .query_map([max_chunks as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut chunks = Vec::new();
    let mut batch_chars = 0usize;
    let mut ready_episode_ids = Vec::new();
    let mut secret_episode_ids = Vec::new();

    for (ep_id, bot_id, kind, title, body, origin, paired, own) in candidates {
        // Re-check secret invariants on BOTH title and body before ever touching the embedder.
        if ingest::holds_secret(&title, &body) {
            secret_episode_ids.push(ep_id);
            continue;
        }
        let raw_chunks = chunker::chunk_body(&body);
        if raw_chunks.is_empty() {
            ready_episode_ids.push(ep_id);
            continue;
        }
        // Keep episodes intact within a single batch unless a single episode alone exceeds
        // `max_chunks` or `MAX_BATCH_CHARS` (always allowing at least 1 chunk/episode).
        if !chunks.is_empty() && chunks.len() + raw_chunks.len() > max_chunks {
            break;
        }
        let mut ep_chunks = Vec::with_capacity(raw_chunks.len());
        let mut ep_chars = 0usize;
        let mut ep_has_secret = false;
        for (idx, rc) in raw_chunks.into_iter().enumerate() {
            let slice = body.get(rc.byte_start..rc.byte_end).unwrap_or("").trim();
            if slice.is_empty() {
                continue;
            }
            if !secret_scan::find(slice).is_empty() || secret_mask::mask(slice) != slice {
                ep_has_secret = true;
                break;
            }
            let embed_text = format!("{} ({}) > {}\n\n{}", title.trim(), kind, rc.heading.trim(), slice);
            let input_hash = chunker::chunk_input_hash(model, &embed_text);
            ep_chars += embed_text.chars().count();
            ep_chunks.push(PreparedChunk {
                episode_id: ep_id,
                bot_id: bot_id.clone(),
                chunk_index: idx as i64,
                byte_start: rc.byte_start,
                byte_end: rc.byte_end,
                embed_text,
                input_hash,
            });
        }
        if ep_has_secret {
            secret_episode_ids.push(ep_id);
            continue;
        }
        let voice = Voice::of(&kind, origin.as_deref(), own, paired, &title);
        if let Some(chunk) = own_words_chunk(ep_id, &bot_id, voice, &body, model) {
            ep_chars += chunk.embed_text.chars().count();
            ep_chunks.push(chunk);
        }
        if !chunks.is_empty()
            && !ep_chunks.is_empty()
            && (chunks.len() + ep_chunks.len() > max_chunks
                || batch_chars + ep_chars > MAX_BATCH_CHARS)
        {
            break;
        }
        batch_chars += ep_chars;
        ready_episode_ids.push(ep_id);
        chunks.extend(ep_chunks);
        if chunks.len() >= max_chunks || batch_chars >= MAX_BATCH_CHARS {
            break;
        }
    }

    Ok((chunks, ready_episode_ids, secret_episode_ids))
}

/// Runs one bounded, concurrency-1 batch drain of pending episodes against `embedder`.
/// Never holds SQLite locks during HTTP calls, yields immediately if a foreground query is active,
/// and enforces the per-bot `max_bot_bytes` storage cap after writing vectors.
pub(crate) async fn drain_one_batch(
    history: &History,
    embedder: &dyn Embedder,
    batch_chunks: usize,
    max_bot_bytes: usize,
) -> Result<DrainStats, String> {
    let _guard = worker_lock().lock().await;
    if foreground_query_active() {
        return Ok(DrainStats {
            yielded_to_foreground: true,
            ..Default::default()
        });
    }

    let model = embedder.model().to_owned();
    let history_prep = history.clone();
    let model_prep = model.clone();
    let (prepared_chunks, ready_ep_ids, secret_ep_ids) = tokio::task::spawn_blocking(move || {
        history_prep.read_snapshot(|db| prepare_pending_batch(db, &model_prep, batch_chunks))
    })
    .await
    .map_err(|_| "Background embed preparation task failed.".to_owned())?
    .map_err(|e| format!("Failed to prepare episodic embed batch: {e}"))?;

    let mut stats = DrainStats {
        skipped_secret: secret_ep_ids.len(),
        ..Default::default()
    };

    if !secret_ep_ids.is_empty() {
        let history_sec = history.clone();
        let sec_ids = secret_ep_ids.clone();
        let remaining_after_sec = tokio::task::spawn_blocking(move || -> Result<bool, String> {
            let mut db = history_sec
                .db()
                .map_err(|_| "Could not open SQLite for episodic secret redaction.".to_owned())?;
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Failed to start secret redaction tx: {e}"))?;
            let mut touched_bots = std::collections::HashSet::new();
            for ep_id in sec_ids {
                let bot_id: Option<String> = tx
                    .query_row(
                        "SELECT bot_id FROM bot_episodes WHERE id = ?1",
                        [ep_id],
                        |r| r.get(0),
                    )
                    .ok();
                let _ = tx.execute(
                    "DELETE FROM bot_episode_chunks WHERE episode_id = ?1",
                    [ep_id],
                );
                let _ = tx.execute(
                    "UPDATE bot_episodes
                     SET embed_state = 'skipped_secret',
                         title = '[REDACTED_SECRET]',
                         body = '[REDACTED_SECRET]'
                     WHERE id = ?1",
                    [ep_id],
                );
                if let Some(bid) = bot_id {
                    touched_bots.insert(bid);
                }
            }
            tx.commit()
                .map_err(|e| format!("Failed to commit secret redaction tx: {e}"))?;
            for bot_id in touched_bots {
                search::invalidate_bot_cache(&bot_id);
            }
            Ok(pending_count(&db).unwrap_or(0) > 0)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
        stats.has_more = remaining_after_sec;
    }

    if prepared_chunks.is_empty() && ready_ep_ids.is_empty() {
        if !stats.has_more {
            PENDING_EPISODES_HINT.store(0, Ordering::Release);
        }
        return Ok(stats);
    }

    // Re-check foreground query immediately prior to HTTP call.
    if foreground_query_active() {
        stats.yielded_to_foreground = true;
        return Ok(stats);
    }

    let texts: Vec<String> = prepared_chunks
        .iter()
        .map(|c| c.embed_text.clone())
        .collect();

    let vectors = if texts.is_empty() {
        Vec::new()
    } else {
        match embed_chunks(embedder, &texts).await {
            Ok(vecs) => vecs,
            Err(err) => {
                stats.embed_error = Some(err);
                return Ok(stats);
            }
        }
    };

    if vectors.len() != prepared_chunks.len() {
        stats.embed_error = Some(EmbedError::Unavailable(format!(
            "embedder vector count mismatch: got {}, expected {}",
            vectors.len(),
            prepared_chunks.len()
        )));
        return Ok(stats);
    }

    let history_commit = history.clone();
    let model_commit = model.clone();
    let (ep_count, chunk_count, has_more) =
        tokio::task::spawn_blocking(move || -> Result<(usize, usize, bool), String> {
            let mut db = history_commit
                .db()
                .map_err(|_| "Could not open SQLite for episodic vector commit.".to_owned())?;
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Failed to start episodic embed tx: {e}"))?;

            // Re-verify every episode inside the write transaction so concurrent deletion,
            // LRU eviction, archiving, or secret redaction never fails the rest of the batch.
            let mut active_episodes = std::collections::HashSet::new();
            {
                let mut check_stmt = tx
                    .prepare_cached(
                        "SELECT 1 FROM bot_episodes
                         WHERE id = ?1 AND embed_state = 'pending' AND archived_ms IS NULL",
                    )
                    .map_err(|e| format!("Failed to prepare episodic state check: {e}"))?;
                for &ep_id in &ready_ep_ids {
                    if check_stmt
                        .exists([ep_id])
                        .map_err(|e| format!("Failed to re-check episode {ep_id}: {e}"))?
                    {
                        active_episodes.insert(ep_id);
                    }
                }
            }

            let mut touched_bots = std::collections::HashSet::new();
            let mut committed_chunks = 0usize;
            for (chunk, vec) in prepared_chunks.iter().zip(vectors.iter()) {
                if !active_episodes.contains(&chunk.episode_id) {
                    continue;
                }
                store_chunk(&tx, chunk, &model_commit, vec).map_err(|e| format!("Failed to store episodic chunk vector: {e}"))?;
                touched_bots.insert(chunk.bot_id.clone());
                committed_chunks += 1;
            }
            let mut committed_episodes = 0usize;
            for &ep_id in &ready_ep_ids {
                if !active_episodes.contains(&ep_id) {
                    continue;
                }
                let updated = tx
                    .execute(
                        "UPDATE bot_episodes SET embed_state = 'embedded'
                         WHERE id = ?1 AND embed_state = 'pending' AND archived_ms IS NULL",
                        [ep_id],
                    )
                    .map_err(|e| format!("Failed to update episodic embed_state: {e}"))?;
                if updated > 0 {
                    committed_episodes += 1;
                }
            }
            let mut bot_cap_outcomes: Vec<(String, bool, usize)> = Vec::with_capacity(touched_bots.len());
            for bot_id in &touched_bots {
                let bot_has_pending: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM bot_episodes WHERE bot_id = ?1 AND embed_state = 'pending' AND archived_ms IS NULL)",
                        [bot_id.as_str()],
                        |r| r.get(0),
                    )
                    .unwrap_or(false);
                let enforced = should_enforce_storage_cap_for_bot(bot_id, !bot_has_pending);
                let evicted = if enforced {
                    ingest::enforce_bot_storage_cap(&tx, bot_id, max_bot_bytes).unwrap_or(1)
                } else {
                    0
                };
                bot_cap_outcomes.push((bot_id.clone(), enforced, evicted));
            }
            tx.commit()
                .map_err(|e| format!("Failed to commit episodic vectors: {e}"))?;
            for (bot_id, enforced, evicted) in &bot_cap_outcomes {
                record_storage_cap_batch_committed(bot_id, *enforced);
                if *evicted > 0 {
                    search::invalidate_bot_cache(bot_id);
                    continue;
                }
                // Keep the resident index: only the rows of these episodes change.
                let added: Vec<search::VectorRow> = prepared_chunks.iter().zip(vectors.iter())
                    .filter(|(chunk, _)| chunk.bot_id == *bot_id && active_episodes.contains(&chunk.episode_id))
                    .map(|(chunk, vector)| (chunk.episode_id, chunk.chunk_index == OWN_WORDS_CHUNK, encode_f16_le(vector)))
                    .collect();
                search::update_bot_cache(bot_id, &[], &added);
            }
            let has_more = has_pending_episodes(&db).unwrap_or(false);
            Ok((committed_episodes, committed_chunks, has_more))
        })
        .await
        .map_err(|_| "Episodic commit task panicked.".to_owned())??;

    stats.episodes_embedded = ep_count;
    stats.chunks_embedded = chunk_count;
    stats.has_more = has_more;
    PENDING_EPISODES_HINT.fetch_sub(
        PENDING_EPISODES_HINT.load(Ordering::Acquire).min(ep_count),
        Ordering::AcqRel,
    );
    Ok(stats)
}

/// Gives episodes that were embedded by an earlier version the vector of the person's own words, newest first and
/// below the id `before`. Returns where to go on, or `None` when none is left. Their other vectors stay as they
/// are and searchable meanwhile, and no episode is evicted to make room for one of these.
pub(crate) async fn drain_own_words(
    history: &History,
    embedder: &dyn Embedder,
    before: i64,
    batch_chunks: usize,
    max_bot_bytes: usize,
) -> Result<(DrainStats, Option<i64>), String> {
    let _guard = worker_lock().lock().await;
    let mut stats = DrainStats::default();
    if foreground_query_active() {
        stats.yielded_to_foreground = true;
        return Ok((stats, Some(before)));
    }
    let model = embedder.model().to_owned();
    let (history_read, model_read) = (history.clone(), model.clone());
    let max_chunks = batch_chunks.clamp(1, MAX_BATCH_CHUNKS);
    let (chunks, next) = tokio::task::spawn_blocking(move || {
        history_read.read_snapshot(|db| prepare_own_words(db, &model_read, before, max_chunks))
    })
    .await
    .map_err(|_| "Preparing the person's own words failed.".to_owned())?
    .map_err(|e| format!("Failed to read episodes without a vector of the person's own words: {e}"))?;
    stats.has_more = next.is_some();
    if chunks.is_empty() {
        return Ok((stats, next));
    }
    let texts: Vec<String> = chunks.iter().map(|(chunk, _)| chunk.embed_text.clone()).collect();
    let vectors = match embed_chunks(embedder, &texts).await {
        Ok(vectors) if vectors.len() == chunks.len() => vectors,
        Ok(_) => {
            stats.embed_error = Some(EmbedError::Unavailable("embedder vector count mismatch".to_owned()));
            return Ok((stats, Some(before)));
        }
        Err(err) => {
            stats.embed_error = Some(err);
            return Ok((stats, Some(before)));
        }
    };
    let history = history.clone();
    (stats.chunks_embedded, stats.no_room) = tokio::task::spawn_blocking(move || -> Result<(usize, usize), String> {
        let failed = |e: rusqlite::Error| format!("Failed to store vectors of the person's own words: {e}");
        let mut db = history.db().map_err(|_| "Could not open SQLite for the person's own words.".to_owned())?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(failed)?;
        let mut added: std::collections::HashMap<String, Vec<search::VectorRow>> = std::collections::HashMap::new();
        let mut no_room = 0;
        for ((chunk, body_hash), vector) in chunks.iter().zip(&vectors) {
            // The episode may have been changed, archived or evicted while its words were embedded.
            let same: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_episodes
                  WHERE id = ?1 AND body_hash = ?2 AND embed_state = 'embedded' AND archived_ms IS NULL)",
                params![chunk.episode_id, body_hash], |r| r.get(0),
            ).map_err(failed)?;
            let size = vector.len() * 2 + ingest::CHUNK_ROW_OVERHEAD_BYTES;
            if !same {
                continue;
            }
            if ingest::bot_storage_bytes(&tx, &chunk.bot_id).map_err(failed)? + size > max_bot_bytes {
                no_room += 1;
                continue;
            }
            store_chunk(&tx, chunk, &model, vector).map_err(failed)?;
            added.entry(chunk.bot_id.clone()).or_default().push((chunk.episode_id, true, encode_f16_le(vector)));
        }
        tx.commit().map_err(failed)?;
        for (bot_id, rows) in &added {
            search::extend_bot_cache(bot_id, rows);
        }
        Ok((added.values().map(Vec::len).sum(), no_room))
    })
    .await
    .map_err(|_| "Storing the person's own words panicked.".to_owned())??;
    Ok((stats, next))
}

/// The next chunks with the hash of the text they come from, and the id to go on below.
#[allow(clippy::type_complexity)]
fn prepare_own_words(
    db: &Connection,
    model: &str,
    before: i64,
    max_chunks: usize,
) -> rusqlite::Result<(Vec<(PreparedChunk, String)>, Option<i64>)> {
    let ids: Vec<i64> = db.prepare_cached(search::WITHOUT_OWN_WORDS_SQL)?
        .query_map(params![before, OWN_WORDS_CHUNK, OWN_WORDS_LOOK], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut row = db.prepare_cached(
        "SELECT bot_id, kind, task_origin, source_task_id IS NOT NULL,
                source_task_id IS NOT NULL AND source_task_id IS source_journal_id, title, body, body_hash
         FROM bot_episodes WHERE id = ?1",
    )?;
    let mut chunks = Vec::new();
    let mut batch_chars = 0usize;
    let mut next = None;
    for id in ids {
        let (chunk, body_hash) = row.query_row([id], |r| {
            let (bot_id, kind, origin): (String, String, Option<String>) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let (paired, own, title, body): (bool, bool, String, String) = (r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?);
            let voice = Voice::of(&kind, origin.as_deref(), own, paired, &title);
            // The same last check as for a new episode, before any text goes to the embedder.
            let chunk = own_words_chunk(id, &bot_id, voice, &body, model).filter(|_| !ingest::holds_secret(&title, &body));
            Ok((chunk, r.get::<_, String>(7)?))
        })?;
        if let Some(chunk) = chunk {
            let len = chunk.embed_text.len();
            if !chunks.is_empty() && batch_chars + len > MAX_BATCH_CHARS {
                break;
            }
            batch_chars += len;
            next = Some(id);
            chunks.push((chunk, body_hash));
            if chunks.len() == max_chunks {
                break;
            }
        } else {
            next = Some(id);
        }
    }
    Ok((chunks, next))
}

fn has_pending_episodes(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_episodes WHERE embed_state = 'pending' AND archived_ms IS NULL)",
        [],
        |r| r.get(0),
    )
}

fn pending_count(db: &Connection) -> rusqlite::Result<usize> {
    let n: i64 = db.query_row(
        "SELECT COUNT(*) FROM bot_episodes WHERE embed_state = 'pending' AND archived_ms IS NULL",
        [],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as usize)
}

/// Computes bounded exponential backoff duration for consecutive embed failures.
pub(crate) fn backoff_duration(consecutive_failures: u32) -> Duration {
    if consecutive_failures == 0 {
        return Duration::ZERO;
    }
    let shift = (consecutive_failures - 1).min(6);
    let secs = BASE_BACKOFF_SECS.saturating_mul(1u64 << shift).min(MAX_BACKOFF_SECS);
    Duration::from_secs(secs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerWait {
    /// Sleep full exponential backoff without listening to `worker_notify()` so new episodes
    /// cannot bypass backoff and hammer an unreachable embed server.
    Backoff(Duration),
    /// Brief pause after yielding to a foreground `memory_search` query.
    YieldRetry(Duration),
    /// Gentle inter-batch pacing while draining an active backlog (e.g. 14-day backfill).
    BacklogPace(Duration),
    /// Idle sleep waiting on either `DRAIN_INTERVAL` or `worker_notify()`.
    Idle(Duration),
}

pub(crate) fn plan_worker_wait(
    consecutive_failures: u32,
    draining_backlog: bool,
    yielded_recently: bool,
) -> WorkerWait {
    if consecutive_failures > 0 {
        WorkerWait::Backoff(backoff_duration(consecutive_failures))
    } else if yielded_recently {
        WorkerWait::YieldRetry(FOREGROUND_YIELD_RETRY_DELAY)
    } else if draining_backlog {
        WorkerWait::BacklogPace(BACKLOG_PACE_DELAY)
    } else {
        WorkerWait::Idle(DRAIN_INTERVAL)
    }
}

/// What the worker embeds next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Episodes that have no vector yet.
    New,
    /// Older episodes without a vector of the person's own words, below this id.
    OwnWords(i64),
    Rest,
}

/// What is left to embed. The place in the older episodes is kept here until none is left, and it alone says whether
/// that work goes on. It used to be a flag the loop had to set again in every round: one new episode in between
/// cleared it, and the worker slept five minutes after each batch of four.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Backlog {
    more_new: bool,
    own_words_before: Option<i64>,
    /// The last batch of new episodes changed nothing. The older ones get a turn before it is tried again.
    stuck: bool,
}

impl Backlog {
    pub(crate) fn new(pending: usize) -> Self {
        Self { more_new: pending >= MIN_WARM_FLUSH_CHUNKS, own_words_before: Some(i64::MAX), stuck: false }
    }

    pub(crate) fn waiting(&self) -> bool {
        self.more_new || self.own_words_before.is_some()
    }

    /// New episodes go first. A few of them wait for more only when the model would have to be loaded for them.
    pub(crate) fn next(&mut self, pending: usize, flushed_lately: bool) -> Step {
        let small = !self.waiting() && pending < MIN_WARM_FLUSH_CHUNKS && flushed_lately;
        let stuck = std::mem::take(&mut self.stuck) && self.own_words_before.is_some();
        if pending > 0 && !small && !stuck {
            return Step::New;
        }
        self.more_new &= pending > 0;
        self.own_words_before.map_or(Step::Rest, Step::OwnWords)
    }

    pub(crate) fn new_done(&mut self, stats: &DrainStats) {
        let progress = stats.chunks_embedded > 0 || stats.episodes_embedded > 0 || stats.skipped_secret > 0;
        self.more_new = progress && stats.has_more;
        self.stuck = !progress;
    }

    pub(crate) fn own_words_done(&mut self, next: Option<i64>) {
        self.own_words_before = next;
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Worked {
    pub(crate) failed: bool,
    /// A search came first; the same work is tried again.
    pub(crate) yielded: bool,
    /// New episodes were embedded.
    pub(crate) flushed: bool,
}

/// One round of the worker: one small batch of whatever is next.
pub(crate) async fn work_once(
    history: &History, emb: &dyn Embedder, backlog: &mut Backlog, flushed_lately: bool, max_bot_bytes: usize,
) -> Worked {
    let h_cnt = history.clone();
    let pending = tokio::task::spawn_blocking(move || h_cnt.read_snapshot(pending_count).unwrap_or(0)).await.unwrap_or(0);
    let failed = Worked { failed: true, ..Worked::default() };
    let yielded = Worked { yielded: true, ..Worked::default() };
    match backlog.next(pending, flushed_lately) {
        Step::New => match drain_one_batch(history, emb, DEFAULT_BATCH_CHUNKS, max_bot_bytes).await {
            Ok(stats) if stats.embed_error.is_some() => {
                if let Some(err) = stats.embed_error {
                    eprintln!(
                        "SwarmHub episodic memory: batch embed failed ({}): {err}",
                        err.degraded_code()
                    );
                }
                failed
            }
            Ok(stats) if stats.yielded_to_foreground => yielded,
            Ok(stats) => {
                backlog.new_done(&stats);
                Worked { flushed: true, ..Worked::default() }
            }
            Err(err) => {
                eprintln!("SwarmHub episodic memory: batch embed drain failed: {err}");
                failed
            }
        },
        Step::OwnWords(before) => match drain_own_words(history, emb, before, DEFAULT_BATCH_CHUNKS, max_bot_bytes).await {
            Ok((stats, _)) if stats.embed_error.is_some() => {
                if let Some(err) = stats.embed_error {
                    eprintln!(
                        "SwarmHub episodic memory: own-words embed failed ({}): {err}",
                        err.degraded_code()
                    );
                }
                failed
            }
            Ok((stats, _)) if stats.yielded_to_foreground => yielded,
            Ok((stats, next)) => {
                if stats.no_room > 0 {
                    eprintln!("SwarmHub episodic memory: {} own-words vectors left out, the bot is at its storage cap.", stats.no_room);
                }
                backlog.own_words_done(next);
                if next.is_none() {
                    eprintln!("SwarmHub episodic memory: every older episode was looked at for a vector of the person's own words.");
                }
                Worked::default()
            }
            Err(err) => {
                eprintln!("SwarmHub episodic memory: own-words embed drain failed: {err}");
                failed
            }
        },
        Step::Rest => Worked::default(),
    }
}

/// Stores the person's messages that are in no episode: steers the server did not hear of again, and messages that
/// got no reply. Finding them only reads; each one is a short write of its own, so a delivery never waits for the
/// whole round.
pub(super) async fn store_missed(history: &History, days: i64) {
    let history = history.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let found = history.read_snapshot(|db| {
            let mut found = steers::missed(db, history::now(), days)?;
            found.extend(steers::unanswered(db, history::now(), days)?);
            Ok(found)
        });
        for id in found.unwrap_or_default() {
            if let Ok(db) = history.db() {
                let _ = steers::store(&db, id, DEFAULT_MAX_BOT_STORAGE_BYTES);
            }
        }
    })
    .await;
}

/// Spawns the startup backfill task and notifies `worker_notify()` on completion so an idle
/// embedding loop wakes up for newly inserted rows.
pub(super) fn spawn_startup_backfill<F, Fut>(run: F) -> tokio::task::JoinHandle<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        run().await;
        worker_notify().notify_one();
    })
}

async fn run_startup_backfill(history: History) {
    let h_bf = history.clone();
    match tokio::task::spawn_blocking(move || {
        ingest::backfill_beside_requests(&h_bf, history::now(), DEFAULT_BACKFILL_DAYS)
    })
    .await
    {
        Ok(Ok(0)) => {}
        Ok(Ok(inserted)) => {
            eprintln!("SwarmHub episodic memory: startup backfill added {inserted} episodes.");
        }
        Ok(Err(err)) => {
            eprintln!("SwarmHub episodic memory: startup backfill failed: {err}");
        }
        Err(err) => {
            eprintln!("SwarmHub episodic memory: startup backfill task failed: {err}");
        }
    }
    store_missed(&history, DEFAULT_BACKFILL_DAYS).await;
}

/// Runs startup repairs, launches `startup_backfill` in a separate background task (without
/// waiting on it), and returns the initial embedding `Backlog` so pending episodes start draining
/// immediately.
pub(super) async fn prepare_worker_after_repairs<F, Fut>(
    history: &History,
    startup_backfill: F,
) -> Backlog
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    // Before anything is read, embedded or added: episodes an earlier version stored with a secret in them.
    let h_sec = history.clone();
    match tokio::task::spawn_blocking(move || repair::hide_stored_secrets(&h_sec)).await {
        Ok(Ok(0)) => {}
        Ok(Ok(hidden)) => eprintln!("SwarmHub episodic memory: took secrets out of {hidden} stored episodes."),
        _ => eprintln!("SwarmHub episodic memory: the look for secrets in stored episodes did not finish."),
    }

    // Then the notes of SwarmHub that an earlier version took for something that was said.
    let h_notes = history.clone();
    match tokio::task::spawn_blocking(move || repair::clean_stored_notes(&h_notes)).await {
        Ok(Ok(0)) => {}
        Ok(Ok(cleaned)) => eprintln!("SwarmHub episodic memory: took SwarmHub's notes out of {cleaned} stored episodes."),
        _ => eprintln!("SwarmHub episodic memory: the look for SwarmHub's notes in stored episodes did not finish."),
    }

    // One-time idempotent 14-day startup backfill and initial missed-message scan run in a
    // separate task so already-pending episodes begin embedding immediately.
    spawn_startup_backfill(startup_backfill);

    let h_init = history.clone();
    let initial_pending = tokio::task::spawn_blocking(move || {
        h_init.read_snapshot(pending_count).unwrap_or(0)
    })
    .await
    .unwrap_or(0);
    Backlog::new(initial_pending)
}

/// Spawns the single background worker handling:
/// 0. At startup, secrets and SwarmHub's notes that an earlier version stored.
/// 1. Idempotent startup 14-day pilot backfill (in a separate task so it never blocks embedding
///    of already-pending episodes), and the messages that got no reply, then and every ten minutes.
/// 2. Periodic + threshold-triggered `bge-m3` batch embedding with foreground yield & backoff.
/// 3. Index cards for the person's messages, one at a time, when nothing is left to embed (`cards`).
/// 4. Periodic 90-day TTL pruning.
pub(crate) fn start_background_worker(history: History) {
    tokio::spawn(async move {
        tokio::time::sleep(STARTUP_BACKFILL_DELAY).await;
        if !is_feature_enabled() {
            return;
        }

        let h_bf = history.clone();
        let mut backlog = prepare_worker_after_repairs(&history, move || run_startup_backfill(h_bf)).await;
        let mut last_unanswered = tokio::time::Instant::now();
        let mut consecutive_failures: u32 = 0;
        let writer = cards::configured_writer();
        let mut cards = cards::Cards::new();
        let mut yielded_recently = false;
        // Nothing can be embedded for now: wait the long interval, whatever is left to do.
        let mut paused = false;
        let mut last_flush = tokio::time::Instant::now();
        let mut last_prune = tokio::time::Instant::now();

        loop {
            let more = backlog.waiting() || (writer.is_some() && cards.waiting());
            match plan_worker_wait(consecutive_failures, more && !paused, yielded_recently) {
                WorkerWait::Backoff(dur) => {
                    tokio::time::sleep(dur).await;
                }
                WorkerWait::YieldRetry(dur) => {
                    tokio::time::sleep(dur).await;
                    yielded_recently = false;
                }
                WorkerWait::BacklogPace(dur) => {
                    tokio::time::sleep(dur).await;
                }
                WorkerWait::Idle(dur) => {
                    tokio::select! {
                        _ = tokio::time::sleep(dur) => {}
                        _ = worker_notify().notified() => {}
                    }
                }
            }

            paused = !is_feature_enabled();
            if paused {
                continue;
            }
            if history::now() < ACTIVE_UNTIL_MS.load(Ordering::Acquire) {
                warm_if_cold();
            }

            // Periodic 90-day TTL cleanup (at most once every 6 hours).
            if last_prune.elapsed() >= Duration::from_secs(6 * 3600) {
                let h_prune = history.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(db) = h_prune.db() {
                        let _ = ingest::prune_expired_episodes(
                            &db,
                            history::now(),
                            DEFAULT_RETENTION_DAYS,
                        );
                    }
                })
                .await;
                last_prune = tokio::time::Instant::now();
            }

            if last_unanswered.elapsed() >= UNANSWERED_INTERVAL {
                store_missed(&history, UNANSWERED_DAYS).await;
                last_unanswered = tokio::time::Instant::now();
            }

            let Some(emb) = configured_embedder() else {
                // FTS5-only mode (`SWARMHUB_EPISODIC_EMBED_URL=off` or invalid/non-local).
                paused = true;
                continue;
            };
            let done = work_once(&history, emb, &mut backlog, last_flush.elapsed() < MAX_SMALL_QUEUE_WAIT,
                DEFAULT_MAX_BOT_STORAGE_BYTES).await;
            yielded_recently = done.yielded;
            if done.failed {
                consecutive_failures = consecutive_failures.saturating_add(1);
            } else if !done.yielded {
                consecutive_failures = 0;
            }
            if done.flushed {
                last_flush = tokio::time::Instant::now();
                cards.look_again();
            }
            // Vectors first: they take a hundredth of the time, and embedding is what clears a new episode of secrets.
            if let Some(writer) = writer
                && !done.failed && !done.yielded && !backlog.waiting()
            {
                yielded_recently = cards.work_once(&history, writer).await == cards::Round::Yielded;
            }
        }
    });
}
