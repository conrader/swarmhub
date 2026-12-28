//! One line per search, written after the bot has its answer. Nothing here may hold a search up: the count of
//! turns reads the journal, and the writer can be busy for seconds.
//! No request, response, launch credential or error string enters the writer.
use super::search;
use crate::history::{self, History};
use rusqlite::{Connection, TransactionBehavior, params};
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

/// How long one attempt waits for SQLite's write lock, and how many attempts there are.
const LOCK_WAIT: Duration = Duration::from_millis(250);
const ATTEMPTS: u64 = 20;
/// With more events than this waiting for the writer, further ones are dropped.
const MAX_WAITING: usize = 32;
static WAITING: AtomicUsize = AtomicUsize::new(0);

struct Context {
    launch_id: i64,
    turn: Option<i64>,
    ms_since_rotation: Option<i64>,
}

/// Counts sent tasks in the caller's own terminal session. The last natural rotation belongs to the scoped bot,
/// including when a helper does the search. `journal_session_task_times` leaves the replies and steps of the
/// session out: reading each of its journal rows cost more than the search itself.
pub(super) const CONTEXT_SQL: &str = "SELECT j.id,
                (SELECT NULLIF(count(*), 0) FROM journal t INDEXED BY journal_session_task_times
                  WHERE t.core_id=j.core_id AND t.address=j.address AND t.created_ms=j.created_ms
                    AND t.at_ms>=j.at_ms AND t.at_ms<=?3
                    AND t.kind='task' AND t.state!='not_sent' AND t.state='sent' AND t.id>=j.id),
                ?3 - (SELECT max(at_ms) FROM bot_context_rotations WHERE bot=?2 AND at_ms<=?3)
           FROM journal j WHERE j.launch_key=?1";

fn context(db: &Connection, key: &str, bot_id: &str, now: i64) -> rusqlite::Result<Context> {
    db.query_row(CONTEXT_SQL, params![key, bot_id, now],
        |r| Ok(Context { launch_id: r.get(0)?, turn: r.get(1)?, ms_since_rotation: r.get(2)? }))
}

pub(super) struct Event {
    pub ts_ms: i64,
    pub bot_id: String,
    /// The bot that searched in the memory of `bot_id` without being it. Such a search only reads.
    pub reader_bot_id: Option<String>,
    pub role: &'static str,
    pub mcp: bool,
    pub total_latency_ms: u64,
    pub embed_latency_ms: u64,
    /// True only when the query used a resident vector index for this bot and dimension.
    pub warm: bool,
    pub hit_ids: Vec<i64>,
    pub response_chars: usize,
    pub fallback_reason: Option<&'static str>,
}

fn insert(db: &Connection, event: &Event, ctx: Option<&Context>) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO bot_episode_search_events
         (ts_ms,bot_id,role,transport,launch_id,turn,ms_since_rotation,total_latency_ms,
          embed_latency_ms,warm,hit_count,hit_episode_ids,response_chars,degraded,fallback_reason,reader_bot_id)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
        params![
            event.ts_ms, event.bot_id, event.role, if event.mcp { "mcp" } else { "cli" },
            ctx.map(|c| c.launch_id), ctx.and_then(|c| c.turn), ctx.filter(|_| event.reader_bot_id.is_none()).and_then(|c| c.ms_since_rotation),
            event.total_latency_ms, event.embed_latency_ms, event.warm, event.hit_ids.len(),
            serde_json::json!(event.hit_ids).to_string(), event.response_chars,
            event.fallback_reason.is_some(), event.fallback_reason, event.reader_bot_id,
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

/// On a connection of its own: waiting for another process under the workspace's writer mutex would make every
/// other writer of the server wait too.
fn write(journal: &Path, event: &Event, ctx: Option<&Context>) -> rusqlite::Result<()> {
    let mut db = history::connect(journal, LOCK_WAIT)?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Missing telemetry tables on older snapshots must not break LRU updates.
    let _ = insert(&tx, event, ctx);
    if event.reader_bot_id.is_none() {
        let _ = search::touch_accessed(&tx, &event.bot_id, &event.hit_ids, event.ts_ms);
    }
    tx.commit()
}

/// Returns at once. The event is written in the background, or dropped when the writer stays busy.
pub(super) fn record(history: &History, launch_key: String, event: Event) {
    struct Place;
    impl Drop for Place {
        fn drop(&mut self) {
            WAITING.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    let earlier = WAITING.fetch_add(1, Ordering::AcqRel);
    let place = Place;
    if earlier >= MAX_WAITING {
        return;
    }
    let history = history.clone();
    runtime.spawn_blocking(move || {
        let _place = place;
        let ctx = history.read_snapshot(|db| context(db, &launch_key, &event.bot_id, event.ts_ms)).ok();
        for attempt in 1..=ATTEMPTS {
            match history::defer_if_busy(write(history.file(), &event, ctx.as_ref())) {
                Ok(None) => std::thread::sleep(Duration::from_millis((50 * attempt).min(500))),
                _ => return,
            }
        }
    });
}
