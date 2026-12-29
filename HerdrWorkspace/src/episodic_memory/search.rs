//! Caller-scoped hybrid retrieval (`memory_search`) combining FTS5 BM25 + `bge-m3` cosine
//! similarity (`ranking`) + 14-day recency decay, backed by a bounded global `f16` LRU vector cache
//! (`super::vector_cache_max_bytes`, 128 MiB unless set otherwise) with zero cross-bot leakage.

use super::{
    CONFLICT_RULE, SearchCommand, embed::{ForegroundQueryGuard, OWN_WORDS_CHUNK},
    handoff::Handoff, ingest, ranking::{self, Arm, Voice}, steers,
};
use crate::{
    history::History,
    project_notes::embedder::Embedder,
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

const RECENCY_FLOOR: f64 = 0.35;
const RECENCY_WEIGHT: f64 = 0.65;
const RECENCY_HALF_LIFE_DAYS: f64 = 14.0;
const MS_PER_DAY: f64 = 86_400_000.0;

/// How far down each method looks for the person's own messages.
const ARM_DEPTH: usize = 1_000;
/// Meaning looks at every vector anyway, and most of what stands between is the bot's own reports.
const VECTOR_DEPTH: usize = 2_500;
/// Words of a query whose episodes are counted one by one.
const MAX_COUNTED_WORDS: usize = 12;
const MIN_SIMILARITY: f32 = 0.15;
/// Nearly as close as the closest episode.
const NEAR_SIMILARITY: f32 = 0.15;
/// How many vectors the mean of all of them (`Centre`) starts with at nothing. With few messages the mean
/// says more about each of them than about what they share; with hundreds this changes nothing.
const CENTRE_PRIOR: f32 = 16.0;
/// Share of the best BM25 value that still counts as a strong text match.
const NEAR_BM25: f64 = 0.4;
/// Scored episodes that are read in full to fill the answer.
const MAX_READ: usize = 60;

/// How many of the first hits are checked for a later decision, and how many decisions may move up.
const ANSWERS_CHECKED: usize = 3;
const MAX_LIFTED: usize = 2;
/// What the person says within this time after an answer can be about it without naming it.
const REACTION_MS: i64 = 60 * 60_000;
/// A later decision among the hits must be at least this strong next to the earlier answer.
const LIFT_FROM: f64 = 0.6;
/// The evidence of a hit that both methods found.
const HYBRID: &str = "hybrid";

#[derive(Debug, Clone, Serialize)]
pub(crate) struct VectorCoverage {
    pub(crate) indexed: usize,
    pub(crate) total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SearchMeta {
    pub(crate) layer: &'static str,
    pub(crate) authority: &'static str,
    pub(crate) conflict_rule: &'static str,
    pub(crate) bot_id: String,
    pub(crate) degraded: Vec<&'static str>,
    #[serde(skip)]
    pub(crate) embed_latency_ms: u64,
    #[serde(skip)]
    pub(crate) warm: bool,
    #[serde(skip)]
    pub(crate) stages: Stages,
    pub(crate) vector_coverage: VectorCoverage,
    pub(crate) latency_ms: u64,
    /// Only for a search in another bot's memory (`memory search --bot`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) read_only: Option<ReadOnly>,
}

/// What a measuring search wants to know of the server's side. Nothing it finds counts as used.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReadOnly {
    pub(crate) server_elapsed_ms: u64,
    pub(crate) embed_ms: u64,
    pub(crate) warm: bool,
}

/// Where the time of one search went. Each read is split into the wait for a thread and the work itself: the
/// first points at a server out of threads, the second at a slow disk.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Stages {
    look: ReadTime,
    prefetch: ReadTime,
    embed_ms: u64,
    rank: ReadTime,
}

#[derive(Debug, Clone, Copy, Default)]
struct ReadTime {
    waited_ms: u64,
    ran_ms: u64,
}

impl std::fmt::Display for Stages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { look, prefetch, embed_ms, rank } = self;
        write!(f, "look={}+{}ms prefetch={}+{}ms embed={embed_ms}ms rank={}+{}ms (wait+work, prefetch runs beside embed)",
            look.waited_ms, look.ran_ms, prefetch.waited_ms, prefetch.ran_ms, rank.waited_ms, rank.ran_ms)
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SearchHit {
    pub(crate) episode_id: i64,
    pub(crate) kind: String,
    pub(crate) created_at: String,
    pub(crate) age: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) task_origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_journal_id: Option<i64>,
    pub(crate) title: String,
    pub(crate) snippet: String,
    pub(crate) score: f64,
    pub(crate) evidence: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SearchResponse {
    pub(crate) hits: Vec<SearchHit>,
    pub(crate) meta: SearchMeta,
}

/// Compact per-bot `f16` vector index (`2,048 B` per 1024-dim chunk — half the RAM of `f32`).
#[derive(Debug, Clone)]
pub(crate) struct BotVectorIndex {
    dim: usize,
    episode_ids: Vec<i64>,
    /// Which rows are the vector of the person's own words.
    own_words: Vec<bool>,
    /// Flat row-major IEEE-754 `f16` values (`episode_ids.len() * dim`).
    f16_data: Vec<u16>,
}

/// One vector for the resident index: its episode, whether it is the one of the person's own words, and its `f16` bytes.
pub(crate) type VectorRow = (i64, bool, Vec<u8>);

impl BotVectorIndex {
    /// What the index takes in memory. Loading and patching leave no spare room, so the lengths tell it.
    pub(crate) fn byte_size(&self) -> usize {
        self.episode_ids.len() * (std::mem::size_of::<i64>() + std::mem::size_of::<bool>())
            + self.f16_data.len() * std::mem::size_of::<u16>()
    }

    #[cfg(test)]
    pub(crate) fn load(db: &Connection, bot_id: &str) -> rusqlite::Result<Self> {
        Self::load_with_dim(db, bot_id, None)
    }

    pub(crate) fn load_for_dim(
        db: &Connection,
        bot_id: &str,
        expected_dim: usize,
    ) -> rusqlite::Result<Self> {
        Self::load_with_dim(db, bot_id, Some(expected_dim))
    }

    fn load_with_dim(
        db: &Connection,
        bot_id: &str,
        expected_dim: Option<usize>,
    ) -> rusqlite::Result<Self> {
        if expected_dim == Some(0) {
            return Ok(Self {
                dim: 0,
                episode_ids: Vec::new(),
                own_words: Vec::new(),
                f16_data: Vec::new(),
            });
        }
        let dim_sql = expected_dim.map(|d| d as i64);
        let mut stmt = db.prepare_cached(LOAD_VECTORS_SQL)?;
        let rows = stmt.query_map(params![bot_id, dim_sql], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?.max(0) as usize,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, i64>(3)? == OWN_WORDS_CHUNK,
            ))
        })?;
        let mut dim: usize = expected_dim.unwrap_or(0);
        let mut episode_ids = Vec::new();
        let mut own_words = Vec::new();
        let mut f16_data = Vec::new();
        for row in rows {
            let (ep_id, row_dim, blob, own) = row?;
            if row_dim == 0 || blob.len() != row_dim * 2 {
                continue;
            }
            if dim == 0 {
                dim = row_dim;
            } else if row_dim != dim {
                continue;
            }
            episode_ids.push(ep_id);
            own_words.push(own);
            f16_data.reserve(dim);
            for chunk in blob.chunks_exact(2) {
                f16_data.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
        }
        // A vector that grew row by row can hold twice what it needs, which the budget of the cache would not see.
        episode_ids.shrink_to_fit();
        own_words.shrink_to_fit();
        f16_data.shrink_to_fit();
        Ok(Self {
            dim,
            episode_ids,
            own_words,
            f16_data,
        })
    }

    /// Takes out the rows of the `removed` episodes and adds others. `false`: a vector of another size was added.
    fn patch(&mut self, removed: &[i64], added: &[VectorRow]) -> bool {
        if added.iter().any(|(_, _, blob)| blob.len() != self.dim * 2) {
            return false;
        }
        let gone: std::collections::HashSet<i64> = removed.iter().copied().collect();
        let mut kept = 0;
        for row in 0..self.episode_ids.len() {
            if !gone.contains(&self.episode_ids[row]) {
                if kept != row {
                    self.episode_ids[kept] = self.episode_ids[row];
                    self.own_words[kept] = self.own_words[row];
                    self.f16_data.copy_within(row * self.dim..(row + 1) * self.dim, kept * self.dim);
                }
                kept += 1;
            }
        }
        self.episode_ids.truncate(kept);
        self.own_words.truncate(kept);
        self.f16_data.truncate(kept * self.dim);
        self.episode_ids.reserve_exact(added.len());
        self.own_words.reserve_exact(added.len());
        self.f16_data.reserve_exact(added.len() * self.dim);
        for (id, own, blob) in added {
            let row = f16_row(blob);
            let dup = self.episode_ids.iter().enumerate().any(|(idx, ep)| {
                *ep == *id && self.own_words[idx] == *own && self.row(idx) == row.as_slice()
            });
            if !dup {
                self.episode_ids.push(*id);
                self.own_words.push(*own);
                self.f16_data.extend(row);
            }
        }
        true
    }

    fn row(&self, at: usize) -> &[u16] {
        &self.f16_data[at * self.dim..(at + 1) * self.dim]
    }

    /// The mean of the vectors of one kind, and `query` seen from there. `own`: those of the person's own words, or
    /// else those of whole episodes. Both kinds share a large part, but not the same one.
    fn centre(&self, query: &[f32], own: bool) -> Option<Centre> {
        if self.dim == 0 || query.len() != self.dim {
            return None;
        }
        let mut mean = vec![0.0f32; self.dim];
        let mut rows = 0;
        for at in (0..self.own_words.len()).filter(|at| self.own_words[*at] == own) {
            mean.iter_mut().zip(self.row(at)).for_each(|(sum, &bits)| *sum += half(bits));
            rows += 1;
        }
        let share = 1.0 / (rows as f32 + CENTRE_PRIOR);
        mean.iter_mut().for_each(|value| *value *= share);
        Centre::new(mean, query)
    }

    /// How close each candidate episode in `ids` (sorted ascending) is to the query as a whole, seen from the mean of
    /// all whole-episode vectors. Its best part counts.
    fn whole_closeness(&self, query: &[f32], ids: &[i64]) -> HashMap<i64, f32> {
        debug_assert!(ids.windows(2).all(|pair| pair[0] <= pair[1]));
        let mut closest = HashMap::with_capacity(ids.len());
        if ids.is_empty() {
            return closest;
        }
        let Some(centre) = self.centre(query, false) else { return closest };
        for at in (0..self.own_words.len())
            .filter(|at| !self.own_words[*at] && ids.binary_search(&self.episode_ids[*at]).is_ok())
        {
            let closeness = centre.closeness(self.row(at));
            closest.entry(self.episode_ids[at])
                .and_modify(|best: &mut f32| *best = best.max(closeness))
                .or_insert(closeness);
        }
        closest
    }

    /// Scans cosine similarity (dot product over unit-normalized vectors), returning max score per `episode_id`.
    pub(crate) fn cosine_scores(&self, query: &[f32]) -> Vec<(i64, f32)> {
        if self.dim == 0 || query.len() != self.dim || self.episode_ids.is_empty() {
            return Vec::new();
        }
        let mut best: HashMap<i64, f32> = HashMap::new();
        for (idx, &ep_id) in self.episode_ids.iter().enumerate() {
            let dot = dot_f16(query, self.row(idx));
            if dot.is_finite() {
                best.entry(ep_id)
                    .and_modify(|cur| {
                        if dot > *cur {
                            *cur = dot;
                        }
                    })
                    .or_insert(dot);
            }
        }
        let mut scored: Vec<(i64, f32)> = best.into_iter().collect();
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.0.cmp(&a.0))
        });
        scored
    }
}

