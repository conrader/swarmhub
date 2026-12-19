//! Pluggable HTTP neural embedder (`bge-m3` via Ollama `/api/embed`, plus compatible
//! `sb-embed-server` and OpenAI `/v1/embeddings` modes), content-addressed incremental
//! chunk embedding (`#3621` item 1), and in-memory per-project contiguous `Vec<f32>` cosine matrix.

use super::chunker;
use reqwest::header::CONTENT_TYPE;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock, RwLock},
    time::Duration,
};

pub(crate) const DEFAULT_EMBED_URL: &str = "http://127.0.0.1:11434/api/embed";
pub(crate) const DEFAULT_EMBED_MODEL: &str = "bge-m3";
pub(crate) const QUERY_EMBED_TIMEOUT: Duration = Duration::from_millis(8000);
pub(crate) const MIN_QUERY_EMBED_TIMEOUT_MS: u64 = 500;
pub(crate) const MAX_QUERY_EMBED_TIMEOUT_MS: u64 = 120_000;
pub(crate) const INDEX_EMBED_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn resolve_query_timeout(raw: Option<&str>) -> Duration {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return QUERY_EMBED_TIMEOUT;
    };
    match trimmed.parse::<u64>() {
        Ok(0) | Err(_) => QUERY_EMBED_TIMEOUT,
        Ok(ms) => {
            Duration::from_millis(ms.clamp(MIN_QUERY_EMBED_TIMEOUT_MS, MAX_QUERY_EMBED_TIMEOUT_MS))
        }
    }
}

pub(crate) fn parse_keep_alive(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmbedMode {
    /// Ollama `/api/embed`: `{"model": ..., "input": [...]}` -> `{"embeddings": [[...], ...]}`.
    /// Symmetric (`bge-m3`): no `query:` / `passage:` prefixes.
    Ollama,
    /// `sb-embed-server` `/embed`: `{"texts": [...], "kind": "query"|"passage"}` -> `{"vectors": [[...], ...]}`.
    SbEmbed,
    /// OpenAI `/v1/embeddings`: `{"model": ..., "input": [...]}` -> `{"data": [{"index": 0, "embedding": [...]}]}`.
    OpenAi,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EmbedError {
    Timeout,
    Unavailable(String),
}

impl EmbedError {
    pub(crate) fn degraded_code(&self) -> &'static str {
        match self {
            Self::Timeout => "embed_timeout",
            Self::Unavailable(_) => "embed_unavailable",
        }
    }
}

impl std::fmt::Display for EmbedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("embed request timed out"),
            Self::Unavailable(msg) => f.write_str(msg),
        }
    }
}

pub(crate) type EmbedFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<Vec<f32>>, EmbedError>> + Send + 'a>>;

pub(crate) trait Embedder: Send + Sync {
    fn model(&self) -> &str;
    fn embed_batch<'a>(&'a self, texts: &'a [String], is_query: bool) -> EmbedFuture<'a>;
}

#[derive(Clone)]
pub(crate) struct HttpEmbedder {
    url: String,
    model: String,
    mode: EmbedMode,
    keep_alive: Option<String>,
    query_timeout: Duration,
    index_timeout: Duration,
    client: reqwest::Client,
}

