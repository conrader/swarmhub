//! Caller-scoped hybrid retrieval (`memory_search`) combining FTS5 BM25 + `bge-m3` cosine
//! similarity via RRF + 14-day recency decay, backed by a bounded `<= 32 MiB` global `f16` LRU
//! vector cache (guaranteeing persistent RSS delta `<= +40 MiB` and zero cross-bot leakage).

use super::{
    CONFLICT_RULE, DEFAULT_VECTOR_CACHE_MAX_BYTES, SearchCommand, embed::ForegroundQueryGuard,
    handoff::Handoff, ingest,
};
use crate::{
    history::History,
    project_notes::embedder::Embedder,
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

const RRF_K: f64 = 60.0;
const WEIGHT_FTS: f64 = 1.15;
const WEIGHT_VEC: f64 = 1.0;
const RECENCY_FLOOR: f64 = 0.35;
const RECENCY_WEIGHT: f64 = 0.65;
const RECENCY_HALF_LIFE_DAYS: f64 = 14.0;
const MS_PER_DAY: f64 = 86_400_000.0;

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
    pub(crate) vector_coverage: VectorCoverage,
    pub(crate) latency_ms: u64,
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
    /// Flat row-major IEEE-754 `f16` values (`episode_ids.len() * dim`).
    f16_data: Vec<u16>,
}

