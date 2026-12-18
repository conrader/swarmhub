//! Second Brain telemetry logging, bounded retention, and stats aggregation (`GET /api/projects/{id}/notes/stats`).
//!
//! Stable JSON response schema for `GET /api/projects/{id}/notes/stats?days=7` (`days` clamped `1..=90`, default `7`):
//! - Overview KPIs:
//!   `project_id`, `days`, `generated_ms`, `active_notes`, `archived_notes`, `total_notes`,
//!   `total_revisions`, `pending_proposals`, `total_chunks`, `embedded_chunks`, `embedded_notes`,
//!   `embed_model`, `bge_m3_coverage_pct`, `vector_coverage_pct`
//! - Storage footprint (`note_*` SQLite tables via `dbstat` with safe byte-length fallback):
//!   `dbstat_available`, `dbstat_total_bytes`, `dbstat_total_mib`,
//!   `dbstat_tables`: `[{ table, bytes, mib }]`
//! - Activity counts (`24h` and selected `days` window):
//!   `writes_24h`, `reads_24h`, `searches_24h`,
//!   `writes_window`, `reads_window`, `searches_window`
//! - Per-actor breakdown:
//!   `per_bot`: `[{ actor_name, writes_24h, reads_24h, searches_24h, writes_window, reads_window, searches_window, last_seen_ms }]`
//! - Recent activity feeds (resolved `note_title` from `note_revisions`):
//!   `recent_events` (unified, up to 50), `recent_writes` (up to 25), `recent_reads` (up to 25):
//!   `[{ id, event_type, actor_name, note_id, note_title, query_text, confidence, hit_count, latency_ms, created_ms }]`
//! - Retrieval insights:
//!   `top_read_notes`: `[{ note_id, title, read_count, last_read_ms }]`
//!   `weak_queries`: `[{ query_text, actor_name, confidence, hit_count, latency_ms, created_ms }]`
//! - Wikilink hubs & bounded cluster graph (<= 80 nodes, <= 200 edges):
//!   `top_hubs`: `[{ note_id, title, inbound_links, outbound_links, total_degree }]`
//!   `graph`: `{ nodes: [{ id, title, degree, inbound, outbound, archived, folder }], edges: [{ source, target }] }`

use super::{embedder, links, secret_scan};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

pub(crate) const DEFAULT_STATS_DAYS: i64 = 7;
pub(crate) const MIN_STATS_DAYS: i64 = 1;
pub(crate) const MAX_STATS_DAYS: i64 = 90;

pub(crate) const EVENT_RETENTION_DAYS: i64 = 30;
pub(crate) const EVENT_RETENTION_MS: i64 = EVENT_RETENTION_DAYS * 86_400_000;
pub(crate) const MAX_EVENTS_PER_PROJECT: i64 = 20_000;
const PRUNE_EVERY_N_INSERTS: u64 = 128;

const MAX_QUERY_LOG_CHARS: usize = 256;
const MAX_ACTOR_CHARS: usize = 64;
const RECENT_EVENTS_LIMIT: i64 = 50;
const RECENT_SUBSET_LIMIT: i64 = 25;
const TOP_READ_LIMIT: i64 = 15;
const WEAK_QUERIES_LIMIT: i64 = 25;
const TOP_HUBS_LIMIT: usize = 20;
const MAX_GRAPH_NODES: usize = 80;
const MAX_GRAPH_EDGES: usize = 200;
const ASYNC_LOG_TIMEOUT: Duration = Duration::from_millis(100);

static EVENT_INSERT_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub(crate) struct OwnedNoteEvent {
    pub(crate) project: i64,
    pub(crate) event_type: &'static str,
    pub(crate) actor_name: String,
    pub(crate) note_id: Option<i64>,
    pub(crate) query_text: Option<String>,
    pub(crate) confidence: Option<String>,
    pub(crate) hit_count: Option<i64>,
    pub(crate) latency_ms: Option<i64>,
    pub(crate) degraded: Option<String>,
    pub(crate) vector_ms: Option<i64>,
    pub(crate) created_ms: i64,
}