impl HttpEmbedder {
    pub(crate) fn new(
        url: impl Into<String>,
        model: impl Into<String>,
        mode: EmbedMode,
        query_timeout: Duration,
        index_timeout: Duration,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("Failed to initialize HTTP embedder client: {e}"))?;
        Ok(Self {
            url: url.into(),
            model: model.into(),
            mode,
            keep_alive: None,
            query_timeout,
            index_timeout,
            client,
        })
    }

    pub(crate) fn with_keep_alive(mut self, keep_alive: Option<String>) -> Self {
        self.keep_alive = parse_keep_alive(keep_alive.as_deref());
        self
    }

    pub(crate) fn build_embed_payload(&self, texts: &[String], is_query: bool) -> serde_json::Value {
        match self.mode {
            EmbedMode::Ollama => {
                let mut obj = serde_json::Map::with_capacity(3);
                obj.insert("model".to_owned(), json!(self.model));
                obj.insert("input".to_owned(), json!(texts));
                if let Some(ref ka) = self.keep_alive {
                    let ka_val = match ka.parse::<i64>() {
                        Ok(n) => json!(n),
                        Err(_) => json!(ka),
                    };
                    obj.insert("keep_alive".to_owned(), ka_val);
                }
                serde_json::Value::Object(obj)
            }
            EmbedMode::SbEmbed => json!({
                "texts": texts,
                "kind": if is_query { "query" } else { "passage" },
            }),
            EmbedMode::OpenAi => json!({
                "model": self.model,
                "input": texts,
            }),
        }
    }

    pub(crate) fn from_env() -> Option<Self> {
        let raw_url = match std::env::var("SWARMHUB_NOTE_EMBED_URL") {
            Ok(v) => v,
            Err(_) => DEFAULT_EMBED_URL.to_owned(),
        };
        let trimmed = raw_url.trim();
        if trimmed.is_empty()
            || matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "off" | "none" | "disabled" | "false"
            )
        {
            return None;
        }
        let model = std::env::var("SWARMHUB_NOTE_EMBED_MODEL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_EMBED_MODEL.to_owned());
        let mode = match std::env::var("SWARMHUB_NOTE_EMBED_MODE")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("sb" | "sb-embed" | "sb_embed") => EmbedMode::SbEmbed,
            Some("openai") => EmbedMode::OpenAi,
            Some("ollama") => EmbedMode::Ollama,
            _ => detect_mode_from_url(trimmed),
        };
        let query_timeout = resolve_query_timeout(
            std::env::var("SWARMHUB_NOTE_EMBED_QUERY_TIMEOUT_MS")
                .ok()
                .as_deref(),
        );
        let keep_alive = parse_keep_alive(
            std::env::var("SWARMHUB_NOTE_EMBED_KEEP_ALIVE")
                .ok()
                .as_deref(),
        );
        Self::new(
            trimmed.to_owned(),
            model,
            mode,
            query_timeout,
            INDEX_EMBED_TIMEOUT,
        )
        .map(|embedder| embedder.with_keep_alive(keep_alive))
        .ok()
    }

    async fn embed_request(
        &self,
        texts: &[String],
        is_query: bool,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let timeout = if is_query {
            self.query_timeout
        } else {
            self.index_timeout
        };
        let payload = self.build_embed_payload(texts, is_query);
        let body = serde_json::to_vec(&payload)
            .map_err(|e| EmbedError::Unavailable(format!("serialize error: {e}")))?;

        let req = self
            .client
            .post(&self.url)
            .header(CONTENT_TYPE, "application/json")
            .timeout(timeout)
            .body(body)
            .send();

        let resp = match tokio::time::timeout(timeout, req).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) if e.is_timeout() => return Err(EmbedError::Timeout),
            Ok(Err(e)) => return Err(EmbedError::Unavailable(e.to_string())),
            Err(_) => return Err(EmbedError::Timeout),
        };

        if !resp.status().is_success() {
            return Err(EmbedError::Unavailable(format!(
                "embedder HTTP {}",
                resp.status().as_u16()
            )));
        }

        let bytes = match tokio::time::timeout(timeout, resp.bytes()).await {
            Ok(Ok(b)) => b,
            Ok(Err(e)) if e.is_timeout() => return Err(EmbedError::Timeout),
            Ok(Err(e)) => return Err(EmbedError::Unavailable(e.to_string())),
            Err(_) => return Err(EmbedError::Timeout),
        };

        let raw_vecs = parse_embed_response(self.mode, &bytes)?;
        if raw_vecs.len() != texts.len() {
            return Err(EmbedError::Unavailable(format!(
                "embedder returned {} vectors for {} inputs",
                raw_vecs.len(),
                texts.len()
            )));
        }
        normalize_batch(raw_vecs)
    }
}

impl Embedder for HttpEmbedder {
    fn model(&self) -> &str {
        &self.model
    }

    fn embed_batch<'a>(&'a self, texts: &'a [String], is_query: bool) -> EmbedFuture<'a> {
        Box::pin(self.embed_request(texts, is_query))
    }
}

fn detect_mode_from_url(url: &str) -> EmbedMode {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with("/v1/embeddings") {
        EmbedMode::OpenAi
    } else if trimmed.ends_with("/embed") && !trimmed.ends_with("/api/embed") {
        EmbedMode::SbEmbed
    } else {
        EmbedMode::Ollama
    }
}

fn parse_embed_response(mode: EmbedMode, bytes: &[u8]) -> Result<Vec<Vec<f32>>, EmbedError> {
    match mode {
        EmbedMode::Ollama => {
            #[derive(Deserialize)]
            struct OllamaResp {
                embeddings: Vec<Vec<f32>>,
            }
            let parsed: OllamaResp = serde_json::from_slice(bytes)
                .map_err(|e| EmbedError::Unavailable(format!("invalid ollama response: {e}")))?;
            Ok(parsed.embeddings)
        }
        EmbedMode::SbEmbed => {
            #[derive(Deserialize)]
            struct SbResp {
                #[serde(alias = "embeddings")]
                vectors: Vec<Vec<f32>>,
            }
            let parsed: SbResp = serde_json::from_slice(bytes)
                .map_err(|e| EmbedError::Unavailable(format!("invalid sb-embed response: {e}")))?;
            Ok(parsed.vectors)
        }
        EmbedMode::OpenAi => {
            #[derive(Deserialize)]
            struct OpenAiItem {
                #[serde(default)]
                index: usize,
                embedding: Vec<f32>,
            }
            #[derive(Deserialize)]
            struct OpenAiResp {
                data: Vec<OpenAiItem>,
            }
            let mut parsed: OpenAiResp = serde_json::from_slice(bytes)
                .map_err(|e| EmbedError::Unavailable(format!("invalid openai response: {e}")))?;
            parsed.data.sort_by_key(|item| item.index);
            Ok(parsed.data.into_iter().map(|item| item.embedding).collect())
        }
    }
}