impl BotVectorIndex {
    pub(crate) fn byte_size(&self) -> usize {
        self.episode_ids.len() * std::mem::size_of::<i64>()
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
                f16_data: Vec::new(),
            });
        }
        let dim_sql = expected_dim.map(|d| d as i64);
        let mut stmt = db.prepare_cached(
            "SELECT c.episode_id, c.dim, c.vector
             FROM bot_episode_chunks c
             JOIN bot_episodes e ON e.id = c.episode_id
             WHERE c.bot_id = ?1 AND e.bot_id = ?1
               AND e.archived_ms IS NULL AND e.embed_state != 'skipped_secret'
               AND (?2 IS NULL OR c.dim = ?2)
             ORDER BY c.episode_id ASC, c.chunk_index ASC",
        )?;
        let rows = stmt.query_map(params![bot_id, dim_sql], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?.max(0) as usize,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        let mut dim: usize = expected_dim.unwrap_or(0);
        let mut episode_ids = Vec::new();
        let mut f16_data = Vec::new();
        for row in rows {
            let (ep_id, row_dim, blob) = row?;
            if row_dim == 0 || blob.len() != row_dim * 2 {
                continue;
            }
            if dim == 0 {
                dim = row_dim;
            } else if row_dim != dim {
                continue;
            }
            episode_ids.push(ep_id);
            f16_data.reserve(dim);
            for chunk in blob.chunks_exact(2) {
                f16_data.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
        }
        Ok(Self {
            dim,
            episode_ids,
            f16_data,
        })
    }

    /// Replaces the rows of the given episodes. `false`: a vector of another size was added.
    fn patch(&mut self, removed: &[i64], added: &[(i64, Vec<u8>)]) -> bool {
        if added.iter().any(|(_, blob)| blob.len() != self.dim * 2) {
            return false;
        }
        let gone: std::collections::HashSet<i64> =
            removed.iter().copied().chain(added.iter().map(|(id, _)| *id)).collect();
        let mut kept = 0;
        for row in 0..self.episode_ids.len() {
            if !gone.contains(&self.episode_ids[row]) {
                if kept != row {
                    self.episode_ids[kept] = self.episode_ids[row];
                    self.f16_data.copy_within(row * self.dim..(row + 1) * self.dim, kept * self.dim);
                }
                kept += 1;
            }
        }
        self.episode_ids.truncate(kept);
        self.f16_data.truncate(kept * self.dim);
        for (id, blob) in added {
            self.episode_ids.push(*id);
            self.f16_data.extend(blob.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])));
        }
        true
    }

    /// Scans cosine similarity (dot product over unit-normalized vectors), returning max score per `episode_id`.
    pub(crate) fn cosine_scores(&self, query: &[f32]) -> Vec<(i64, f32)> {
        if self.dim == 0 || query.len() != self.dim || self.episode_ids.is_empty() {
            return Vec::new();
        }
        let mut best: HashMap<i64, f32> = HashMap::new();
        for (idx, &ep_id) in self.episode_ids.iter().enumerate() {
            let start = idx * self.dim;
            let row = &self.f16_data[start..start + self.dim];
            let dot = dot_f16(query, row);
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

/// Bounded global LRU vector cache (`<= 32 MiB` across all bots).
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
    fn patch(&mut self, bot_id: &str, removed: &[i64], added: &[(i64, Vec<u8>)]) {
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
    CACHE.get_or_init(|| Mutex::new(BoundedVectorLru::new(DEFAULT_VECTOR_CACHE_MAX_BYTES)))
}

pub(crate) fn invalidate_bot_cache(bot_id: &str) {
    if let Ok(mut cache) = global_vector_cache().lock() {
        cache.invalidate(bot_id);
    }
}

pub(crate) fn update_bot_cache(bot_id: &str, removed: &[i64], added: &[(i64, Vec<u8>)]) {
    if let Ok(mut cache) = global_vector_cache().lock() {
        cache.patch(bot_id, removed, added);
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

pub(crate) const RUN_FTS_ARM_SQL: &str = "SELECT e.id
         FROM bot_episodes_fts f
         CROSS JOIN bot_episodes e ON e.id = f.rowid
         WHERE bot_episodes_fts MATCH ?1
           AND e.bot_id = ?2
           AND e.archived_ms IS NULL
           AND e.embed_state != 'skipped_secret'
           AND (?3 IS NULL OR e.kind = ?3)
           AND (?4 IS NULL OR e.created_ms >= ?4)
         ORDER BY bm25(bot_episodes_fts, 0.0, 2.0, 1.0) ASC, e.created_ms DESC
         LIMIT ?5";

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

fn run_fts_arm(
    db: &Connection,
    bot_id: &str,
    fts_expr: &str,
    kind_sql: Option<&str>,
    since_ms: Option<i64>,
    cap: usize,
) -> rusqlite::Result<Vec<i64>> {
    // CROSS JOIN forces SQLite (bundled with ENABLE_STAT4 and no sqlite_stat1/stat4 on
    // bot_episodes) to scan bot_episodes_fts ONCE as the outer loop and probe bot_episodes
    // by INTEGER PRIMARY KEY (`rowid=?`), preventing join-order inversion.
    let mut stmt = db.prepare_cached(RUN_FTS_ARM_SQL)?;
    let rows = stmt
        .query_map(
            params![fts_expr, bot_id, kind_sql, since_ms, cap as i64],
            |r| r.get::<_, i64>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn lexical_candidates(
    db: &Connection,
    bot_id: &str,
    tokens: &[String],
    kind_sql: Option<&str>,
    since_ms: Option<i64>,
    cap: usize,
) -> rusqlite::Result<Vec<i64>> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(and_expr) = fts_match_expr(tokens, " AND ") {
        for id in run_fts_arm(db, bot_id, &and_expr, kind_sql, since_ms, cap)? {
            if seen.insert(id) {
                out.push(id);
            }
        }
    }
    if tokens.len() >= 2
        && out.len() < cap
        && let Some(or_expr) = fts_match_expr(tokens, " OR ")
    {
        for id in run_fts_arm(db, bot_id, &or_expr, kind_sql, since_ms, cap)? {
            if seen.insert(id) {
                out.push(id);
                if out.len() >= cap {
                    break;
                }
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct EpisodeRecord {
    id: i64,
    kind: String,
    source_journal_id: Option<i64>,
    task_origin: Option<String>,
    created_ms: i64,
    title: String,
    body: String,
}

fn load_episodes_for_bot(
    db: &Connection,
    bot_id: &str,
    ids: &[i64],
    kind_sql: Option<&str>,
    since_ms: Option<i64>,
) -> rusqlite::Result<HashMap<i64, EpisodeRecord>> {
    let mut map = HashMap::new();
    let mut stmt = db.prepare_cached(
        "SELECT id, kind, source_journal_id, task_origin, created_ms, title, body
         FROM bot_episodes
         WHERE id = ?1 AND bot_id = ?2
           AND archived_ms IS NULL AND embed_state != 'skipped_secret'
           AND (?3 IS NULL OR kind = ?3)
           AND (?4 IS NULL OR created_ms >= ?4)",
    )?;
    for &id in ids {
        if let Some(rec) = stmt
            .query_row(params![id, bot_id, kind_sql, since_ms], |r| {
                Ok(EpisodeRecord {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    source_journal_id: r.get(2)?,
                    task_origin: r.get(3)?,
                    created_ms: r.get(4)?,
                    title: r.get(5)?,
                    body: r.get(6)?,
                })
            })
            .ok()
        {
            map.insert(id, rec);
        }
    }
    Ok(map)
}

fn vector_coverage_for_bot(db: &Connection, bot_id: &str) -> rusqlite::Result<VectorCoverage> {
    // Both counts come from indexes alone. Reading every row for its state took over 400 ms when
    // the pages were not in memory.
    let (total, indexed): (i64, i64) = db.query_row(
        "SELECT (SELECT COUNT(*) FROM bot_episodes WHERE bot_id = ?1 AND archived_ms IS NULL),
                (SELECT COUNT(DISTINCT episode_id) FROM bot_episode_chunks WHERE bot_id = ?1)",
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

    let h_cov = history.clone();
    let bot_cov = bot_id.to_owned();
    let coverage = tokio::task::spawn_blocking(move || {
        h_cov.read_snapshot(|db| vector_coverage_for_bot(db, &bot_cov))
    })
    .await
    .map_err(|_| "Episodic search coverage check failed.".to_owned())?
    .map_err(|_| "Could not read episodic memory coverage.".to_owned())?;

    let prefetch = {
        let (history, bot, cmd) = (history.clone(), bot_id.to_owned(), cmd.clone());
        let vectors = emb.is_some() && coverage.indexed > 0;
        tokio::task::spawn_blocking(move || {
            history.read_snapshot(|db| prefetch_on_db(db, &bot, &cmd, vectors, now_ms))
        })
    };
    let mut degraded = Vec::new();
    let mut embed_latency_ms = 0;
    let query_vec: Option<Vec<f32>> = if let Some(embedder) = emb.filter(|_| coverage.indexed > 0) {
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
    let resident = matches!(prefetch.await, Ok(Ok(true)));
    let h_search = history.clone();
    let bot_owned = bot_id.to_owned();
    let cmd_clone = cmd.clone();
    let (hits, warm) = tokio::task::spawn_blocking(move || {
        h_search.read_snapshot(|db| {
            rank_on_db(db, &bot_owned, &cmd_clone, query_vec.as_deref(), now_ms)
        })
    })
    .await
    .map_err(|_| "Episodic search task failed.".to_owned())?
    .map_err(|_| "Episodic search failed.".to_owned())?;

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
            vector_coverage: coverage,
            latency_ms: started.elapsed().as_millis() as u64,
        },
    })
}

/// Reads what ranking needs while the query is being embedded. Returns whether the vector index
/// was already resident, which is what telemetry calls warm.
fn prefetch_on_db(
    db: &Connection, bot_id: &str, cmd: &SearchCommand, vectors: bool, now_ms: i64,
) -> rusqlite::Result<bool> {
    let mut resident = false;
    if vectors {
        let dim: i64 = db.query_row(
            "SELECT dim FROM bot_episode_chunks WHERE bot_id = ?1 ORDER BY episode_id DESC LIMIT 1",
            [bot_id], |r| r.get(0))?;
        resident = get_or_load_bot_vectors(db, bot_id, dim.max(0) as usize)?.1;
    }
    let since_ms = cmd.since_days.map(|days| now_ms.saturating_sub(i64::from(days) * 86_400_000));
    let cap = (cmd.limit * 6).max(24);
    lexical_candidates(db, bot_id, &tokenize_query(&cmd.query), cmd.kind.as_sql_kind(), since_ms, cap)?;
    Ok(resident)
}

#[cfg(test)]
pub(crate) fn search_sync_on_db(
    db: &Connection,
    bot_id: &str,
    cmd: &SearchCommand,
    query_vec: Option<&[f32]>,
    now_ms: i64,
) -> rusqlite::Result<Vec<SearchHit>> {
    rank_on_db(db, bot_id, cmd, query_vec, now_ms).map(|(hits, _)| hits)
}

/// Core SQLite + hybrid RRF + recency-decay search scoped strictly to `bot_id`.
fn rank_on_db(
    db: &Connection,
    bot_id: &str,
    cmd: &SearchCommand,
    query_vec: Option<&[f32]>,
    now_ms: i64,
) -> rusqlite::Result<(Vec<SearchHit>, bool)> {
    let kind_sql = cmd.kind.as_sql_kind();
    let since_ms = cmd
        .since_days
        .map(|days| now_ms.saturating_sub((days as i64).saturating_mul(86_400_000)));
    let candidate_cap = (cmd.limit * 6).max(24);
    let tokens = tokenize_query(&cmd.query);

    let fts_ids = lexical_candidates(db, bot_id, &tokens, kind_sql, since_ms, candidate_cap)?;

    let mut warm = false;
    let vec_ids: Vec<i64> = if let Some(qv) = query_vec {
        let (index, cached) = get_or_load_bot_vectors(db, bot_id, qv.len())?;
        warm = cached;
        index
            .cosine_scores(qv)
            .into_iter()
            .filter(|(_, sim)| *sim > 0.15)
            .take(candidate_cap)
            .map(|(ep_id, _)| ep_id)
            .collect()
    } else {
        Vec::new()
    };

    let mut fts_ranks: HashMap<i64, usize> = HashMap::new();
    for (idx, id) in fts_ids.iter().enumerate() {
        fts_ranks.entry(*id).or_insert(idx + 1);
    }
    let mut vec_ranks: HashMap<i64, usize> = HashMap::new();
    for (idx, id) in vec_ids.iter().enumerate() {
        vec_ranks.entry(*id).or_insert(idx + 1);
    }

    let mut all_ids: Vec<i64> = fts_ranks
        .keys()
        .chain(vec_ranks.keys())
        .copied()
        .collect();
    all_ids.sort_unstable();
    all_ids.dedup();
    if all_ids.is_empty() {
        return Ok((Vec::new(), warm));
    }

    let records = load_episodes_for_bot(db, bot_id, &all_ids, kind_sql, since_ms)?;
    let mut scored: Vec<(EpisodeRecord, f64, &'static str)> = Vec::with_capacity(records.len());
    for (ep_id, rec) in records {
        let f_rank = fts_ranks.get(&ep_id).copied();
        let v_rank = vec_ranks.get(&ep_id).copied();
        let rrf = f_rank.map_or(0.0, |r| WEIGHT_FTS / (RRF_K + r as f64))
            + v_rank.map_or(0.0, |r| WEIGHT_VEC / (RRF_K + r as f64));
        let score = rrf * recency_decay(now_ms, rec.created_ms);
        let evidence = match (f_rank, v_rank) {
            (Some(_), Some(_)) => "hybrid",
            (Some(_), None) => "lexical",
            (None, Some(_)) => "semantic",
            (None, None) => continue,
        };
        scored.push((rec, score, evidence));
    }

    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.0.created_ms.cmp(&a.0.created_ms))
            .then_with(|| b.0.id.cmp(&a.0.id))
    });
    let mut hits = Vec::with_capacity(cmd.limit);
    let mut groups: Vec<(Handoff, usize)> = Vec::new();
    for (mut rec, score, evidence) in scored {
        ingest::clean_episode(&mut rec.title, &mut rec.body);
        if rec.body.is_empty() {
            continue;
        }
        let mut slot = hits.len();
        if slot == cmd.limit && groups.is_empty() {
            break;
        }
        if rec.kind == "turn_pair"
            && let Some(handoff) = Handoff::detect(&rec.title, &rec.body)
        {
            // The dispatch can be much longer than a snippet. Put a resolution
            // first so it survives even when the query matches only the task.
            if handoff.has_outcome() && let Some((request, reply)) = rec.body.split_once("\nReply:") {
                rec.body = format!("Reply:{}\n\n{}", reply, request.trim());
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
            snippet: rec.body,
            score: (score * 10_000.0).round() / 10_000.0,
            evidence,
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
        let row = |id: i64, seed| (id, encode_f16_le(&vector(seed)));
        let mut lru = BoundedVectorLru::new(1 << 20);
        lru.put("b".into(), BotVectorIndex { dim: 21, episode_ids: vec![], f16_data: vec![] });
        lru.patch("b", &[], &[row(1, 1), row(1, 2), row(2, 3), row(3, 4)]);
        lru.patch("b", &[2], &[row(1, 9), row(4, 5)]);
        let index = lru.get_for_dim("b", 21).expect("still resident");
        assert_eq!((index.episode_ids.clone(), lru.total_bytes()), (vec![3, 1, 4], index.byte_size()));
        let query = vector(6);
        for (id, score) in index.cosine_scores(&query) {
            let seed = match id { 1 => 9, 3 => 4, _ => 5 };
            let exact: f32 = query.iter().zip(vector(seed)).map(|(a, b)| a * b).sum();
            assert!((score - exact).abs() < 1e-3, "{id}: {score} {exact}");
        }
        lru.patch("b", &[], &[(5, vec![0; 4])]);
        assert!(lru.get_for_dim("b", 21).is_none(), "another vector size reloads");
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
    fn run_fts_arm_query_plan_scans_fts5_outer_and_searches_episodes_by_rowid() {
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
                    .contains("SEARCH E USING INTEGER PRIMARY KEY")
            })
            .unwrap_or_else(|| {
                panic!(
                    "Expected INTEGER PRIMARY KEY probe on bot_episodes in EXPLAIN QUERY PLAN, got: {plan_rows:?}"
                )
            });

        assert!(
            fts_scan_idx < ep_search_idx,
            "Join-order inversion detected! FTS5 scan (idx {fts_scan_idx}) must precede bot_episodes rowid lookup (idx {ep_search_idx}). Plan: {plan_rows:?}"
        );

        // Verify the query actually executes and returns only bot-oskar's matching rows.
        let hits = run_fts_arm(&db, "bot-oskar", &expr, None, None, 30).expect("run_fts_arm");
        assert_eq!(hits.len(), 16, "expected 16 matching bot-oskar episodes (i = 0,15,...,225)");
    }
}