/// Encodes non-empty degradation flags (e.g. `["embed_timeout"]`) as a compact JSON array string.
pub(crate) fn encode_degraded(flags: &[String]) -> Option<String> {
    if flags.is_empty() {
        None
    } else {
        serde_json::to_string(flags).ok()
    }
}

/// Truncates `s` to at most `max_chars` Unicode scalar values on a valid UTF-8 boundary.
pub(crate) fn truncate_utf8_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => s[..byte_idx].to_owned(),
        None => s.to_owned(),
    }
}

/// Redacts secret-shaped values first, normalizes control characters, and truncates to `<= 256` chars.
pub(crate) fn sanitize_query_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let redacted = secret_scan::redact(trimmed);
    let normalized: String = redacted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let compact = normalized.trim();
    if compact.is_empty() {
        None
    } else {
        Some(truncate_utf8_chars(compact, MAX_QUERY_LOG_CHARS))
    }
}

pub(crate) fn sanitize_actor_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "operator".to_owned()
    } else {
        truncate_utf8_chars(trimmed, MAX_ACTOR_CHARS)
    }
}

fn has_events_table(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'note_events')",
        [],
        |r| r.get(0),
    )
}

fn has_event_telemetry_columns(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT count(*) = 2 FROM pragma_table_info('note_events') WHERE name IN ('degraded', 'vector_ms')",
        [],
        |r| r.get(0),
    )
}

fn record_event_with_schema(
    db: &Connection,
    event: &OwnedNoteEvent,
    has_telemetry_cols: bool,
) -> rusqlite::Result<()> {
    let actor = sanitize_actor_name(&event.actor_name);
    let query = event
        .query_text
        .as_deref()
        .and_then(sanitize_query_text);
    if has_telemetry_cols {
        db.execute(
            "INSERT INTO note_events
             (project, event_type, actor_name, note_id, query_text, confidence, hit_count, latency_ms, degraded, vector_ms, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                event.project,
                event.event_type,
                actor,
                event.note_id,
                query,
                event.confidence,
                event.hit_count,
                event.latency_ms,
                event.degraded,
                event.vector_ms,
                event.created_ms,
            ],
        )?;
    } else {
        db.execute(
            "INSERT INTO note_events
             (project, event_type, actor_name, note_id, query_text, confidence, hit_count, latency_ms, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                event.project,
                event.event_type,
                actor,
                event.note_id,
                query,
                event.confidence,
                event.hit_count,
                event.latency_ms,
                event.created_ms,
            ],
        )?;
    }
    let n = EVENT_INSERT_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_multiple_of(PRUNE_EVERY_N_INSERTS) {
        let _ = prune_events(
            db,
            event.project,
            event.created_ms,
            EVENT_RETENTION_MS,
            MAX_EVENTS_PER_PROJECT,
        );
    }
    Ok(())
}

/// Records one telemetry event synchronously on an existing writable SQLite connection.
/// Periodically runs bounded retention pruning so `note_events` stays compact.
pub(crate) fn record_event(db: &Connection, event: &OwnedNoteEvent) -> rusqlite::Result<()> {
    if !has_events_table(db)? {
        return Ok(());
    }
    let has_telemetry_cols = has_event_telemetry_columns(db)?;
    record_event_with_schema(db, event, has_telemetry_cols)
}

/// Records a batch of telemetry events synchronously inside a single SQLite transaction.
pub(crate) fn record_events_batch(
    db: &mut Connection,
    events: &[OwnedNoteEvent],
) -> rusqlite::Result<()> {
    if events.is_empty() || !has_events_table(db)? {
        return Ok(());
    }
    let has_telemetry_cols = has_event_telemetry_columns(db)?;
    let tx = db.transaction()?;
    for event in events {
        record_event_with_schema(&tx, event, has_telemetry_cols)?;
    }
    tx.commit()
}