pub(crate) fn l2_normalize(mut vec: Vec<f32>) -> Option<Vec<f32>> {
    if vec.is_empty() {
        return None;
    }
    let mut norm_sq = 0.0f64;
    for x in &mut vec {
        if !x.is_finite() {
            *x = 0.0;
        }
        norm_sq += (*x as f64) * (*x as f64);
    }
    let norm = norm_sq.sqrt();
    if norm <= 1e-12 || !norm.is_finite() {
        return None;
    }
    let inv = (1.0 / norm) as f32;
    for x in &mut vec {
        *x *= inv;
    }
    Some(vec)
}

fn normalize_batch(raw: Vec<Vec<f32>>) -> Result<Vec<Vec<f32>>, EmbedError> {
    let mut out = Vec::with_capacity(raw.len());
    let mut expected_dim: Option<usize> = None;
    for v in raw {
        let Some(normed) = l2_normalize(v) else {
            return Err(EmbedError::Unavailable("zero or empty embedding vector".into()));
        };
        if let Some(dim) = expected_dim {
            if normed.len() != dim {
                return Err(EmbedError::Unavailable(format!(
                    "inconsistent embedding dimensions: {} vs {}",
                    normed.len(),
                    dim
                )));
            }
        } else {
            expected_dim = Some(normed.len());
        }
        out.push(normed);
    }
    Ok(out)
}

pub(crate) fn configured_embedder() -> Option<&'static HttpEmbedder> {
    static EMBEDDER: OnceLock<Option<HttpEmbedder>> = OnceLock::new();
    EMBEDDER.get_or_init(HttpEmbedder::from_env).as_ref()
}

pub(crate) fn configured_model_name() -> String {
    configured_embedder()
        .map(|e| e.model().to_owned())
        .unwrap_or_else(|| {
            std::env::var("SWARMHUB_NOTE_EMBED_MODEL")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_EMBED_MODEL.to_owned())
        })
}

/// Converts IEEE-754 single-precision `f32` to IEEE-754 half-precision binary16 (`u16`)
/// using round-to-nearest-even.
pub(crate) fn f32_to_f16(val: f32) -> u16 {
    let bits = val.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x007f_ffff;

    if exp == 0xff {
        // Inf or NaN
        if mant == 0 {
            return sign | 0x7c00;
        }
        let nan_mant = ((mant >> 13) as u16).max(1);
        return sign | 0x7c00 | nan_mant;
    }

    let unbiased = exp - 127;
    if unbiased > 15 {
        // Overflow -> Inf
        return sign | 0x7c00;
    }
    if unbiased < -25 {
        // Underflow -> signed zero
        return sign;
    }
    if unbiased < -14 {
        // Subnormal f16 (including unbiased == -25 which rounds to 2^-24 when strictly above midpoint)
        let shift = (-14 - unbiased) as u32;
        let full_mant = 0x0080_0000 | mant;
        let round_bit = 1u32 << (12 + shift);
        let mut sub = full_mant >> (13 + shift);
        let rem = full_mant & ((1u32 << (13 + shift)) - 1);
        if rem > round_bit || (rem == round_bit && (sub & 1) != 0) {
            sub += 1;
        }
        return sign | (sub as u16);
    }

    // Normal f16
    let f16_exp = ((unbiased + 15) as u16) << 10;
    let mut f16_mant = (mant >> 13) as u16;
    let rem = mant & 0x1fff;
    if rem > 0x1000 || (rem == 0x1000 && (f16_mant & 1) != 0) {
        f16_mant += 1;
        if f16_mant == 0x0400 {
            return sign | (f16_exp + 0x0400);
        }
    }
    sign | f16_exp | f16_mant
}

/// Converts IEEE-754 half-precision binary16 (`u16`) to `f32`.
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1f) as u32;
    let mant = (bits & 0x03ff) as u32;

    let out_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal f16 -> normalize
            let shift = mant.leading_zeros() - 21; // 32 - 11 = 21
            let norm_mant = (mant << (shift + 13)) & 0x007f_ffff;
            let f32_exp = (127 - 14 - shift) << 23;
            sign | f32_exp | norm_mant
        }
    } else if exp == 0x1f {
        // Inf or NaN
        sign | 0x7f80_0000 | (mant << 13)
    } else {
        // Normal
        let f32_exp = (exp + 127 - 15) << 23;
        sign | f32_exp | (mant << 13)
    };
    f32::from_bits(out_bits)
}