/// Where the person's messages to a bot (or the bot's whole episodes) lie on average, and the query as seen from there.
///
/// All of these messages are alike in some ways: one person, one tone, the same few projects. In the pilot this shared
/// part is 0.65 to 0.68 of the length of each vector, and 0.72 to 0.77 for whole episodes. With the plain cosine a
/// message near the average is therefore close to every question, and it stood above the one short message that says what
/// was asked for. Seen from the average, only what sets a message apart is compared.
struct Centre {
    mean: Vec<f32>,
    /// From the mean to the query, as a unit vector.
    query: Vec<f32>,
    query_at_mean: f32,
    /// Squared length of the mean.
    size: f32,
}

impl Centre {
    fn new(mean: Vec<f32>, query: &[f32]) -> Option<Self> {
        let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f32>();
        let size = dot(&mean, &mean);
        let mut query: Vec<f32> = query.iter().zip(&mean).map(|(query, mean)| query - mean).collect();
        let length = dot(&query, &query).sqrt();
        // The mean of unit vectors is never longer than one: anything else is a broken vector.
        if !(size <= 1.0 && length.is_finite() && length > 1e-3) {
            return None;
        }
        query.iter_mut().for_each(|value| *value /= length);
        let query_at_mean = dot(&query, &mean);
        Some(Self { mean, query, query_at_mean, size })
    }

    /// The cosine between the query and the unit vector `row`, both seen from the mean.
    fn closeness(&self, row: &[u16]) -> f32 {
        let length = (1.0 - 2.0 * dot_f16(&self.mean, row) + self.size).max(0.0).sqrt();
        let closeness = (dot_f16(&self.query, row) - self.query_at_mean) / length;
        // A message that is exactly the mean says nothing of its own.
        if length > 1e-3 && closeness.is_finite() { closeness } else { 0.0 }
    }
}

fn f16_row(blob: &[u8]) -> Vec<u16> {
    blob.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect()
}

/// Finite `f16` to `f32` without branches, so that the loop below runs on vector registers.
#[inline(always)]
fn half(bits: u16) -> f32 {
    let magnitude = f32::from_bits(u32::from(bits & 0x7fff) << 13) * f32::from_bits(0x7780_0000);
    f32::from_bits(magnitude.to_bits() | (u32::from(bits & 0x8000) << 16))
}

fn dot_f16(query: &[f32], row: &[u16]) -> f32 {
    const LANES: usize = 16;
    let mut sums = [0.0f32; LANES];
    let (q, h) = (query.chunks_exact(LANES), row.chunks_exact(LANES));
    let tail: f32 = q.remainder().iter().zip(h.remainder()).map(|(&q, &h)| q * half(h)).sum();
    for (q, h) in q.zip(h) {
        for lane in 0..LANES {
            sums[lane] += q[lane] * half(h[lane]);
        }
    }
    tail + sums.iter().sum::<f32>()
}

/// Bounded global LRU vector cache. The budget is one for all bots: the least recently searched one goes first.
pub(crate) struct BoundedVectorLru {
    max_bytes: usize,
    total_bytes: usize,
    tick: u64,
    generations: HashMap<String, u64>,
    entries: HashMap<String, (u64, Arc<BotVectorIndex>)>,
}

impl BoundedVectorLru {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            total_bytes: 0,
            tick: 0,
            generations: HashMap::new(),
            entries: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn generation(&self, bot_id: &str) -> u64 {
        self.generations.get(bot_id).copied().unwrap_or(0)
    }

    pub(crate) fn get_for_dim(
        &mut self,
        bot_id: &str,
        expected_dim: usize,
    ) -> Option<Arc<BotVectorIndex>> {
        self.tick = self.tick.wrapping_add(1);
        let t = self.tick;
        if let Some((last_used, idx)) = self.entries.get_mut(bot_id)
            && idx.dim == expected_dim
        {
            *last_used = t;
            return Some(Arc::clone(idx));
        }
        None
    }

    pub(crate) fn put_if_generation(
        &mut self,
        bot_id: String,
        expected_gen: u64,
        index: impl Into<Arc<BotVectorIndex>>,
    ) -> bool {
        if self.generation(&bot_id) != expected_gen {
            return false;
        }
        self.put(bot_id, index);
        true
    }

    /// Keeps a resident index resident when a few of its episodes change.
    fn patch(&mut self, bot_id: &str, removed: &[i64], added: &[VectorRow]) {
        let generation = self.generations.entry(bot_id.to_owned()).or_insert(0);
        *generation = generation.wrapping_add(1);
        if let Some((_, mut index)) = self.entries.remove(bot_id) {
            self.total_bytes = self.total_bytes.saturating_sub(index.byte_size());
            if Arc::make_mut(&mut index).patch(removed, added) {
                self.put(bot_id.to_owned(), index);
            }
        }
    }

    pub(crate) fn put(&mut self, bot_id: String, index: impl Into<Arc<BotVectorIndex>>) {
        let index = index.into();
        let size = index.byte_size();
        if let Some((_, old)) = self.entries.remove(&bot_id) {
            self.total_bytes = self.total_bytes.saturating_sub(old.byte_size());
        }
        // If a single bot exceeds the global RAM budget on its own, stream without retaining in RAM.
        if size > self.max_bytes {
            return;
        }
        while self.total_bytes + size > self.max_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((_, evicted)) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.byte_size());
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.total_bytes += size;
        self.entries.insert(bot_id, (self.tick, index));
    }

    pub(crate) fn invalidate(&mut self, bot_id: &str) {
        let generation = self.generations.entry(bot_id.to_owned()).or_insert(0);
        *generation = generation.wrapping_add(1);
        if let Some((_, old)) = self.entries.remove(bot_id) {
            self.total_bytes = self.total_bytes.saturating_sub(old.byte_size());
        }
    }
}

fn global_vector_cache() -> &'static Mutex<BoundedVectorLru> {
    static CACHE: OnceLock<Mutex<BoundedVectorLru>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedVectorLru::new(super::vector_cache_max_bytes())))
}

pub(crate) fn invalidate_bot_cache(bot_id: &str) {
    if let Ok(mut cache) = global_vector_cache().lock() {
        cache.invalidate(bot_id);
    }
}

/// Puts `added` in the place of all rows of the same episodes, and takes the `removed` ones out.
pub(crate) fn update_bot_cache(bot_id: &str, removed: &[i64], added: &[VectorRow]) {
    let gone: Vec<i64> = removed.iter().copied().chain(added.iter().map(|(id, ..)| *id)).collect();
    if let Ok(mut cache) = global_vector_cache().lock() {
        cache.patch(bot_id, &gone, added);
    }
}

