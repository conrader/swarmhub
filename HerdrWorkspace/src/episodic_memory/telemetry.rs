//! Like note_events, record outside read snapshots under one bounded wait.
//! No request, response, launch credential or error string enters the writer.
use super::search;
use crate::history::History;
use rusqlite::{Connection, params};
use std::time::Duration;

pub(super) struct Context {
    launch_id: i64,
    turn: Option<i64>,
    ms_since_rotation: Option<i64>,
}

/// Count sent tasks in the caller's own terminal session. The last natural
/// rotation belongs to the scoped bot, including when a helper does the search.
pub(super) fn context(db: &Connection, key: &str, bot_id: &str, now: i64) -> rusqlite::Result<Context> {
    db.query_row(
        "SELECT j.id,
                (SELECT NULLIF(count(*), 0) FROM journal t
                  WHERE t.core_id=j.core_id AND t.address=j.address AND t.created_ms=j.created_ms
                    AND t.kind='task' AND t.state='sent' AND t.id>=j.id),
                ?3 - (SELECT max(at_ms) FROM bot_context_rotations WHERE bot=?2 AND at_ms<=?3)
           FROM journal j WHERE j.launch_key=?1",
        params![key, bot_id, now],
        |r| Ok(Context { launch_id: r.get(0)?, turn: r.get(1)?, ms_since_rotation: r.get(2)? }),
    )
}

pub(super) struct Event {
    pub ts_ms: i64,
    pub bot_id: String,
    pub role: &'static str,
    pub context: Option<Context>,
    pub mcp: bool,
    pub total_latency_ms: u64,
    pub embed_latency_ms: u64,
    /// True only when the query used a resident vector index for this bot and dimension.
    pub warm: bool,
    pub hit_ids: Vec<i64>,
    pub response_chars: usize,
    pub fallback_reason: Option<&'static str>,
}

fn insert(db: &Connection, event: &Event) -> rusqlite::Result<()> {
    let ctx = event.context.as_ref();
    db.execute(
        "INSERT INTO bot_episode_search_events
         (ts_ms,bot_id,role,transport,launch_id,turn,ms_since_rotation,total_latency_ms,
          embed_latency_ms,warm,hit_count,hit_episode_ids,response_chars,degraded,fallback_reason)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
        params![
            event.ts_ms, event.bot_id, event.role, if event.mcp { "mcp" } else { "cli" },
            ctx.map(|c| c.launch_id), ctx.and_then(|c| c.turn), ctx.and_then(|c| c.ms_since_rotation),
            event.total_latency_ms, event.embed_latency_ms, event.warm, event.hit_ids.len(),
            serde_json::json!(event.hit_ids).to_string(), event.response_chars,
            event.fallback_reason.is_some(), event.fallback_reason,
        ],
    )?;
    // One small shared pilot log. Same 30-day / 20k-row policy as note_events.
    if db.last_insert_rowid() % 128 == 1 {
        db.execute(
            "DELETE FROM bot_episode_search_events WHERE ts_ms < ?1",
            [event.ts_ms.saturating_sub(30 * 86_400_000)],
        )?;
        db.execute(
            "DELETE FROM bot_episode_search_events WHERE id IN
             (SELECT id FROM bot_episode_search_events ORDER BY ts_ms DESC, id DESC LIMIT -1 OFFSET 20000)",
            [],
        )?;
    }
    Ok(())
}

pub(super) async fn record(history: History, event: Event) {
    let handle = tokio::task::spawn_blocking(move || {
        if let Ok(mut db) = history.db()
            && let Ok(tx) = db.transaction()
        {
            // Missing telemetry tables on older snapshots must not break LRU updates.
            let _ = insert(&tx, &event);
            let _ = search::touch_accessed(&tx, &event.bot_id, &event.hit_ids, event.ts_ms);
            let _ = tx.commit();
        }
    });
    let _ = tokio::time::timeout(Duration::from_millis(100), handle).await;
}