pub(crate) fn encode_f16_le(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 2);
    for &x in vec {
        bytes.extend_from_slice(&f32_to_f16(x).to_le_bytes());
    }
    bytes
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn encode_f32_le(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for &x in vec {
        bytes.extend_from_slice(&x.to_le_bytes());
    }
    bytes
}

/// Decodes either IEEE-754 `f16` (`expected_dim * 2` bytes) or legacy `f32` (`expected_dim * 4` bytes).
pub(crate) fn decode_vector_le(bytes: &[u8], expected_dim: usize) -> Option<Vec<f32>> {
    if expected_dim == 0 {
        return None;
    }
    if bytes.len() == expected_dim * 2 {
        let mut out = Vec::with_capacity(expected_dim);
        for chunk in bytes.chunks_exact(2) {
            let val = f16_to_f32(u16::from_le_bytes(chunk.try_into().ok()?));
            out.push(if val.is_finite() { val } else { 0.0 });
        }
        Some(out)
    } else if bytes.len() == expected_dim * 4 {
        let mut out = Vec::with_capacity(expected_dim);
        for chunk in bytes.chunks_exact(4) {
            let val = f32::from_le_bytes(chunk.try_into().ok()?);
            out.push(if val.is_finite() { val } else { 0.0 });
        }
        Some(out)
    } else {
        None
    }
}

/// Outcome of embedding a search query ahead of the synchronous DB + matrix search.
#[derive(Debug, Clone)]
pub(crate) enum QueryVector {
    Disabled,
    Vector { model: String, values: Vec<f32> },
    Degraded { model: String, code: &'static str },
}

pub(crate) async fn embed_query(
    embedder: Option<&dyn Embedder>,
    query: &str,
) -> QueryVector {
    let Some(embedder) = embedder else {
        return QueryVector::Disabled;
    };
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return QueryVector::Disabled;
    }
    let input = vec![trimmed.to_owned()];
    match embedder.embed_batch(&input, true).await {
        Ok(mut vecs) if !vecs.is_empty() => QueryVector::Vector {
            model: embedder.model().to_owned(),
            values: vecs.remove(0),
        },
        Ok(_) => QueryVector::Degraded {
            model: embedder.model().to_owned(),
            code: "embed_unavailable",
        },
        Err(err) => QueryVector::Degraded {
            model: embedder.model().to_owned(),
            code: err.degraded_code(),
        },
    }
}

/// Skips the outbound embedder call when `query` is a pure exact-ID lookup with an
/// authoritative exact match in `db` for `project`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn embed_query_with_exact_id_skip(
    db: Option<&Connection>,
    project: i64,
    embedder: Option<&dyn Embedder>,
    query: &str,
) -> QueryVector {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return QueryVector::Disabled;
    }
    if let Some(conn) = db
        && super::retrieval::has_authoritative_exact_id_match(conn, project, trimmed)
            .unwrap_or(false)
    {
        return QueryVector::Disabled;
    }
    embed_query(embedder, trimmed).await
}