/// Adds rows to episodes that keep the ones they have.
pub(crate) fn extend_bot_cache(bot_id: &str, added: &[VectorRow]) {
    if let Ok(mut cache) = global_vector_cache().lock() {
        cache.patch(bot_id, &[], added);
    }
}

fn get_or_load_bot_vectors(
    db: &Connection,
    bot_id: &str,
    expected_dim: usize,
) -> rusqlite::Result<(Arc<BotVectorIndex>, bool)> {
    let observed_gen = if let Ok(mut cache) = global_vector_cache().lock() {
        if let Some(hit) = cache.get_for_dim(bot_id, expected_dim) {
            return Ok((hit, true));
        }
        Some(cache.generation(bot_id))
    } else {
        None
    };
    let loaded = Arc::new(BotVectorIndex::load_for_dim(db, bot_id, expected_dim)?);
    if let Some(generation) = observed_gen
        && let Ok(mut cache) = global_vector_cache().lock()
    {
        cache.put_if_generation(bot_id.to_owned(), generation, Arc::clone(&loaded));
    }
    Ok((loaded, false))
}

/// Exact spec Section 1 recency decay factor: `0.35 + 0.65 * 2^(-delta_t / 14d)`.
pub(crate) fn recency_decay(now_ms: i64, created_ms: i64) -> f64 {
    let age_days = ((now_ms - created_ms).max(0) as f64) / MS_PER_DAY;
    RECENCY_FLOOR + RECENCY_WEIGHT * 2.0_f64.powf(-age_days / RECENCY_HALF_LIFE_DAYS)
}