/// Best-effort async telemetry recording for read-only HTTP routes:
/// runs outside the read snapshot with a short timeout so telemetry never fails or stalls a response.
pub(crate) async fn record_event_best_effort(
    history: crate::history::History,
    event: OwnedNoteEvent,
) {
    record_events_best_effort(history, vec![event]).await;
}

/// Best-effort async telemetry recording for multi-project read-only routes:
/// writes all events in a single SQLite transaction under one bounded timeout so telemetry
/// never performs sequential per-project SQLite writes on the response path.
pub(crate) async fn record_events_best_effort(
    history: crate::history::History,
    events: Vec<OwnedNoteEvent>,
) {
    if events.is_empty() {
        return;
    }
    let handle = tokio::task::spawn_blocking(move || {
        if let Ok(mut db) = history.db() {
            let _ = record_events_batch(&mut db, &events);
        }
    });
    let _ = tokio::time::timeout(ASYNC_LOG_TIMEOUT, handle).await;
}

/// Prunes `note_events` rows for `project` older than `retention_ms` and enforces `max_rows`.
/// Returns total deleted row count.
pub(crate) fn prune_events(
    db: &Connection,
    project: i64,
    now_ms: i64,
    retention_ms: i64,
    max_rows: i64,
) -> rusqlite::Result<usize> {
    if !has_events_table(db)? {
        return Ok(0);
    }
    let cutoff = now_ms.saturating_sub(retention_ms.max(0));
    let mut deleted = db.execute(
        "DELETE FROM note_events WHERE project = ?1 AND created_ms < ?2",
        params![project, cutoff],
    )?;

    if max_rows <= 0 {
        deleted += db.execute("DELETE FROM note_events WHERE project = ?1", [project])?;
        return Ok(deleted);
    }

    let boundary: Option<(i64, i64)> = db
        .query_row(
            "SELECT created_ms, id
             FROM note_events
             WHERE project = ?1
             ORDER BY created_ms DESC, id DESC
             LIMIT 1 OFFSET ?2",
            params![project, max_rows],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((bound_ms, bound_id)) = boundary {
        deleted += db.execute(
            "DELETE FROM note_events
             WHERE project = ?1
               AND (created_ms < ?2 OR (created_ms = ?2 AND id <= ?3))",
            params![project, bound_ms, bound_id],
        )?;
    }
    Ok(deleted)
}

fn round_1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round_3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn bytes_to_mib(bytes: i64) -> f64 {
    round_3(bytes.max(0) as f64 / (1024.0 * 1024.0))
}

struct DbstatReport {
    available: bool,
    total_bytes: i64,
    tables: Vec<(String, i64)>,
}

fn note_dbstat_breakdown(db: &Connection) -> DbstatReport {
    let dbstat_attempt: rusqlite::Result<Vec<(String, i64)>> = (|| {
        let mut stmt = db.prepare(
            "SELECT
               CASE
                 WHEN d.name LIKE 'note_fts%' THEN 'note_fts'
                 WHEN s.type = 'index' AND s.tbl_name LIKE 'note\\_%' ESCAPE '\\' THEN
                   CASE WHEN s.tbl_name LIKE 'note_fts%' THEN 'note_fts' ELSE s.tbl_name END
                 ELSE d.name
               END AS bucket,
               sum(d.pgsize) AS bytes
             FROM dbstat d
             LEFT JOIN sqlite_schema s ON s.name = d.name
             WHERE d.name LIKE 'note\\_%' ESCAPE '\\'
                OR (s.type = 'index' AND s.tbl_name LIKE 'note\\_%' ESCAPE '\\')
             GROUP BY bucket
             ORDER BY bytes DESC, bucket ASC",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })();

    if let Ok(tables) = dbstat_attempt {
        let total_bytes: i64 = tables.iter().map(|(_, b)| (*b).max(0)).sum();
        return DbstatReport {
            available: true,
            total_bytes,
            tables,
        };
    }

    // Fallback when SQLite was built without SQLITE_ENABLE_DBSTAT_VTAB: estimate payload bytes per table.
    let probes: [(&str, &str); 5] = [
        (
            "note_revisions",
            "SELECT coalesce(sum(length(title)+length(body)+length(source)+length(coalesce(provenance,''))+128), 0) FROM note_revisions",
        ),
        (
            "note_proposals",
            "SELECT coalesce(sum(length(title)+length(body)+length(source)+length(coalesce(provenance,''))+128), 0) FROM note_proposals",
        ),
        (
            "note_chunk_vectors",
            "SELECT coalesce(sum(length(vector)+length(heading)+length(input_hash)+64), 0) FROM note_chunk_vectors",
        ),
        (
            "note_links",
            "SELECT coalesce(sum(length(to_slug)+48), 0) FROM note_links",
        ),
        (
            "note_events",
            "SELECT coalesce(sum(length(event_type)+length(actor_name)+length(coalesce(query_text,''))+64), 0) FROM note_events",
        ),
    ];
    let mut tables = Vec::new();
    for (name, sql) in probes {
        if let Ok(bytes) = db.query_row(sql, [], |r| r.get::<_, i64>(0))
            && bytes > 0
        {
            tables.push((name.to_owned(), bytes));
        }
    }
    tables.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let total_bytes: i64 = tables.iter().map(|(_, b)| (*b).max(0)).sum();
    DbstatReport {
        available: false,
        total_bytes,
        tables,
    }
}

fn derive_folder(source_id: Option<&str>, source: &str) -> String {
    let candidate = source_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.contains('/'))
        .or_else(|| {
            let trimmed = source.trim();
            (!trimmed.starts_with("http://")
                && !trimmed.starts_with("https://")
                && trimmed.contains('/'))
            .then_some(trimmed)
        });
    let Some(path) = candidate else {
        return String::new();
    };
    let clean = path.trim_start_matches("./").trim_start_matches('/');
    match clean.rsplit_once('/') {
        Some((dir, _)) => dir.to_owned(),
        None => String::new(),
    }
}

fn query_event_rows(
    db: &Connection,
    project: i64,
    cutoff_window: i64,
    filter_clause: &str,
    limit: i64,
) -> rusqlite::Result<Vec<Value>> {
    let has_telemetry = has_event_telemetry_columns(db)?;
    let extra_cols = if has_telemetry {
        "e.degraded, e.vector_ms"
    } else {
        "NULL AS degraded, NULL AS vector_ms"
    };
    let sql = format!(
        "SELECT
           e.id,
           e.event_type,
           e.actor_name,
           e.note_id,
           (SELECT nr.title FROM note_revisions nr
            WHERE nr.project = e.project AND nr.note = e.note_id
            ORDER BY nr.revision DESC LIMIT 1) AS note_title,
           e.query_text,
           e.confidence,
           e.hit_count,
           e.latency_ms,
           e.created_ms,
           {extra_cols}
         FROM note_events e
         WHERE e.project = ?1
           AND e.created_ms >= ?2
           {filter_clause}
         ORDER BY e.created_ms DESC, e.id DESC
         LIMIT ?3"
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt
        .query_map(params![project, cutoff_window, limit], |r| {
            let degraded_raw: Option<String> = r.get(10)?;
            let degraded: Option<Value> = degraded_raw.map(|raw| {
                serde_json::from_str::<Vec<String>>(&raw)
                    .map(|flags| json!(flags))
                    .unwrap_or_else(|_| json!(raw))
            });
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "event_type": r.get::<_, String>(1)?,
                "actor_name": r.get::<_, String>(2)?,
                "note_id": r.get::<_, Option<i64>>(3)?,
                "note_title": r.get::<_, Option<String>>(4)?,
                "query_text": r.get::<_, Option<String>>(5)?,
                "confidence": r.get::<_, Option<String>>(6)?,
                "hit_count": r.get::<_, Option<i64>>(7)?,
                "latency_ms": r.get::<_, Option<i64>>(8)?,
                "created_ms": r.get::<_, i64>(9)?,
                "degraded": degraded,
                "vector_ms": r.get::<_, Option<i64>>(11)?,
            }))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Aggregates all Second Brain telemetry, storage, and wikilink graph stats strictly scoped to `project`.
pub(crate) fn project_stats(
    db: &Connection,
    project: i64,
    days: i64,
    now_ms: i64,
) -> rusqlite::Result<Value> {
    let days = days.clamp(MIN_STATS_DAYS, MAX_STATS_DAYS);
    let cutoff_24h = now_ms.saturating_sub(86_400_000);
    let cutoff_window = now_ms.saturating_sub(days.saturating_mul(86_400_000));

    // ---- 1. Overview KPIs (strictly filtered by project)
    let active_notes: i64 = db.query_row(
        "SELECT count(*) FROM current_project_notes WHERE project = ?1",
        [project],
        |r| r.get(0),
    )?;
    let total_notes: i64 = db.query_row(
        "SELECT count(DISTINCT note) FROM note_revisions WHERE project = ?1",
        [project],
        |r| r.get(0),
    )?;
    let archived_notes = total_notes.saturating_sub(active_notes);
    let total_revisions: i64 = db.query_row(
        "SELECT count(*) FROM note_revisions WHERE project = ?1",
        [project],
        |r| r.get(0),
    )?;
    let pending_proposals: i64 = db.query_row(
        "SELECT count(*) FROM note_proposals WHERE project = ?1 AND state = 'pending'",
        [project],
        |r| r.get(0),
    )?;

    let embed_model = embedder::configured_model_name();
    let has_chunks_table: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'note_chunk_vectors')",
        [],
        |r| r.get(0),
    )?;
    let (total_chunks, embedded_chunks, embedded_notes): (i64, i64, i64) = if has_chunks_table {
        db.query_row(
            "SELECT
               count(*),
               coalesce(sum(CASE WHEN c.model = ?2 AND length(c.vector) > 0 THEN 1 ELSE 0 END), 0),
               count(DISTINCT CASE WHEN c.model = ?2 AND length(c.vector) > 0 THEN c.proposal END)
             FROM note_chunk_vectors c
             JOIN current_project_notes n ON n.proposal = c.proposal
             WHERE n.project = ?1",
            params![project, embed_model],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?
    } else {
        (0, 0, 0)
    };
    let coverage_pct = if active_notes <= 0 {
        0.0
    } else {
        round_1(((embedded_notes as f64 / active_notes as f64) * 100.0).min(100.0))
    };

    let dbstat = note_dbstat_breakdown(db);
    let dbstat_tables_json: Vec<Value> = dbstat
        .tables
        .iter()
        .map(|(table, bytes)| {
            json!({
                "table": table,
                "bytes": bytes,
                "mib": bytes_to_mib(*bytes),
            })
        })
        .collect();

    // ---- 2. Event telemetry (strictly filtered by project)
    let events_ready = has_events_table(db)?;
    let (
        writes_24h,
        reads_24h,
        searches_24h,
        writes_window,
        reads_window,
        searches_window,
        per_bot,
        recent_events,
        recent_writes,
        recent_reads,
        top_read_notes,
        weak_queries,
    ) = if events_ready {
        let (w24, r24, s24, ww, rw, sw): (i64, i64, i64, i64, i64, i64) = db.query_row(
            "SELECT
               coalesce(sum(CASE WHEN created_ms >= ?2 AND event_type IN ('write','import','archive') THEN 1 ELSE 0 END), 0),
               coalesce(sum(CASE WHEN created_ms >= ?2 AND event_type = 'read' THEN 1 ELSE 0 END), 0),
               coalesce(sum(CASE WHEN created_ms >= ?2 AND event_type IN ('search','context_pack') THEN 1 ELSE 0 END), 0),
               coalesce(sum(CASE WHEN event_type IN ('write','import','archive') THEN 1 ELSE 0 END), 0),
               coalesce(sum(CASE WHEN event_type = 'read' THEN 1 ELSE 0 END), 0),
               coalesce(sum(CASE WHEN event_type IN ('search','context_pack') THEN 1 ELSE 0 END), 0)
             FROM note_events
             WHERE project = ?1 AND created_ms >= ?3",
            params![project, cutoff_24h, cutoff_window],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?;

        let per_bot: Vec<Value> = {
            let mut stmt = db.prepare(
                "SELECT
                   CASE WHEN trim(actor_name) = '' THEN 'unknown' ELSE actor_name END AS actor,
                   coalesce(sum(CASE WHEN created_ms >= ?2 AND event_type IN ('write','import','archive') THEN 1 ELSE 0 END), 0) AS w24,
                   coalesce(sum(CASE WHEN created_ms >= ?2 AND event_type = 'read' THEN 1 ELSE 0 END), 0) AS r24,
                   coalesce(sum(CASE WHEN created_ms >= ?2 AND event_type IN ('search','context_pack') THEN 1 ELSE 0 END), 0) AS s24,
                   coalesce(sum(CASE WHEN event_type IN ('write','import','archive') THEN 1 ELSE 0 END), 0) AS ww,
                   coalesce(sum(CASE WHEN event_type = 'read' THEN 1 ELSE 0 END), 0) AS rw,
                   coalesce(sum(CASE WHEN event_type IN ('search','context_pack') THEN 1 ELSE 0 END), 0) AS sw,
                   max(created_ms) AS last_seen
                 FROM note_events
                 WHERE project = ?1 AND created_ms >= ?3
                 GROUP BY actor
                 ORDER BY (ww + rw + sw) DESC, last_seen DESC, actor ASC
                 LIMIT 50",
            )?;
            stmt.query_map(params![project, cutoff_24h, cutoff_window], |r| {
                Ok(json!({
                    "actor_name": r.get::<_, String>(0)?,
                    "writes_24h": r.get::<_, i64>(1)?,
                    "reads_24h": r.get::<_, i64>(2)?,
                    "searches_24h": r.get::<_, i64>(3)?,
                    "writes_window": r.get::<_, i64>(4)?,
                    "reads_window": r.get::<_, i64>(5)?,
                    "searches_window": r.get::<_, i64>(6)?,
                    "last_seen_ms": r.get::<_, i64>(7)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };

        let recent_events =
            query_event_rows(db, project, cutoff_window, "", RECENT_EVENTS_LIMIT)?;
        let recent_writes = query_event_rows(
            db,
            project,
            cutoff_window,
            "AND e.event_type IN ('write','import','archive')",
            RECENT_SUBSET_LIMIT,
        )?;
        let recent_reads = query_event_rows(
            db,
            project,
            cutoff_window,
            "AND e.event_type IN ('read','search','context_pack')",
            RECENT_SUBSET_LIMIT,
        )?;

        let top_read_notes: Vec<Value> = {
            let mut stmt = db.prepare(
                "SELECT
                   e.note_id,
                   coalesce(
                     (SELECT nr.title FROM note_revisions nr
                      WHERE nr.project = e.project AND nr.note = e.note_id
                      ORDER BY nr.revision DESC LIMIT 1),
                     'Note #' || e.note_id
                   ) AS title,
                   count(*) AS read_count,
                   max(e.created_ms) AS last_read_ms
                 FROM note_events e
                 WHERE e.project = ?1
                   AND e.event_type = 'read'
                   AND e.note_id IS NOT NULL
                   AND e.created_ms >= ?2
                 GROUP BY e.note_id
                 ORDER BY read_count DESC, last_read_ms DESC, e.note_id ASC
                 LIMIT ?3",
            )?;
            stmt.query_map(params![project, cutoff_window, TOP_READ_LIMIT], |r| {
                Ok(json!({
                    "note_id": r.get::<_, i64>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "read_count": r.get::<_, i64>(2)?,
                    "last_read_ms": r.get::<_, i64>(3)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };

        let weak_queries: Vec<Value> = {
            let mut stmt = db.prepare(
                "SELECT
                   query_text,
                   actor_name,
                   confidence,
                   hit_count,
                   latency_ms,
                   created_ms
                 FROM note_events
                 WHERE project = ?1
                   AND created_ms >= ?2
                   AND event_type IN ('search', 'context_pack')
                   AND query_text IS NOT NULL
                   AND trim(query_text) <> ''
                   AND (coalesce(hit_count, 0) = 0 OR lower(coalesce(confidence, '')) = 'weak')
                 ORDER BY created_ms DESC, id DESC
                 LIMIT ?3",
            )?;
            stmt.query_map(params![project, cutoff_window, WEAK_QUERIES_LIMIT], |r| {
                Ok(json!({
                    "query_text": r.get::<_, String>(0)?,
                    "actor_name": r.get::<_, String>(1)?,
                    "confidence": r.get::<_, Option<String>>(2)?,
                    "hit_count": r.get::<_, Option<i64>>(3)?,
                    "latency_ms": r.get::<_, Option<i64>>(4)?,
                    "created_ms": r.get::<_, i64>(5)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };

        (
            w24,
            r24,
            s24,
            ww,
            rw,
            sw,
            per_bot,
            recent_events,
            recent_writes,
            recent_reads,
            top_read_notes,
            weak_queries,
        )
    } else {
        (0, 0, 0, 0, 0, 0, Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new())
    };

    // ---- 3. Wikilink hubs & bounded cluster graph (strictly filtered by project)
    let (top_hubs, graph_nodes, graph_edges) = build_hubs_and_graph(db, project)?;

    Ok(json!({
        "project_id": project,
        "days": days,
        "generated_ms": now_ms,
        "active_notes": active_notes,
        "archived_notes": archived_notes,
        "total_notes": total_notes,
        "total_revisions": total_revisions,
        "pending_proposals": pending_proposals,
        "total_chunks": total_chunks,
        "embedded_chunks": embedded_chunks,
        "embedded_notes": embedded_notes,
        "embed_model": embed_model,
        "bge_m3_coverage_pct": coverage_pct,
        "vector_coverage_pct": coverage_pct,
        "dbstat_available": dbstat.available,
        "dbstat_total_bytes": dbstat.total_bytes,
        "dbstat_total_mib": bytes_to_mib(dbstat.total_bytes),
        "dbstat_tables": dbstat_tables_json,
        "writes_24h": writes_24h,
        "reads_24h": reads_24h,
        "searches_24h": searches_24h,
        "writes_window": writes_window,
        "reads_window": reads_window,
        "searches_window": searches_window,
        "per_bot": per_bot,
        "recent_events": recent_events,
        "recent_writes": recent_writes,
        "recent_reads": recent_reads,
        "top_read_notes": top_read_notes,
        "weak_queries": weak_queries,
        "top_hubs": top_hubs,
        "graph": {
            "nodes": graph_nodes,
            "edges": graph_edges,
        },
    }))
}

fn build_hubs_and_graph(
    db: &Connection,
    project: i64,
) -> rusqlite::Result<(Vec<Value>, Vec<Value>, Vec<Value>)> {
    if !links::has_links_table(db)? {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }

    // Active note metadata for this project.
    struct NoteMeta {
        title: String,
        folder: String,
    }
    let mut meta_map: HashMap<i64, NoteMeta> = HashMap::new();
    {
        let mut stmt = db.prepare(
            "SELECT note, title, source, json_extract(provenance, '$.record_id')
             FROM current_project_notes
             WHERE project = ?1",
        )?;
        let mut rows = stmt.query([project])?;
        while let Some(r) = rows.next()? {
            let note_id: i64 = r.get(0)?;
            let title: String = r.get(1)?;
            let source: String = r.get(2)?;
            let source_id: Option<String> = r.get(3)?;
            let folder = derive_folder(source_id.as_deref(), &source);
            meta_map.insert(note_id, NoteMeta { title, folder });
        }
    }

    // Resolved active-to-active directed wikilink edges strictly within `project`.
    let mut edges: Vec<(i64, i64)> = Vec::new();
    let mut inbound: HashMap<i64, usize> = HashMap::new();
    let mut outbound: HashMap<i64, usize> = HashMap::new();
    {
        let mut stmt = db.prepare(
            "SELECT DISTINCT l.from_note, l.to_note
             FROM note_links l
             JOIN current_project_notes src ON src.proposal = l.from_proposal
             JOIN current_project_notes dst ON dst.project = l.project AND dst.note = l.to_note
             WHERE l.project = ?1
               AND l.to_note IS NOT NULL
               AND l.from_note <> l.to_note
             ORDER BY l.from_note ASC, l.to_note ASC",
        )?;
        let mut rows = stmt.query([project])?;
        while let Some(r) = rows.next()? {
            let from: i64 = r.get(0)?;
            let to: i64 = r.get(1)?;
            if !meta_map.contains_key(&from) || !meta_map.contains_key(&to) {
                continue;
            }
            edges.push((from, to));
            *outbound.entry(from).or_insert(0) += 1;
            *inbound.entry(to).or_insert(0) += 1;
        }
    }

    let mut connected_ids: Vec<i64> = {
        let mut set: HashSet<i64> = HashSet::new();
        for &(u, v) in &edges {
            set.insert(u);
            set.insert(v);
        }
        set.into_iter().collect()
    };

    let degree_of = |id: i64| -> (usize, usize, usize) {
        let in_deg = inbound.get(&id).copied().unwrap_or(0);
        let out_deg = outbound.get(&id).copied().unwrap_or(0);
        (in_deg + out_deg, in_deg, out_deg)
    };

    connected_ids.sort_by(|a, b| {
        let (da, ina, _) = degree_of(*a);
        let (db_deg, inb, _) = degree_of(*b);
        db_deg
            .cmp(&da)
            .then_with(|| inb.cmp(&ina))
            .then_with(|| a.cmp(b))
    });

    let top_hubs: Vec<Value> = connected_ids
        .iter()
        .take(TOP_HUBS_LIMIT)
        .filter_map(|&id| {
            let meta = meta_map.get(&id)?;
            let (total, in_deg, out_deg) = degree_of(id);
            Some(json!({
                "note_id": id,
                "title": meta.title,
                "inbound_links": in_deg,
                "outbound_links": out_deg,
                "total_degree": total,
            }))
        })
        .collect();

    let selected_nodes: Vec<i64> = connected_ids
        .into_iter()
        .take(MAX_GRAPH_NODES)
        .collect();
    let selected_set: HashSet<i64> = selected_nodes.iter().copied().collect();

    let graph_nodes: Vec<Value> = selected_nodes
        .iter()
        .filter_map(|&id| {
            let meta = meta_map.get(&id)?;
            let (total, in_deg, out_deg) = degree_of(id);
            Some(json!({
                "id": id,
                "title": meta.title,
                "degree": total,
                "inbound": in_deg,
                "outbound": out_deg,
                "archived": false,
                "folder": meta.folder,
            }))
        })
        .collect();

    let mut filtered_edges: Vec<(i64, i64)> = edges
        .into_iter()
        .filter(|(u, v)| selected_set.contains(u) && selected_set.contains(v))
        .collect();
    filtered_edges.sort_by(|a, b| {
        let score_a = degree_of(a.0).0 + degree_of(a.1).0;
        let score_b = degree_of(b.0).0 + degree_of(b.1).0;
        score_b
            .cmp(&score_a)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    filtered_edges.truncate(MAX_GRAPH_EDGES);

    let graph_edges: Vec<Value> = filtered_edges
        .into_iter()
        .map(|(source, target)| json!({"source": source, "target": target}))
        .collect();

    Ok((top_hubs, graph_nodes, graph_edges))
}