// ---- Content-addressed incremental chunk embedding (#3621 item 1)

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct EmbedRevisionStats {
    pub(crate) embedded_chunks: usize,
    pub(crate) reused_chunks: usize,
    pub(crate) skipped_secret_chunks: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedRevision {
    pub(crate) project: i64,
    pub(crate) proposal: i64,
    pub(crate) note: i64,
    pub(crate) chunks: Vec<chunker::NoteChunk>,
    pub(crate) cached_vectors: HashMap<String, (usize, Vec<u8>)>,
    pub(crate) skipped_secret_chunks: usize,
}

/// Step 1 (DB read): chunks the approved revision and loads `(input_hash -> (dim, vector_blob))`
/// from prior revisions of the same note (e.g. revision N-1) BEFORE any superseded vectors are deleted.
pub(crate) fn prepare_revision_for_embed(
    db: &Connection,
    project: i64,
    proposal: i64,
    model: &str,
) -> rusqlite::Result<Option<PreparedRevision>> {
    let row: Option<(i64, String, String, Option<String>)> = db
        .query_row(
            "SELECT note, title, body, json_extract(provenance, '$.record_id')
             FROM current_project_notes
             WHERE project = ?1 AND proposal = ?2",
            params![project, proposal],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((note, title, body, source_id)) = row else {
        return Ok(None);
    };

    let (chunks, skipped_secret_chunks) =
        chunker::build_note_chunks(&title, source_id.as_deref(), &body, model);

    // Load cached (input_hash -> (dim, vector)) from prior revisions of this same note (and current revision if re-indexing).
    let mut cached_vectors = HashMap::new();
    let mut stmt = db.prepare(
        "SELECT v.input_hash, v.dim, v.vector
         FROM note_chunk_vectors v
         JOIN note_revisions r ON r.proposal = v.proposal
         WHERE r.project = ?1 AND r.note = ?2 AND v.model = ?3",
    )?;
    let mut rows = stmt.query(params![project, note, model])?;
    while let Some(r) = rows.next()? {
        let hash: String = r.get(0)?;
        let dim: i64 = r.get(1)?;
        let blob: Vec<u8> = r.get(2)?;
        if dim > 0 {
            let d = dim as usize;
            if blob.len() == d * 2 {
                cached_vectors.entry(hash).or_insert((d, blob));
            } else if blob.len() == d * 4
                && let Some(vals) = decode_vector_le(&blob, d)
            {
                cached_vectors.entry(hash).or_insert((d, encode_f16_le(&vals)));
            }
        }
    }

    Ok(Some(PreparedRevision {
        project,
        proposal,
        note,
        chunks,
        cached_vectors,
        skipped_secret_chunks,
    }))
}

/// Step 3 (DB write): stores revision N's chunk vectors (both reused and newly embedded) and deletes
/// superseded chunk vectors from prior revisions of the same note. Safe against delayed writes:
/// only inserts if `proposal` is still in `current_project_notes`.
pub(crate) fn commit_revision_vectors(
    db: &Connection,
    prepared: &PreparedRevision,
    model: &str,
    new_vectors: &HashMap<String, (usize, Vec<u8>)>,
) -> rusqlite::Result<bool> {
    let still_current: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM current_project_notes WHERE project = ?1 AND proposal = ?2)",
        params![prepared.project, prepared.proposal],
        |r| r.get(0),
    )?;
    if !still_current {
        return Ok(false);
    }

    let tx = db.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM note_chunk_vectors WHERE proposal = ?1",
        params![prepared.proposal],
    )?;

    {
        let mut insert = tx.prepare(
            "INSERT INTO note_chunk_vectors
             (proposal, chunk_index, heading, text, byte_start, byte_end, input_hash, model, dim, vector)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for chunk in &prepared.chunks {
            let entry = prepared
                .cached_vectors
                .get(&chunk.input_hash)
                .or_else(|| new_vectors.get(&chunk.input_hash));
            let Some((dim, blob)) = entry else {
                continue;
            };
            insert.execute(params![
                prepared.proposal,
                chunk.chunk_index as i64,
                chunk.heading,
                "",
                chunk.byte_start as i64,
                chunk.byte_end as i64,
                chunk.input_hash,
                model,
                *dim as i64,
                blob,
            ])?;
        }
    }

    // Now that revision N vectors are persisted (after reusing N-1 cache), prune superseded revisions.
    tx.execute(
        "DELETE FROM note_chunk_vectors
         WHERE proposal IN (
           SELECT proposal FROM note_revisions
           WHERE project = ?1 AND note = ?2 AND proposal <> ?3
         )",
        params![prepared.project, prepared.note, prepared.proposal],
    )?;
    tx.commit()?;
    Ok(true)
}

/// End-to-end incremental embedding for one prepared revision: only POSTs uncached `input_hash` chunks.
pub(crate) async fn compute_missing_vectors(
    prepared: &PreparedRevision,
    embedder: &dyn Embedder,
    batch_size: usize,
) -> Result<(HashMap<String, (usize, Vec<u8>)>, EmbedRevisionStats), EmbedError> {
    let batch_size = batch_size.clamp(1, 128);
    let mut stats = EmbedRevisionStats {
        skipped_secret_chunks: prepared.skipped_secret_chunks,
        ..Default::default()
    };

    let mut missing_hashes: Vec<String> = Vec::new();
    let mut missing_texts: Vec<String> = Vec::new();
    let mut seen_missing: HashSet<String> = HashSet::new();

    for chunk in &prepared.chunks {
        if prepared.cached_vectors.contains_key(&chunk.input_hash) {
            stats.reused_chunks += 1;
        } else if seen_missing.insert(chunk.input_hash.clone()) {
            missing_hashes.push(chunk.input_hash.clone());
            missing_texts.push(chunk.embed_text.clone());
        }
    }

    let mut computed = HashMap::new();
    for (hashes_batch, texts_batch) in missing_hashes
        .chunks(batch_size)
        .zip(missing_texts.chunks(batch_size))
    {
        let vecs = embedder.embed_batch(texts_batch, false).await?;
        for (hash, vec) in hashes_batch.iter().zip(vecs) {
            let dim = vec.len();
            let blob = encode_f16_le(&vec);
            computed.insert(hash.clone(), (dim, blob));
        }
    }
    stats.embedded_chunks = computed.len();
    Ok((computed, stats))
}