/// Folds Polish `ł`/`Ł` -> `l` and extracts clean alphanumeric tokens for safe FTS5 matching.
pub(crate) fn tokenize_query(query: &str) -> Vec<String> {
    let folded = query.replace(['ł', 'Ł'], "l");
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in folded.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            if cur.chars().count() >= 2 || cur.chars().all(|c| c.is_ascii_digit()) {
                tokens.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty() && (cur.chars().count() >= 2 || cur.chars().all(|c| c.is_ascii_digit())) {
        tokens.push(cur);
    }
    // Deduplicate while preserving order.
    let mut deduped = Vec::new();
    for t in tokens {
        if !deduped.contains(&t) {
            deduped.push(t);
        }
    }
    deduped
}

// `archived_ms` and `embed_state` lie behind the body in a row, on overflow pages. Looking at them for
// each matching row read the text of nearly every episode of every bot, twice for each search. The
// index `bot_episodes_search_meta` (`super::INDEXES`) holds all that these three queries need; SQLite
// prefers the row itself for a lookup by id, so they name the index.

/// Whether the person started it. A launch from before `task_origin` has none but knows its task.
macro_rules! from_person {
    () => {
        "(e.kind = 'turn_pair' AND (e.task_origin IS 'user' OR (e.task_origin IS NULL AND e.source_task_id IS NOT NULL)))"
    };
}

pub(crate) const RUN_FTS_ARM_SQL: &str = concat!(
    "SELECT e.id, ", from_person!(), ", bm25(bot_episodes_fts, 0.0, 2.0, 1.0) AS strength
         FROM bot_episodes_fts f
         CROSS JOIN bot_episodes e INDEXED BY bot_episodes_search_meta ON e.id = f.rowid
         WHERE bot_episodes_fts MATCH ?1
           AND e.bot_id = ?2
           AND e.archived_ms IS NULL
           AND e.embed_state != 'skipped_secret'
           AND (?3 IS NULL OR e.kind = ?3)
           AND (?4 IS NULL OR e.created_ms >= ?4)
         ORDER BY strength ASC, e.created_ms DESC
         LIMIT ?5");

const LOAD_VECTORS_SQL: &str = "SELECT c.episode_id, c.dim, c.vector, c.chunk_index
         FROM bot_episode_chunks c
         CROSS JOIN bot_episodes e INDEXED BY bot_episodes_search_meta ON e.id = c.episode_id
         WHERE c.bot_id = ?1 AND e.bot_id = ?1
           AND e.archived_ms IS NULL AND e.embed_state != 'skipped_secret'
           AND (?2 IS NULL OR c.dim = ?2)
         ORDER BY c.episode_id ASC, c.chunk_index ASC";

/// Every episode of the bot with one word.
const WITH_WORD_SQL: &str = "SELECT e.id FROM bot_episodes_fts f
         CROSS JOIN bot_episodes e INDEXED BY bot_episodes_search_meta ON e.id = f.rowid
         WHERE bot_episodes_fts MATCH ?1 AND e.bot_id = ?2
           AND e.archived_ms IS NULL AND e.embed_state != 'skipped_secret'";

const SEARCHABLE_SQL: &str = concat!(
    "SELECT ", from_person!(), "
         FROM bot_episodes e INDEXED BY bot_episodes_search_meta
         WHERE e.id = ?1 AND e.bot_id = ?2
           AND e.archived_ms IS NULL AND e.embed_state != 'skipped_secret'
           AND (?3 IS NULL OR e.kind = ?3)
           AND (?4 IS NULL OR e.created_ms >= ?4)");

/// Episodes of the person with no vector of their own words, newest first. The index holds every flag it looks at.
pub(super) const WITHOUT_OWN_WORDS_SQL: &str = concat!(
    "SELECT e.id FROM bot_episodes e INDEXED BY bot_episodes_search_meta
         WHERE e.id < ?1 AND e.archived_ms IS NULL AND e.embed_state = 'embedded'
           AND ", from_person!(), "
           AND NOT EXISTS (SELECT 1 FROM bot_episode_chunks c WHERE c.episode_id = e.id AND c.chunk_index = ?2)
         ORDER BY e.id DESC
         LIMIT ?3");

/// Episodes of the person with no index card of this format (`cards`), newest first. Looks at the same flags.
pub(super) const WITHOUT_CARD_SQL: &str = concat!(
    "SELECT e.id FROM bot_episodes e INDEXED BY bot_episodes_search_meta
         WHERE e.id < ?1 AND e.archived_ms IS NULL AND e.embed_state = 'embedded'
           AND ", from_person!(), "
           AND NOT EXISTS (SELECT 1 FROM bot_episode_cards c WHERE c.episode_id = e.id AND c.format = ?2)
         ORDER BY e.id DESC
         LIMIT ?3");

const SAID_AFTER_SQL: &str = concat!(
    "SELECT e.id FROM bot_episodes e
         WHERE e.bot_id = ?1 AND e.archived_ms IS NULL AND e.created_ms > ?2 AND e.created_ms <= ?3
           AND ", from_person!(), "
         ORDER BY e.created_ms ASC, e.id ASC
         LIMIT 4");

pub(crate) fn fts_match_expr(tokens: &[String], joiner: &str) -> Option<String> {
    if tokens.is_empty() {
        return None;
    }
    let parts: Vec<String> = tokens
        .iter()
        .map(|t| {
            let escaped = t.replace('"', "\"\"");
            if t.chars().count() >= 3 {
                format!("\"{escaped}\"*")
            } else {
                format!("\"{escaped}\"")
            }
        })
        .collect();
    Some(parts.join(joiner))
}

/// One text match: the episode, whether it is from the person, and its BM25 value (lower is better).
type TextHit = (i64, bool, f64);

fn run_fts_arm(
    db: &Connection,
    bot_id: &str,
    fts_expr: &str,
    kind_sql: Option<&str>,
    since_ms: Option<i64>,
    cap: usize,
) -> rusqlite::Result<Vec<TextHit>> {
    // CROSS JOIN forces SQLite (bundled with ENABLE_STAT4 and no sqlite_stat1/stat4 on
    // bot_episodes) to scan bot_episodes_fts ONCE as the outer loop and look each episode up
    // by its id, preventing join-order inversion.
    let mut stmt = db.prepare_cached(RUN_FTS_ARM_SQL)?;
    let rows = stmt
        .query_map(
            params![fts_expr, bot_id, kind_sql, since_ms, cap as i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The text matches and how much of the query each of them holds. No entry: all of it.
#[derive(Debug, Default)]
struct TextArm {
    places: Arm,
    coverage: HashMap<i64, f64>,
}

impl TextArm {
    fn coverage(&self, id: i64) -> f64 {
        if self.coverage.is_empty() { 1.0 } else { self.coverage.get(&id).copied().unwrap_or(0.0) }
    }
}

/// Text matches: episodes with every word first, then those with some of them.
fn lexical_arm(
    db: &Connection,
    bot_id: &str,
    words: &[String],
    kind_sql: Option<&str>,
    since_ms: Option<i64>,
) -> rusqlite::Result<TextArm> {
    let mut found: Vec<TextHit> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let joiners: &[&str] = if words.len() >= 2 { &[" AND ", " OR "] } else { &[" AND "] };
    for joiner in joiners {
        let Some(expr) = fts_match_expr(words, joiner) else { break };
        for hit in run_fts_arm(db, bot_id, &expr, kind_sql, since_ms, ARM_DEPTH)? {
            if seen.insert(hit.0) {
                found.push(hit);
            }
        }
    }
    let best = found.iter().map(|hit| hit.2).fold(0.0, f64::min);
    let mut coverage = HashMap::new();
    if words.len() >= 2 && !found.is_empty() {
        let mut stmt = db.prepare_cached(WITH_WORD_SQL)?;
        let mut with = Vec::new();
        for word in words.iter().take(MAX_COUNTED_WORDS) {
            let Some(expr) = fts_match_expr(std::slice::from_ref(word), "") else { continue };
            with.push(stmt.query_map(params![expr, bot_id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?);
        }
        coverage = ranking::coverage(&with, vector_coverage_for_bot(db, bot_id)?.total);
    }
    let places = Arm::from_rows(found.into_iter().map(|(id, person, strength)| (id, person, strength <= best * NEAR_BM25)));
    Ok(TextArm { places, coverage })
}

/// Episodes by meaning, without those the filters leave out. Returns the arm and the highest
/// similarity among episodes that passed `kind_sql` / `since_ms` filtering.
fn vector_arm(
    db: &Connection,
    bot_id: &str,
    scores: &[(i64, f32)],
    kind_sql: Option<&str>,
    since_ms: Option<i64>,
) -> rusqlite::Result<(Arm, f32)> {
    let mut best: Option<f32> = None;
    let mut stmt = db.prepare_cached(SEARCHABLE_SQL)?;
    let mut found = Vec::new();
    for &(id, similarity) in scores.iter().take_while(|(_, similarity)| *similarity > MIN_SIMILARITY) {
        let person: Option<bool> =
            stmt.query_row(params![id, bot_id, kind_sql, since_ms], |r| r.get(0)).optional()?;
        if let Some(person) = person {
            let top = *best.get_or_insert(similarity);
            found.push((id, person, similarity >= top - NEAR_SIMILARITY));
        }
        // Further down nothing takes a place any more: not among the first, and not near enough for the person's.
        let far = best.is_some_and(|top| similarity < top - NEAR_SIMILARITY) && found.len() >= ranking::CANDIDATES;
        if far || found.len() >= VECTOR_DEPTH {
            break;
        }
    }
    Ok((Arm::from_rows(found), best.unwrap_or(0.0)))
}

/// The vector of the person's own words, which comes before those of the whole episode, or else the first of these.
const OWN_VECTOR_SQL: &str = "SELECT vector, chunk_index FROM bot_episode_chunks WHERE episode_id = ?1 AND dim = ?2
         ORDER BY chunk_index LIMIT 1";
/// Remaining chunks for multi-chunk `Voice::Message` episodes without a separate own-words vector.
const REST_VECTORS_SQL: &str = "SELECT vector FROM bot_episode_chunks WHERE episode_id = ?1 AND dim = ?2
         AND chunk_index > ?3 ORDER BY chunk_index";

/// How close the person's own words in an episode are to the query.
#[derive(Debug, Clone, Copy)]
struct OwnWords {
    /// The plain cosine, which says whether the search found them at all.
    similarity: f32,
    /// The one without what all messages share (`Centre`), which says in what order.
    closeness: f32,
}

/// `None`: not from the person, or not known yet. `whole`: the similarity of the episode, which is nothing but
/// these words when they have no vector of their own.
fn own_similarity(
    db: &Connection, hit: &Scored, query: &[f32], centre: Option<&Centre>, whole: Option<f32>,
) -> rusqlite::Result<Option<OwnWords>> {
    if !hit.voice.is_person() {
        return Ok(None);
    }
    let first: Option<(Vec<u8>, i64)> = db.prepare_cached(OWN_VECTOR_SQL)?
        .query_row(params![hit.id, query.len() as i64], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((blob, chunk)) = first.filter(|(blob, _)| blob.len() == query.len() * 2) else { return Ok(None) };
    let row = f16_row(&blob);
    let Some(similarity) = (if chunk == OWN_WORDS_CHUNK {
        Some(dot_f16(query, &row)).filter(|dot| dot.is_finite())
    } else {
        whole.filter(|_| hit.voice == Voice::Message)
    }) else {
        return Ok(None);
    };
    let closeness = match centre {
        None => similarity,
        Some(centre) => {
            let mut best = centre.closeness(&row);
            if chunk != OWN_WORDS_CHUNK {
                let mut rest = db.prepare_cached(REST_VECTORS_SQL)?;
                let rows = rest.query_map(params![hit.id, query.len() as i64, chunk], |r| r.get::<_, Vec<u8>>(0))?;
                for extra in rows {
                    let blob = extra?;
                    if blob.len() == query.len() * 2 {
                        best = best.max(centre.closeness(&f16_row(&blob)));
                    }
                }
            }
            best
        }
    };
    Ok(Some(OwnWords { similarity, closeness }))
}

/// How close an episode is by the person's words in it and as a whole, both without what all of them share. `None`: it
/// has no vector yet.
fn closeness(own: Option<&OwnWords>, whole: Option<&f32>) -> Option<f32> {
    match (own, whole) {
        (Some(own), Some(whole)) => Some((own.closeness + whole) / 2.0),
        (own, whole) => own.map(|own| own.closeness).or(whole.copied()),
    }
}

/// The order by the person's own words, for those that are nearly as close to the query as the closest episode.
fn own_places(own: &HashMap<i64, OwnWords>, best: f32) -> HashMap<i64, usize> {
    let mut near: Vec<(i64, f32)> = own.iter()
        .filter(|(_, own)| own.similarity > MIN_SIMILARITY && own.similarity >= best - NEAR_SIMILARITY)
        .map(|(id, own)| (*id, own.closeness))
        .collect();
    near.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    near.into_iter().enumerate().map(|(at, (id, _))| (id, at + 1)).collect()
}

/// What ranking needs of an episode: all of it lies in front of the body.
#[derive(Debug, Clone)]
struct Scored {
    id: i64,
    kind: String,
    source_journal_id: Option<i64>,
    task_origin: Option<String>,
    created_ms: i64,
    title: String,
    voice: Voice,
    score: f64,
    /// Among the first hits of one method.
    strong: bool,
    evidence: &'static str,
}

fn load_scored(db: &Connection, bot_id: &str, id: i64) -> rusqlite::Result<Option<Scored>> {
    db.prepare_cached(
        "SELECT kind, source_journal_id, source_task_id, task_origin, created_ms, title
         FROM bot_episodes WHERE id = ?1 AND bot_id = ?2",
    )?
    .query_row(params![id, bot_id], |r| {
        let kind: String = r.get(0)?;
        let source: Option<i64> = r.get(1)?;
        let task: Option<i64> = r.get(2)?;
        let task_origin: Option<String> = r.get(3)?;
        let title: String = r.get(5)?;
        let own = source.is_some() && source == task;
        let voice = Voice::of(&kind, task_origin.as_deref(), own, task.is_some(), &title);
        Ok(Scored {
            id, kind, source_journal_id: source, task_origin, created_ms: r.get(4)?, title, voice,
            score: 0.0, strong: false, evidence: "",
        })
    })
    .optional()
}

/// The text of an episode that may still be shown.
fn read_body(db: &Connection, bot_id: &str, id: i64) -> rusqlite::Result<Option<String>> {
    db.prepare_cached(
        "SELECT body FROM bot_episodes
         WHERE id = ?1 AND bot_id = ?2 AND archived_ms IS NULL AND embed_state != 'skipped_secret'",
    )?
    .query_row(params![id, bot_id], |r| r.get(0))
    .optional()
}

fn best_first(scored: &mut [Scored]) {
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.created_ms.cmp(&a.created_ms))
            .then_with(|| b.id.cmp(&a.id))
    });
}

/// Combining two orders can push out what one method alone placed first or second. Such hits take the
/// last places of the answer when their score does not reach it; two places always go by score.
///
/// A hit that only one method found does not pass one that both found: there the score already weighed more than a
/// single place, and the lower hit has nothing to add to it.
fn keep_strongest(scored: &mut Vec<Scored>, limit: usize) {
    let strong: Vec<usize> = scored.iter().enumerate()
        .filter(|(_, hit)| hit.strong)
        .take(limit.saturating_sub(2))
        .map(|(at, _)| at)
        .collect();
    let mut kept: Vec<usize> = (0..limit.min(scored.len())).collect();
    for &at in strong.iter().filter(|at| **at >= limit) {
        let Some(last) = kept.iter().rposition(|place| !strong.contains(place)) else { break };
        if scored[kept[last]].evidence == HYBRID && scored[at].evidence != HYBRID {
            continue;
        }
        kept.remove(last);
        kept.push(at);
    }
    let (first, rest): (Vec<_>, Vec<_>) =
        scored.drain(..).enumerate().partition(|(at, _)| kept.contains(at));
    scored.extend(first.into_iter().chain(rest).map(|(_, hit)| hit));
}

/// A search finds the words of an answer, not the "no, always at once" the person wrote after it. So
/// for the first hits: when the person decided something about the same matter later, that decision
/// goes right above the earlier answer. A bot that trusts the first hit then reads what holds now.
///
/// Only an episode that the search itself found can move up. What the person says within an hour of an answer
/// is often about something else, and a decision word in it does not change that: `ranking::settles` asks for
/// the same subject. A decision far weaker than the answer (`LIFT_FROM`) stays where it is. `whole` and `own`: how
/// close the episodes, and the person's words in them, are to the query.
fn lift_later_decisions(
    db: &Connection,
    bot_id: &str,
    words: &[String],
    whole: &HashMap<i64, f32>,
    own: &HashMap<i64, OwnWords>,
    scored: &mut Vec<Scored>,
) -> rusqlite::Result<()> {
    let earlier: Vec<(i64, i64, f64)> = scored
        .iter()
        .filter(|hit| hit.kind == "turn_pair")
        .take(ANSWERS_CHECKED)
        .map(|hit| (hit.id, hit.created_ms, hit.score))
        .collect();
    let mut lifted = 0;
    for (id, created_ms, score) in earlier {
        if lifted == MAX_LIFTED {
            break;
        }
        let Some(answer) = read_body(db, bot_id, id)? else { continue };
        let mut newest: Option<(i64, i64)> = None;
        // Said in the conversation soon after the bot's reply. Every such message counts for what was said
        // next, also one that the search did not find.
        if answer.contains("\nReply:") || answer.starts_with("Reply:") {
            let after: Vec<i64> = db
                .prepare_cached(SAID_AFTER_SQL)?
                .query_map(params![bot_id, created_ms, created_ms.saturating_add(REACTION_MS)], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut next = true;
            for later in after {
                let Some(body) = read_body(db, bot_id, later)? else { continue };
                let found = scored.iter()
                    .find(|hit| hit.id == later && hit.voice.is_person() && hit.score >= score * LIFT_FROM);
                let reaction = ranking::Reaction {
                    said: steers::said(&body), answers: steers::context(&body), next,
                    similarity: own.get(&later).map(|own| own.similarity),
                };
                if let Some(hit) = found.filter(|_| ranking::settles(&reaction, &answer, words, whole.get(&id).copied())) {
                    newest = Some((hit.created_ms, later));
                }
                next &= !ranking::is_decision(steers::said(&body));
            }
        }
        // Said at any later time, and found by the same search.
        for hit in scored.iter().take(MAX_READ) {
            if !hit.voice.is_person()
                || hit.created_ms <= newest.map_or(created_ms, |(at, _)| at)
                || hit.score < score * LIFT_FROM
            {
                continue;
            }
            let Some(body) = read_body(db, bot_id, hit.id)? else { continue };
            if ranking::revises(steers::said(&body), &answer, words) {
                newest = Some((hit.created_ms, hit.id));
            }
        }
        let Some((_, later)) = newest else { continue };
        let above = score * 1.01;
        match scored.iter_mut().find(|hit| hit.id == later) {
            Some(hit) if hit.score > score => continue,
            Some(hit) => hit.score = above,
            None => continue,
        }
        lifted += 1;
    }
    if lifted > 0 {
        best_first(scored);
    }
    Ok(())
}

const VECTOR_COVERAGE_SQL: &str =
    "SELECT (SELECT COUNT(*) FROM bot_episodes INDEXED BY idx_bot_episodes_bot_time WHERE bot_id = ?1 AND archived_ms IS NULL),
            (SELECT COUNT(DISTINCT episode_id) FROM bot_episode_chunks WHERE bot_id = ?1)";

fn vector_coverage_for_bot(db: &Connection, bot_id: &str) -> rusqlite::Result<VectorCoverage> {
    // Both counts come from covering indexes alone. Without `INDEXED BY`, SQLite can choose
    // `bot_episodes_sizes`, which does not cover `archived_ms IS NULL` and reads every episode row.
    let (total, indexed): (i64, i64) = db.query_row(
        VECTOR_COVERAGE_SQL,
        [bot_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(VectorCoverage {
        indexed: indexed.max(0) as usize,
        total: total.max(0) as usize,
    })
}

fn format_iso_utc(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

fn format_age(now_ms: i64, created_ms: i64) -> String {
    let delta_secs = ((now_ms - created_ms).max(0) / 1000) as u64;
    if delta_secs < 60 {
        format!("{delta_secs}s ago")
    } else if delta_secs < 3600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h ago", delta_secs / 3600)
    } else {
        format!("{}d ago", delta_secs / 86_400)
    }
}

/// Extracts a compact, query-centered snippet within `max_chars` UTF-8 characters.
pub(super) fn extract_snippet(body: &str, tokens: &[String], max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let body_trimmed = body.trim();
    if body_trimmed.chars().count() <= max_chars {
        return body_trimmed.to_owned();
    }
    // Locate first matching query token (case/diacritic folded) to center the window.
    let lower = body_trimmed.replace(['ł', 'Ł'], "l").to_lowercase();
    let match_byte = tokens
        .iter()
        .filter_map(|t| lower.find(t.as_str()))
        .min();

    let chars: Vec<(usize, char)> = body_trimmed.char_indices().collect();
    let total_chars = chars.len();
    let center_char = match_byte
        .map(|b| {
            // Approximate char index safely (fold preserves most char counts; clamp to bounds).
            body_trimmed
                .char_indices()
                .take_while(|(idx, _)| *idx < b)
                .count()
                .min(total_chars.saturating_sub(1))
        })
        .unwrap_or(0);

    let lead = max_chars / 4;
    let start_char = center_char.saturating_sub(lead);
    let end_char = (start_char + max_chars).min(total_chars);
    let start_char = if end_char == total_chars {
        total_chars.saturating_sub(max_chars)
    } else {
        start_char
    };

    let start_byte = chars.get(start_char).map(|(b, _)| *b).unwrap_or(0);
    let end_byte = chars
        .get(end_char)
        .map(|(b, _)| *b)
        .unwrap_or(body_trimmed.len());
    let mut slice = body_trimmed[start_byte..end_byte].trim().to_owned();
    if start_char > 0 {
        slice.insert(0, '…');
    }
    if end_char < total_chars {
        slice.push('…');
    }
    ingest::clip_chars(&slice, max_chars)
}

/// Updates `last_accessed_ms` for retrieved episodes so LRU eviction preserves hot memories.
pub(crate) fn touch_accessed(
    db: &Connection,
    bot_id: &str,
    episode_ids: &[i64],
    now_ms: i64,
) -> rusqlite::Result<()> {
    let mut stmt = db.prepare_cached(
        "UPDATE bot_episodes SET last_accessed_ms = ?1 WHERE id = ?2 AND bot_id = ?3",
    )?;
    for &ep_id in episode_ids {
        let _ = stmt.execute(params![now_ms, ep_id, bot_id]);
    }
    Ok(())
}

type Read<T> = tokio::task::JoinHandle<rusqlite::Result<(T, ReadTime)>>;

/// Starts `work` on a read-only snapshot from the pool, on a thread that may block. Never the connection behind
/// `History::db`: a search must not wait for whoever writes.
fn read<T: Send + 'static>(
    history: &History,
    work: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Read<T> {
    let (history, asked) = (history.clone(), Instant::now());
    tokio::task::spawn_blocking(move || {
        let waited = asked.elapsed();
        let found = history.read_snapshot(work)?;
        let ran = asked.elapsed().saturating_sub(waited);
        Ok((found, ReadTime { waited_ms: waited.as_millis() as u64, ran_ms: ran.as_millis() as u64 }))
    })
}

async fn done<T>(read: Read<T>, failed: &str) -> Result<(T, ReadTime), String> {
    match read.await {
        Ok(Ok(found)) => Ok(found),
        _ => Err(failed.to_owned()),
    }
}

/// Executes caller-scoped hybrid episodic search for `bot_id`.
/// Query embedding (when enabled and vectors exist) runs strictly outside SQLite locks;
/// gracefully degrades to FTS5 BM25 when embedder is unset, disabled, timed out, or unreachable.
pub(crate) async fn search_for_bot(
    history: &History,
    bot_id: &str,
    cmd: &SearchCommand,
    emb: Option<&dyn Embedder>,
    now_ms: i64,
) -> Result<SearchResponse, String> {
    let started = Instant::now();
    let _fg_guard = ForegroundQueryGuard::enter();
    cmd.validate()?;

    let mut stages = Stages::default();
    let bot = bot_id.to_owned();
    let look = read(history, move |db| {
        db.query_row("SELECT EXISTS(SELECT 1 FROM bot_episode_chunks WHERE bot_id = ?1)", [&bot], |r| r.get::<_, bool>(0))
    });
    let (has_vectors, look) = done(look, "Could not read episodic memory coverage.").await?;
    stages.look = look;

    let prefetch = {
        let (bot, cmd) = (bot_id.to_owned(), cmd.clone());
        let vectors = emb.is_some() && has_vectors;
        read(history, move |db| prefetch_on_db(db, &bot, &cmd, vectors, now_ms))
    };
    let mut degraded = Vec::new();
    let mut embed_latency_ms = 0;
    let query_vec: Option<Vec<f32>> = if let Some(embedder) = emb.filter(|_| has_vectors) {
        super::embed::warm_if_cold();
        let q = vec![cmd.query.trim().to_owned()];
        let start = Instant::now();
        let result = embedder.embed_batch(&q, true).await;
        embed_latency_ms = start.elapsed().as_millis() as u64;
        match result {
            Ok(mut vecs) if vecs.len() == 1 && !vecs[0].is_empty() => {
                super::embed::embedded_now();
                Some(vecs.remove(0))
            }
            Ok(_) => {
                degraded.push("embed_unavailable");
                None
            }
            Err(err) => {
                degraded.push(err.degraded_code());
                None
            }
        }
    } else {
        degraded.push("fts_only");
        None
    };

    // Only a head start: if it failed, the ranking below reads for itself and reports the error.
    let (resident, text_arm, counted) = match done(prefetch, "").await {
        Ok((found, time)) => {
            stages.prefetch = time;
            (found.resident, Some(found.text_arm), Some(found.coverage))
        }
        Err(_) => (false, None, None),
    };
    let bot_owned = bot_id.to_owned();
    let cmd_clone = cmd.clone();
    let ranked = read(history, move |db| {
        let (hits, warm) = rank_on_db(db, &bot_owned, &cmd_clone, query_vec.as_deref(), text_arm, now_ms)?;
        let coverage = match counted {
            Some(coverage) => coverage,
            None => vector_coverage_for_bot(db, &bot_owned)?,
        };
        Ok((hits, warm, coverage))
    });
    let ((hits, warm, coverage), rank) = done(ranked, "Episodic search failed.").await?;
    stages.embed_ms = embed_latency_ms;
    stages.rank = rank;

    Ok(SearchResponse {
        hits,
        meta: SearchMeta {
            layer: "episodic",
            authority: "non_canonical_working_memory",
            conflict_rule: CONFLICT_RULE,
            bot_id: bot_id.to_owned(),
            degraded,
            warm: warm && resident,
            embed_latency_ms,
            stages,
            vector_coverage: coverage,
            latency_ms: started.elapsed().as_millis() as u64,
            read_only: None,
        },
    })
}

struct Prefetched {
    /// The vectors were in the cache already, which is what telemetry calls warm.
    resident: bool,
    text_arm: TextArm,
    coverage: VectorCoverage,
}

/// Reads what the answer needs while the query is being embedded: the text matches, the vectors into the
/// cache, and how many episodes have one.
fn prefetch_on_db(
    db: &Connection, bot_id: &str, cmd: &SearchCommand, vectors: bool, now_ms: i64,
) -> rusqlite::Result<Prefetched> {
    let mut resident = false;
    if vectors {
        let dim: i64 = db.query_row(
            "SELECT dim FROM bot_episode_chunks WHERE bot_id = ?1 ORDER BY episode_id DESC LIMIT 1",
            [bot_id], |r| r.get(0))?;
        resident = get_or_load_bot_vectors(db, bot_id, dim.max(0) as usize)?.1;
    }
    let words = ranking::content_words(&tokenize_query(&cmd.query));
    let text_arm = lexical_arm(db, bot_id, &words, cmd.kind.as_sql_kind(), since_ms(cmd, now_ms))?;
    Ok(Prefetched { resident, text_arm, coverage: vector_coverage_for_bot(db, bot_id)? })
}

fn since_ms(cmd: &SearchCommand, now_ms: i64) -> Option<i64> {
    cmd.since_days.map(|days| now_ms.saturating_sub(i64::from(days) * 86_400_000))
}

#[cfg(test)]
pub(crate) fn search_sync_on_db(
    db: &Connection,
    bot_id: &str,
    cmd: &SearchCommand,
    query_vec: Option<&[f32]>,
    now_ms: i64,
) -> rusqlite::Result<Vec<SearchHit>> {
    rank_on_db(db, bot_id, cmd, query_vec, None, now_ms).map(|(hits, _)| hits)
}

/// Core SQLite + hybrid ranking search scoped strictly to `bot_id`. `text_arm`: the text matches when
/// they were read before; an episode that has gone since then is left out when its text is read.
fn rank_on_db(
    db: &Connection,
    bot_id: &str,
    cmd: &SearchCommand,
    query_vec: Option<&[f32]>,
    text_arm: Option<TextArm>,
    now_ms: i64,
) -> rusqlite::Result<(Vec<SearchHit>, bool)> {
    let kind_sql = cmd.kind.as_sql_kind();
    let since_ms = since_ms(cmd, now_ms);
    let words = ranking::content_words(&tokenize_query(&cmd.query));

    let text_arm = match text_arm {
        Some(arm) => arm,
        None => lexical_arm(db, bot_id, &words, kind_sql, since_ms)?,
    };
    let mut warm = false;
    let mut whole: HashMap<i64, f32> = HashMap::new();
    let mut best = 0.0;
    let mut centre = None;
    let mut vec_index = None;
    let vec_arm = if let Some(qv) = query_vec {
        let (index, cached) = get_or_load_bot_vectors(db, bot_id, qv.len())?;
        warm = cached;
        centre = index.centre(qv, true);
        let scores = index.cosine_scores(qv);
        let (arm, filtered_best) = vector_arm(db, bot_id, &scores, kind_sql, since_ms)?;
        best = filtered_best;
        whole.extend(scores);
        vec_index = Some(index);
        arm
    } else {
        Arm::default()
    };

    let mut all_ids: Vec<i64> = text_arm.places.ids().chain(vec_arm.ids()).collect();
    all_ids.sort_unstable();
    all_ids.dedup();
    let whole_closeness = match (query_vec, vec_index.as_deref()) {
        (Some(qv), Some(index)) => index.whole_closeness(qv, &all_ids),
        _ => HashMap::new(),
    };

    let mut scored: Vec<Scored> = Vec::with_capacity(all_ids.len());
    let mut own: HashMap<i64, OwnWords> = HashMap::new();
    for id in all_ids {
        let Some(hit) = load_scored(db, bot_id, id)? else { continue };
        if let Some(qv) = query_vec
            && let Some(words) = own_similarity(db, &hit, qv, centre.as_ref(), whole.get(&id).copied())?
        {
            own.insert(id, words);
        }
        scored.push(hit);
    }
    let own_places = own_places(&own, best);
    let closeness_of = |id: i64| closeness(own.get(&id), whole_closeness.get(&id));
    let closest = scored.iter().filter_map(|hit| closeness_of(hit.id)).fold(f32::NEG_INFINITY, f32::max);
    scored.retain_mut(|hit| {
        let at = ranking::Places {
            text: text_arm.places.place(hit.id),
            coverage: text_arm.coverage(hit.id),
            meaning: vec_arm.place(hit.id),
            own: own_places.get(&hit.id).copied(),
        };
        let Some(score) = ranking::score(at, hit.voice, recency_decay(now_ms, hit.created_ms)) else { return false };
        // One that was not embedded yet keeps its score: nothing tells that it is further away.
        hit.score = score * closeness_of(hit.id).map_or(1.0, |closeness| ranking::closeness_factor(closeness, closest));
        hit.strong = ranking::is_strong(at, hit.voice);
        hit.evidence = match (at.text, at.meaning.or(at.own)) {
            (Some(_), Some(_)) => HYBRID,
            (Some(_), None) => "lexical",
            _ => "semantic",
        };
        true
    });
    best_first(&mut scored);
    lift_later_decisions(db, bot_id, &words, &whole, &own, &mut scored)?;
    keep_strongest(&mut scored, cmd.limit);
    scored.truncate(MAX_READ.max(cmd.limit));

    let mut hits = Vec::with_capacity(cmd.limit);
    let mut groups: Vec<(Handoff, usize)> = Vec::new();
    for mut rec in scored {
        let mut slot = hits.len();
        if slot == cmd.limit && groups.is_empty() {
            break;
        }
        let Some(mut body) = read_body(db, bot_id, rec.id)? else { continue };
        ingest::clean_episode(&mut rec.title, &mut body);
        if body.is_empty() {
            continue;
        }
        if rec.kind == "turn_pair"
            && let Some(handoff) = Handoff::detect(&rec.title, &body)
        {
            // The dispatch can be much longer than a snippet. Put a resolution
            // first so it survives even when the query matches only the task.
            if handoff.has_outcome() && let Some((request, reply)) = body.split_once("\nReply:") {
                body = format!("Reply:{}\n\n{}", reply, request.trim());
            }
            if let Some((old, i)) = groups.iter_mut().find(|(old, _)| old.same(&handoff)) {
                if old.has_outcome() || !handoff.has_outcome() {
                    continue;
                }
                slot = *i;
                *old = handoff;
            } else if slot < cmd.limit {
                groups.push((handoff, slot));
            }
        }
        if slot >= cmd.limit {
            continue;
        }
        let hit = SearchHit {
            episode_id: rec.id,
            kind: rec.kind,
            created_at: format_iso_utc(rec.created_ms),
            age: format_age(now_ms, rec.created_ms),
            task_origin: rec.task_origin,
            source_journal_id: rec.source_journal_id,
            title: rec.title,
            snippet: body,
            score: (rec.score * 10_000.0).round() / 10_000.0,
            evidence: rec.evidence,
        };
        if slot == hits.len() {
            hits.push(hit);
        } else {
            hits[slot] = hit;
        }
    }
    Ok((hits, warm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_notes::embedder::{encode_f16_le, f16_to_f32};
    use crate::history::History;
    use tempfile::TempDir;

    #[test]
    fn a_patched_index_and_the_fast_dot_product_match_a_fresh_one() {
        for bits in [0u16, 0x8000, 1, 0x03ff, 0x0400, 0x3c00, 0xbc00, 0x7bff, 0xfbff, 0x35a7] {
            assert_eq!(half(bits).to_bits(), f16_to_f32(bits).to_bits(), "{bits:#x}");
        }
        let vector = |seed: usize| (0..21).map(|n| ((seed * 7 + n) % 13) as f32 / 40.0 - 0.1).collect::<Vec<f32>>();
        let row = |id: i64, seed| (id, false, encode_f16_le(&vector(seed)));
        let mut lru = BoundedVectorLru::new(1 << 20);
        lru.put("b".into(), BotVectorIndex { dim: 21, episode_ids: vec![], own_words: vec![], f16_data: vec![] });
        lru.patch("b", &[], &[row(1, 1), row(1, 2), row(2, 3), row(3, 4)]);
        lru.patch("b", &[2, 1], &[row(1, 9), row(4, 5)]);
        let index = lru.get_for_dim("b", 21).expect("still resident");
        assert_eq!((index.episode_ids.clone(), lru.total_bytes()), (vec![3, 1, 4], index.byte_size()));
        // A second row beside the first one: the better of both is the score of the episode.
        lru.patch("b", &[], &[row(3, 6)]);
        let index = lru.get_for_dim("b", 21).expect("still resident");
        assert_eq!(index.episode_ids, [3, 1, 4, 3]);
        let query = vector(6);
        let dot = |seed| query.iter().zip(vector(seed)).map(|(a, b)| a * b).sum::<f32>();
        let scores: HashMap<i64, f32> = index.cosine_scores(&query).into_iter().collect();
        assert!((scores[&3] - dot(4).max(dot(6))).abs() < 1e-3);
        lru.patch("b", &[3], &[row(3, 4)]);
        let index = lru.get_for_dim("b", 21).expect("still resident");
        for (id, score) in index.cosine_scores(&query) {
            let seed = match id { 1 => 9, 3 => 4, _ => 5 };
            let exact: f32 = query.iter().zip(vector(seed)).map(|(a, b)| a * b).sum();
            assert!((score - exact).abs() < 1e-3, "{id}: {score} {exact}");
        }
        lru.patch("b", &[], &[(5, false, vec![0; 4])]);
        assert!(lru.get_for_dim("b", 21).is_none(), "another vector size reloads");
    }

    /// An index of `rows` vectors of 1,024 dimensions, all zero.
    fn rows(rows: usize) -> BotVectorIndex {
        BotVectorIndex { dim: 1024, episode_ids: vec![0; rows], own_words: vec![false; rows], f16_data: vec![0; rows * 1024] }
    }

    #[test]
    fn a_hit_of_one_method_does_not_push_out_one_that_both_methods_found() {
        // Best score first, as (episode, among the first of one method, evidence).
        let order = |hits: &[(i64, bool, &'static str)], limit: usize| -> Vec<i64> {
            let mut scored: Vec<Scored> = hits.iter().enumerate().map(|(at, &(id, strong, evidence))| Scored {
                id, kind: "turn_pair".into(), source_journal_id: None, task_origin: None, created_ms: 0,
                title: String::new(), voice: Voice::Turn, score: 1.0 - at as f64 / 100.0, strong, evidence,
            }).collect();
            keep_strongest(&mut scored, limit);
            assert_eq!(scored.len(), hits.len(), "nothing gets lost");
            scored.iter().map(|hit| hit.id).collect()
        };
        // Question 8 of set D: the source was fifth of 12, and out of the default five.
        let fifth = |evidence| [(1, true, "semantic"), (2, true, "semantic"), (3, false, "semantic"),
            (4, false, "semantic"), (56822, false, evidence), (4210, true, "semantic"), (7, false, "semantic")];
        assert_eq!(order(&fifth("hybrid"), 5), [1, 2, 3, 4, 56822, 4210, 7]);
        assert_eq!(order(&fifth("hybrid"), 12), [1, 2, 3, 4, 56822, 4210, 7]);
        // What one method alone found gives way, as before.
        assert_eq!(order(&fifth("semantic"), 5), [1, 2, 3, 4, 4210, 56822, 7]);
        // One that both methods found, and one of them first, still takes a place from any other.
        let both = [(1, false, "hybrid"), (2, false, "hybrid"), (3, false, "hybrid"), (4, true, "lexical"), (5, true, "hybrid")];
        assert_eq!(order(&both, 3), [1, 2, 3, 4, 5], "one place, and the first strong hit may not have it");
        assert_eq!(order(&both, 4), [1, 2, 4, 5, 3]);
        assert_eq!(order(&both, 1), [1, 2, 3, 4, 5]);
        assert!(order(&[], 5).is_empty());
    }

    #[test]
    fn nine_bots_stay_in_memory_while_searches_go_from_one_to_the_next() {
        use crate::episodic_memory::{DEFAULT_VECTOR_CACHE_MAX_BYTES, vector_cache_max_bytes_value};
        // The five pilot bots as measured on 0.2.185 (17.6, 12.0, 6.3, 6.1 and 4.3 MB), and four more as large as the largest.
        let size = |bot: usize| [8_600, 5_850, 3_100, 3_000, 2_100].get(bot).copied().unwrap_or(8_600);
        let warm = |budget: usize, bots: usize| {
            let mut lru = BoundedVectorLru::new(budget);
            let mut warm = 0;
            for search in 0..3 * bots {
                let bot = format!("bot-{}", search % bots);
                if lru.get_for_dim(&bot, 1024).is_some() {
                    warm += 1;
                } else {
                    lru.put(bot, rows(size(search % bots)));
                }
                let held: usize = lru.entries.values().map(|(_, index)| index.byte_size()).sum();
                assert!(lru.total_bytes() == held && held <= budget, "{} {held}", lru.total_bytes());
            }
            warm
        };
        assert_eq!(warm(32 << 20, 5), 0, "what the test of 0.2.185 saw: 0 of 25");
        assert_eq!(warm(DEFAULT_VECTOR_CACHE_MAX_BYTES, 5), 10, "all but the first search of each bot");
        assert_eq!(warm(DEFAULT_VECTOR_CACHE_MAX_BYTES, 9), 18);

        assert_eq!(vector_cache_max_bytes_value(Some(" 268435456 ")), 256 << 20);
        for raw in [None, Some(""), Some("0"), Some("12"), Some("-1"), Some("off"), Some("128 MiB"), Some("99999999999999")] {
            assert_eq!(vector_cache_max_bytes_value(raw), DEFAULT_VECTOR_CACHE_MAX_BYTES, "{raw:?}");
        }
    }

    #[test]
    fn a_bot_that_grows_pushes_out_only_the_one_not_searched_for_longest() {
        let budget = 3 * rows(100).byte_size() + rows(10).byte_size();
        let mut lru = BoundedVectorLru::new(budget);
        for bot in ["a", "b", "c"] {
            lru.put(bot.into(), rows(100));
        }
        assert!(lru.get_for_dim("a", 1024).is_some());
        let added = |count: i64| (1..=count).map(|id| (id, id % 2 == 0, vec![0u8; 2048])).collect::<Vec<VectorRow>>();
        lru.patch("c", &[], &added(10));
        assert_eq!((lru.len(), lru.total_bytes()), (3, budget), "there was room for exactly these");
        lru.patch("c", &[], &added(11));
        assert_eq!(lru.len(), 2);
        assert!(lru.get_for_dim("b", 1024).is_none() && lru.get_for_dim("a", 1024).is_some());
        assert_eq!(lru.total_bytes(), rows(100).byte_size() + rows(111).byte_size());
        lru.invalidate("c");
        assert_eq!(lru.total_bytes(), rows(100).byte_size());
    }

    #[test]
    fn closeness_leaves_out_what_all_messages_share() {
        let unit = |vector: [f32; 4]| {
            let length = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
            encode_f16_le(&vector.map(|value| value / length))
        };
        let index = |own: bool, messages: usize| {
            let mut index = BotVectorIndex { dim: 4, episode_ids: vec![], own_words: vec![], f16_data: vec![] };
            let added: Vec<VectorRow> = (0..messages).map(|n| {
                let (third, fourth) = (if n % 2 == 0 { 0.2 } else { -0.2 }, if n % 4 < 2 { 0.15 } else { -0.15 });
                (n as i64, own, unit([0.93, 0.25, third, fourth]))
            }).collect();
            assert!(index.patch(&[], &added));
            index
        };
        let query = [std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2, 0.0, 0.0];
        let (average, apart) = (f16_row(&unit([0.93, 0.25, 0.2, 0.15])), f16_row(&unit([0.55, 0.6, 0.55, 0.0])));
        assert!(dot_f16(&query, &average) > dot_f16(&query, &apart), "the average message is close to everything");
        for own in [true, false] {
            let centre = index(own, 40).centre(&query, own).expect("a centre");
            assert!(centre.closeness(&apart) > centre.closeness(&average) + 0.2);
            // Vectors of the other kind do not count, and without any it is the plain cosine.
            for index in [index(!own, 40), index(own, 0)] {
                let centre = index.centre(&query, own).expect("a centre");
                assert!((centre.closeness(&apart) - dot_f16(&query, &apart)).abs() < 1e-3);
            }
        }
        assert!(index(true, 40).centre(&[1.0, 0.0], true).is_none(), "another vector size");
        assert!(index(false, 40).whole_closeness(&[1.0, 0.0], &[0, 90]).is_empty());
        assert!(index(false, 40).whole_closeness(&query, &[]).is_empty());
        let broken = BotVectorIndex { dim: 4, episode_ids: vec![1; 40], own_words: vec![true; 40], f16_data: vec![0x7c00; 160] };
        assert!(broken.centre(&query, true).is_none(), "vectors that are none");

        // An episode counts by its best part, its own-words row is left to the other order, and non-candidates are skipped.
        let mut parts = index(false, 40);
        let row = |own: bool, vector| (90, own, unit(vector));
        assert!(parts.patch(&[], &[row(false, [0.93, 0.25, 0.2, 0.15]), row(false, [0.55, 0.6, 0.55, 0.0]), row(true, [0.7, 0.7, 0.0, 0.0])]));
        let whole = parts.whole_closeness(&query, &[0, 90]);
        let centre = parts.centre(&query, false).expect("a centre");
        assert_eq!((whole.len(), whole[&90]), (2, centre.closeness(&apart)));
        assert!(!whole.contains_key(&1));
        assert!(whole[&90] > whole[&0] + 0.2);

        let words = |closeness| OwnWords { similarity: 0.9, closeness };
        assert_eq!(closeness(Some(&words(0.5)), Some(&0.25)), Some(0.375));
        assert_eq!((closeness(Some(&words(0.5)), None), closeness(None, Some(&0.25)), closeness(None, None)), (Some(0.5), Some(0.25), None));
    }

    #[test]
    fn fts_match_expr_omits_prefix_wildcard_for_short_tokens() {
        let tokens = tokenize_query("mini m4 in 5s Łódź");
        assert_eq!(tokens, vec!["mini", "m4", "in", "5s", "lódź"]);
        assert_eq!(
            fts_match_expr(&tokens, " AND ").as_deref(),
            Some("\"mini\"* AND \"m4\" AND \"in\" AND \"5s\" AND \"lódź\"*")
        );
        assert_eq!(
            fts_match_expr(&tokens, " OR ").as_deref(),
            Some("\"mini\"* OR \"m4\" OR \"in\" OR \"5s\" OR \"lódź\"*")
        );
        // 3-char boundary keeps `*`; 1-digit and 2-char tokens (including multi-byte UTF-8) stay exact quoted.
        let boundary = tokenize_query("cpu 4 db ok óź");
        assert_eq!(boundary, vec!["cpu", "4", "db", "ok", "óź"]);
        assert_eq!(
            fts_match_expr(&boundary, " AND ").as_deref(),
            Some("\"cpu\"* AND \"4\" AND \"db\" AND \"ok\" AND \"óź\"")
        );
        assert_eq!(fts_match_expr(&[], " AND "), None);
    }

    #[test]
    fn run_fts_arm_query_plan_scans_fts5_outer_and_never_reads_episode_rows() {
        let dir = TempDir::new().expect("tempdir");
        let history = History::open_at(&dir.path().join("data")).expect("open history");
        let db = history.db().expect("db");

        for (id, name, agent) in [
            ("bot-oskar", "Oskar", "reactor-c6a4a9"),
            ("bot-leon", "Leon", "dmt-801d2d"),
            ("bot-swarmhub", "SwarmHub", "swarmhub-a65582"),
        ] {
            db.execute(
                "INSERT INTO bots (id, name, agent_name, template, model, instructions, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, 'claude', 'sonnet', 'be helpful', 1000, 1000)",
                params![id, name, agent],
            )
            .expect("insert bot");
        }

        // Populate realistic multi-bot corpus without ANALYZE (matching production where
        // sqlite_stat1/stat4 has no entries for bot_episodes).
        let now_ms = 1_750_000_000_000_i64;
        for i in 0..240_i64 {
            let bot_id = match i % 3 {
                0 => "bot-oskar",
                1 => "bot-leon",
                _ => "bot-swarmhub",
            };
            let kind = if i % 10 == 0 {
                "rotation_summary"
            } else {
                "turn_pair"
            };
            let title = if i % 15 == 0 {
                format!("Mini M4 Ollama latency audit #{i}")
            } else {
                format!("Routine release check #{i}")
            };
            let body = if i % 15 == 0 {
                format!(
                    "Measured memory_search FTS5 query latency on mini m4 host during backfill batch #{i}."
                )
            } else {
                format!(
                    "Checked workspace queue and confirmed normal status for iteration #{i} across pilot bots."
                )
            };
            ingest::insert_episode(
                &db,
                bot_id,
                kind,
                None,
                None,
                Some("user"),
                now_ms - i * 60_000,
                None,
                &title,
                &body,
                crate::episodic_memory::DEFAULT_MAX_BOT_STORAGE_BYTES,
            )
            .expect("insert episode");
        }

        let tokens = tokenize_query("mini m4 latency");
        let expr = fts_match_expr(&tokens, " AND ").expect("fts expr");
        assert_eq!(expr, "\"mini\"* AND \"m4\" AND \"latency\"*");

        let explain_sql = format!("EXPLAIN QUERY PLAN {RUN_FTS_ARM_SQL}");
        let mut stmt = db.prepare(&explain_sql).expect("prepare EXPLAIN QUERY PLAN");
        let plan_rows: Vec<String> = stmt
            .query_map(
                params![expr, "bot-oskar", Option::<&str>::None, Option::<i64>::None, 30_i64],
                |r| r.get::<_, String>(3),
            )
            .expect("query EXPLAIN QUERY PLAN")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect plan");

        eprintln!("EXPLAIN QUERY PLAN for RUN_FTS_ARM_SQL:");
        for (idx, line) in plan_rows.iter().enumerate() {
            eprintln!("  [{idx}] {line}");
        }

        let fts_scan_idx = plan_rows
            .iter()
            .position(|line| {
                let upper = line.to_ascii_uppercase();
                upper.contains("SCAN F VIRTUAL TABLE") || upper.contains("BOT_EPISODES_FTS")
            })
            .unwrap_or_else(|| {
                panic!("Expected FTS5 outer scan in EXPLAIN QUERY PLAN, got: {plan_rows:?}")
            });
        let ep_search_idx = plan_rows
            .iter()
            .position(|line| {
                line.to_ascii_uppercase()
                    .contains("SEARCH E USING COVERING INDEX BOT_EPISODES_SEARCH_META (ID=?")
            })
            .unwrap_or_else(|| {
                panic!(
                    "Expected a lookup by id in the covering index in EXPLAIN QUERY PLAN, got: {plan_rows:?}"
                )
            });

        assert!(
            fts_scan_idx < ep_search_idx,
            "Join-order inversion detected! FTS5 scan (idx {fts_scan_idx}) must precede bot_episodes rowid lookup (idx {ep_search_idx}). Plan: {plan_rows:?}"
        );

        // Verify the query actually executes and returns only bot-oskar's matching rows.
        let hits = run_fts_arm(&db, "bot-oskar", &expr, None, None, 30).expect("run_fts_arm");
        assert_eq!(hits.len(), 16, "expected 16 matching bot-oskar episodes (i = 0,15,...,225)");
        assert!(hits.windows(2).all(|pair| pair[0].2 <= pair[1].2), "best BM25 value first");
        // Every tenth one is a session digest, which is not the person's.
        assert_eq!(hits.iter().filter(|hit| hit.1).count(), 8);

        // Loading vectors and checking filters read no episode row either: its flags lie behind the text.
        for (sql, values) in [
            (LOAD_VECTORS_SQL, params!["bot-oskar", Option::<i64>::None]),
            (SEARCHABLE_SQL, params![1_i64, "bot-oskar", Option::<&str>::None, Option::<i64>::None]),
        ] {
            let plan: Vec<String> = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).expect("plan")
                .query_map(values, |r| r.get(3)).expect("plan rows")
                .collect::<rusqlite::Result<_>>().expect("collect plan");
            assert!(
                plan.iter().any(|line| line.contains("SEARCH e USING COVERING INDEX bot_episodes_search_meta (id=?")),
                "{plan:?}"
            );
        }
        let plan: Vec<String> = db.prepare(&format!("EXPLAIN QUERY PLAN {SAID_AFTER_SQL}")).expect("plan")
            .query_map(params!["bot-oskar", 0_i64, 1_i64], |r| r.get(3)).expect("plan rows")
            .collect::<rusqlite::Result<_>>().expect("collect plan");
        assert!(plan.iter().any(|line| line.contains("idx_bot_episodes_bot_time (bot_id=? AND created_ms>? AND created_ms<?)")), "{plan:?}");

        let cov_plan: Vec<String> = db.prepare(&format!("EXPLAIN QUERY PLAN {VECTOR_COVERAGE_SQL}")).expect("plan")
            .query_map(params!["bot-oskar"], |r| r.get(3)).expect("plan rows")
            .collect::<rusqlite::Result<_>>().expect("collect plan");
        assert!(
            cov_plan.iter().any(|line| line.contains("COVERING INDEX idx_bot_episodes_bot_time (bot_id=?)") || line.contains("INDEX idx_bot_episodes_bot_time (bot_id=?)")),
            "coverage query must use idx_bot_episodes_bot_time, not bot_episodes_sizes: {cov_plan:?}"
        );
        assert!(
            !cov_plan.iter().any(|line| line.contains("bot_episodes_sizes")),
            "coverage query must not scan bot_episodes_sizes: {cov_plan:?}"
        );
    }

    #[test]
    fn filler_words_do_not_widen_the_text_search() {
        let words = |query: &str| ranking::content_words(&tokenize_query(query));
        assert_eq!(
            fts_match_expr(&words("What did the person say about the refund?"), " OR ").as_deref(),
            Some("\"person\"* OR \"say\"* OR \"refund\"*")
        );
        assert_eq!(fts_match_expr(&words("what is it"), " OR ").as_deref(), Some("\"what\"* OR \"is\" OR \"it\""));
    }
}