/// Compacts legacy `f32` (`dim * 4` byte) blobs in `note_chunk_vectors` to IEEE-754 `f16` (`dim * 2` bytes)
/// in bounded batches so large workspaces do not spike memory during migration.
/// Returns the number of rows compacted.
pub(crate) fn compact_legacy_f32_vectors(db: &Connection) -> rusqlite::Result<usize> {
    const BATCH_SIZE: i64 = 500;
    let has_table: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'note_chunk_vectors')",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    let mut total_compacted = 0usize;
    loop {
        let rows: Vec<(i64, i64, usize, Vec<u8>)> = {
            let mut stmt = db.prepare_cached(
                "SELECT proposal, chunk_index, dim, vector
                 FROM note_chunk_vectors
                 WHERE dim > 0 AND length(vector) = dim * 4
                 LIMIT ?1",
            )?;
            stmt.query_map([BATCH_SIZE], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)? as usize,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        if rows.is_empty() {
            break;
        }
        let tx = db.unchecked_transaction()?;
        let mut batch_compacted = 0usize;
        {
            let mut update = tx.prepare_cached(
                "UPDATE note_chunk_vectors SET vector = ?3 WHERE proposal = ?1 AND chunk_index = ?2",
            )?;
            for (proposal, chunk_index, dim, blob) in rows {
                if let Some(vals) = decode_vector_le(&blob, dim) {
                    let f16_blob = encode_f16_le(&vals);
                    update.execute(params![proposal, chunk_index, f16_blob])?;
                    batch_compacted += 1;
                }
            }
        }
        tx.commit()?;
        total_compacted += batch_compacted;
        if batch_compacted == 0 {
            break;
        }
    }
    Ok(total_compacted)
}

// ---- In-memory contiguous Vec<f32> per-project cosine matrix cache

#[derive(Debug, Clone)]
pub(crate) struct ChunkMeta {
    pub(crate) proposal: i64,
    pub(crate) heading: String,
    pub(crate) byte_start: usize,
    pub(crate) byte_end: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectMatrix {
    pub(crate) model: String,
    pub(crate) dim: usize,
    /// Contiguous row-major L2-normalized floats: `data.len() == chunks.len() * dim`.
    pub(crate) data: Vec<f32>,
    pub(crate) chunks: Vec<ChunkMeta>,
    /// Distinct active notes with at least one indexed chunk vector for `model`.
    pub(crate) indexed_notes: usize,
    /// Total active (non-archived) notes in this project.
    pub(crate) total_notes: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct CosineNoteHit {
    pub(crate) proposal: i64,
    pub(crate) cosine: f32,
    pub(crate) best_chunk_idx: usize,
}

impl ProjectMatrix {
    /// Loads the full contiguous chunk-vector matrix for `project` + `model` from SQLite (no LIMIT 128).
    pub(crate) fn load(db: &Connection, project: i64, model: &str) -> rusqlite::Result<Self> {
        let total_notes: i64 = db.query_row(
            "SELECT count(*) FROM current_project_notes WHERE project = ?1",
            [project],
            |r| r.get(0),
        )?;

        let mut stmt = db.prepare(
            "SELECT c.proposal, r.note, c.heading,
                    c.byte_start, c.byte_end, c.dim, c.vector
             FROM note_chunk_vectors c
             JOIN current_project_notes r ON r.proposal = c.proposal
             WHERE r.project = ?1 AND c.model = ?2
             ORDER BY c.proposal ASC, c.chunk_index ASC",
        )?;
        let mut rows = stmt.query(params![project, model])?;

        let mut dim = 0usize;
        let mut data = Vec::new();
        let mut chunks = Vec::new();
        let mut indexed_note_ids = HashSet::new();

        while let Some(r) = rows.next()? {
            let row_dim: i64 = r.get(5)?;
            if row_dim <= 0 {
                continue;
            }
            let row_dim = row_dim as usize;
            if dim == 0 {
                dim = row_dim;
            } else if row_dim != dim {
                continue;
            }
            let blob: Vec<u8> = r.get(6)?;
            let Some(vec) = decode_vector_le(&blob, dim) else {
                continue;
            };
            let proposal: i64 = r.get(0)?;
            let note: i64 = r.get(1)?;
            let heading: String = r.get(2)?;
            let byte_start: i64 = r.get(3)?;
            let byte_end: i64 = r.get(4)?;

            indexed_note_ids.insert(note);
            data.extend_from_slice(&vec);
            chunks.push(ChunkMeta {
                proposal,
                heading,
                byte_start: byte_start.max(0) as usize,
                byte_end: byte_end.max(0) as usize,
            });
        }

        Ok(Self {
            model: model.to_owned(),
            dim,
            data,
            chunks,
            indexed_notes: indexed_note_ids.len(),
            total_notes: total_notes.max(0) as usize,
        })
    }

    /// Full-corpus exact cosine scan across the contiguous `Vec<f32>` matrix, max-pooled per note.
    /// Returns hits sorted descending by raw cosine (tie-breaking by `proposal` ASC).
    pub(crate) fn cosine_scan(&self, query: &[f32]) -> Vec<CosineNoteHit> {
        if self.dim == 0 || query.len() != self.dim || self.chunks.is_empty() {
            return Vec::new();
        }
        let dim = self.dim;
        let mut best_by_proposal: HashMap<i64, CosineNoteHit> = HashMap::new();

        for (idx, chunk) in self.chunks.iter().enumerate() {
            let offset = idx * dim;
            let row = &self.data[offset..offset + dim];
            let mut dot = 0.0f32;
            for (a, b) in query.iter().zip(row.iter()) {
                dot += a * b;
            }
            if !dot.is_finite() {
                continue;
            }
            match best_by_proposal.get_mut(&chunk.proposal) {
                Some(prev) if dot > prev.cosine => {
                    prev.cosine = dot;
                    prev.best_chunk_idx = idx;
                }
                None => {
                    best_by_proposal.insert(
                        chunk.proposal,
                        CosineNoteHit {
                            proposal: chunk.proposal,
                            cosine: dot,
                            best_chunk_idx: idx,
                        },
                    );
                }
                _ => {}
            }
        }

        let mut ranked: Vec<CosineNoteHit> = best_by_proposal.into_values().collect();
        ranked.sort_by(|a, b| {
            b.cosine
                .total_cmp(&a.cosine)
                .then_with(|| a.proposal.cmp(&b.proposal))
        });
        ranked
    }
}

/// Per-database in-memory cache of contiguous `ProjectMatrix` instances keyed by `project_id`.
#[derive(Default)]
pub(crate) struct VectorCache {
    projects: RwLock<HashMap<i64, Arc<ProjectMatrix>>>,
}

impl VectorCache {
    /// Returns the cached `ProjectMatrix` for `(project, model)` in O(1), loading from SQLite on miss
    /// or model change.
    pub(crate) fn get_or_load(
        &self,
        db: &Connection,
        project: i64,
        model: &str,
    ) -> rusqlite::Result<Arc<ProjectMatrix>> {
        if let Ok(guard) = self.projects.read()
            && let Some(existing) = guard.get(&project)
            && existing.model == model
        {
            return Ok(Arc::clone(existing));
        }
        let loaded = Arc::new(ProjectMatrix::load(db, project, model)?);
        if let Ok(mut guard) = self.projects.write() {
            guard.insert(project, Arc::clone(&loaded));
        }
        Ok(loaded)
    }

    /// Refreshes a project's cached matrix directly from SQLite.
    pub(crate) fn refresh_project(
        &self,
        db: &Connection,
        project: i64,
        model: &str,
    ) -> rusqlite::Result<Arc<ProjectMatrix>> {
        let loaded = Arc::new(ProjectMatrix::load(db, project, model)?);
        if let Ok(mut guard) = self.projects.write() {
            guard.insert(project, Arc::clone(&loaded));
        }
        Ok(loaded)
    }

    /// Invalidates a project's cached matrix (called on write, archive, unarchive, delete, reindex).
    pub(crate) fn invalidate_project(&self, project: i64) {
        if let Ok(mut guard) = self.projects.write() {
            guard.remove(&project);
        }
    }

    /// Returns cached `(indexed, total)` coverage in O(1) if loaded for `model`.
    pub(crate) fn cached_coverage(&self, project: i64, model: &str) -> Option<(usize, usize)> {
        let guard = self.projects.read().ok()?;
        let matrix = guard.get(&project)?;
        (matrix.model == model).then_some((matrix.indexed_notes, matrix.total_notes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_embed_timeout_default_and_resolution() {
        assert_eq!(QUERY_EMBED_TIMEOUT, Duration::from_millis(8000));

        // Unset, empty, zero, and invalid inputs fall back to default 8000ms.
        assert_eq!(resolve_query_timeout(None), Duration::from_millis(8000));
        assert_eq!(resolve_query_timeout(Some("")), Duration::from_millis(8000));
        assert_eq!(resolve_query_timeout(Some("   ")), Duration::from_millis(8000));
        assert_eq!(resolve_query_timeout(Some("0")), Duration::from_millis(8000));
        assert_eq!(resolve_query_timeout(Some("-100")), Duration::from_millis(8000));
        assert_eq!(resolve_query_timeout(Some("not-a-number")), Duration::from_millis(8000));
        assert_eq!(
            resolve_query_timeout(Some("99999999999999999999999999")),
            Duration::from_millis(8000)
        );

        // Valid values in range are honored (including surrounding whitespace).
        assert_eq!(resolve_query_timeout(Some("500")), Duration::from_millis(500));
        assert_eq!(resolve_query_timeout(Some("12000")), Duration::from_millis(12_000));
        assert_eq!(resolve_query_timeout(Some(" 15000 ")), Duration::from_millis(15_000));
        assert_eq!(resolve_query_timeout(Some("120000")), Duration::from_millis(120_000));

        // Out-of-range positive values are clamped to [500ms, 120_000ms].
        assert_eq!(resolve_query_timeout(Some("1")), Duration::from_millis(500));
        assert_eq!(resolve_query_timeout(Some("499")), Duration::from_millis(500));
        assert_eq!(resolve_query_timeout(Some("120001")), Duration::from_millis(120_000));
        assert_eq!(resolve_query_timeout(Some("600000")), Duration::from_millis(120_000));
    }

    #[test]
    fn parse_keep_alive_filters_unset_and_blank() {
        assert_eq!(parse_keep_alive(None), None);
        assert_eq!(parse_keep_alive(Some("")), None);
        assert_eq!(parse_keep_alive(Some(" \t\n ")), None);
        assert_eq!(parse_keep_alive(Some(" 20m ")), Some("20m".to_owned()));
        assert_eq!(parse_keep_alive(Some("-1")), Some("-1".to_owned()));
        assert_eq!(parse_keep_alive(Some("0")), Some("0".to_owned()));
    }

    #[test]
    fn ollama_payload_omits_keep_alive_by_default_and_serializes_explicit_override() {
        let base = HttpEmbedder::new(
            DEFAULT_EMBED_URL,
            DEFAULT_EMBED_MODEL,
            EmbedMode::Ollama,
            QUERY_EMBED_TIMEOUT,
            INDEX_EMBED_TIMEOUT,
        )
        .unwrap();

        let default_payload = base.build_embed_payload(&["hello".to_owned()], true);
        assert_eq!(default_payload["model"], DEFAULT_EMBED_MODEL);
        assert_eq!(default_payload["input"], json!(["hello"]));
        assert!(
            default_payload.get("keep_alive").is_none(),
            "default Ollama payload must omit keep_alive: {default_payload}"
        );
        assert_eq!(default_payload.as_object().unwrap().len(), 2);

        let blank_ka = base.clone().with_keep_alive(Some("   ".to_owned()));
        assert!(
            blank_ka
                .build_embed_payload(&["hello".to_owned()], false)
                .get("keep_alive")
                .is_none()
        );

        let dur_ka = base.clone().with_keep_alive(Some("20m".to_owned()));
        let dur_payload = dur_ka.build_embed_payload(&["hello".to_owned()], true);
        assert_eq!(dur_payload["keep_alive"], json!("20m"));
        assert!(dur_payload["keep_alive"].is_string());

        let neg_one_ka = base.clone().with_keep_alive(Some("-1".to_owned()));
        let neg_one_payload = neg_one_ka.build_embed_payload(&["hello".to_owned()], true);
        assert_eq!(neg_one_payload["keep_alive"], json!(-1));
        assert_eq!(neg_one_payload["keep_alive"].as_i64(), Some(-1));

        let zero_ka = base.clone().with_keep_alive(Some("0".to_owned()));
        let zero_payload = zero_ka.build_embed_payload(&["hello".to_owned()], false);
        assert_eq!(zero_payload["keep_alive"], json!(0));
        assert_eq!(zero_payload["keep_alive"].as_i64(), Some(0));

        let padded_int_ka = base.with_keep_alive(Some(" 300 ".to_owned()));
        let padded_int_payload = padded_int_ka.build_embed_payload(&["hello".to_owned()], true);
        assert_eq!(padded_int_payload["keep_alive"], json!(300));
        assert_eq!(padded_int_payload["keep_alive"].as_i64(), Some(300));
    }

    #[test]
    fn sb_embed_and_openai_payloads_unchanged() {
        let sb = HttpEmbedder::new(
            "http://127.0.0.1:8080/embed",
            "bge-m3",
            EmbedMode::SbEmbed,
            QUERY_EMBED_TIMEOUT,
            INDEX_EMBED_TIMEOUT,
        )
        .unwrap()
        .with_keep_alive(Some("20m".to_owned()));
        assert_eq!(
            sb.build_embed_payload(&["q".to_owned()], true),
            json!({ "texts": ["q"], "kind": "query" })
        );
        assert_eq!(
            sb.build_embed_payload(&["p".to_owned()], false),
            json!({ "texts": ["p"], "kind": "passage" })
        );

        let openai = HttpEmbedder::new(
            "https://api.openai.com/v1/embeddings",
            "text-embedding-3-small",
            EmbedMode::OpenAi,
            QUERY_EMBED_TIMEOUT,
            INDEX_EMBED_TIMEOUT,
        )
        .unwrap()
        .with_keep_alive(Some("-1".to_owned()));
        assert_eq!(
            openai.build_embed_payload(&["hello".to_owned()], true),
            json!({ "model": "text-embedding-3-small", "input": ["hello"] })
        );
    }
}
