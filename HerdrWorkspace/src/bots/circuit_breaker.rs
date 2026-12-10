//! Passive work-lineage snapshots and audit events. The desk never consults these to make delivery decisions.

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const REJECTION: &str = "This action was rejected due to unacceptable risk";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Command {
    Status,
    ShadowLog { limit: u32 },
}

fn rejected(text: &str) -> bool {
    text.contains(REJECTION)
}

fn blocked(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "authentication_required",
        "no access",
        "cannot retrieve",
        "please log in",
        "waiting for approval",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| matches!(word, "401" | "403"))
}

// The live write already has a transaction. Keep telemetry's multi-row writes atomic within it
// and contain SQLite statement errors (for example during a rolling upgrade).
fn isolated(db: &Connection, record: impl FnOnce() -> rusqlite::Result<()>) {
    if let Err(error) = db.execute_batch("SAVEPOINT breaker_telemetry") {
        eprintln!("Breaker telemetry could not start: {error}");
        return;
    }
    if let Err(error) = record() {
        let _ = db.execute_batch("ROLLBACK TO breaker_telemetry; RELEASE breaker_telemetry");
        eprintln!("Breaker telemetry could not record an observation: {error}");
    } else if let Err(error) = db.execute_batch("RELEASE breaker_telemetry") {
        let _ = db.execute_batch("ROLLBACK TO breaker_telemetry; RELEASE breaker_telemetry");
        eprintln!("Breaker telemetry could not save an observation: {error}");
    }
}

pub(super) fn sent(db: &Connection, work: i64, now: i64) {
    isolated(db, || observe(db, work, now, false, None));
}

pub(super) fn replied(db: &Connection, work: i64, now: i64, id: i64, text: &str, declined: bool) {
    isolated(db, || {
        let source = rejected(text).then(|| format!("bot_message:{id}"));
        observe(db, work, now, declined || blocked(text), source.as_deref())
    });
}

pub(super) fn turn(db: &Connection, bot: &str, task: Option<i64>, now: i64, id: i64, text: &str) {
    let (blocked, rejected) = (blocked(text), rejected(text));
    if !blocked && !rejected {
        return;
    }
    isolated(db, || {
        let work = task
            .map(|task| task_work(db, task, Some(bot)))
            .transpose()?
            .flatten();
        let source = rejected.then(|| format!("journal_reply:{id}"));
        if let Some(work) = work {
            observe(db, work, now, blocked, source.as_deref())
        } else if let Some(source) = source {
            // A standalone bot turn may have no inter-bot lineage.
            audit(
                db,
                0,
                "codex_auto_review_reject",
                &Stats::default(),
                Some(&source),
                now,
            )
        } else {
            Ok(())
        }
    });
}

pub(crate) fn threaded_reply(
    db: &Connection,
    launch: &str,
    task: i64,
    now: i64,
    id: i64,
    text: &str,
) {
    if !rejected(text) {
        return;
    }
    isolated(db, || {
        if let super::Who::Bot(bot) = super::of_launch(db, launch)? {
            let source = format!("journal_reply:{id}");
            if let Some(work) = task_work(db, task, Some(&bot.id))? {
                return observe(db, work, now, blocked(text), Some(&source));
            }
            audit(
                db,
                0,
                "codex_auto_review_reject",
                &Stats::default(),
                Some(&source),
                now,
            )?;
        }
        Ok(())
    });
}

fn task_work(db: &Connection, task: i64, bot: Option<&str>) -> rusqlite::Result<Option<i64>> {
    db.query_row(
        "SELECT coalesce(
            (SELECT id FROM bot_work WHERE anchor=?1 AND (?2 IS NULL OR started_by=?2)
             ORDER BY id DESC LIMIT 1),
            (SELECT work FROM bot_outbox WHERE task=?1 AND (?2 IS NULL OR bot=?2)
             AND NOT EXISTS (SELECT 1 FROM bot_state WHERE key='person_steered:'||?1))
        )",
        params![task, bot],
        |row| row.get(0),
    )
}

// A journal artifact belongs to the newest valid task in its launch at publication time.
const ARTIFACT_TASK: &str = "
    SELECT t.id FROM journal t
    WHERE t.core_id=a.core_id AND t.address IS a.address AND t.created_ms=a.created_ms
      AND t.kind='task' AND t.state!='not_sent' AND t.id<a.id
    ORDER BY t.id DESC LIMIT 1";

pub(crate) fn saved_artifact(db: &Connection, id: i64, now: i64) {
    isolated(db, || {
        let task: Option<i64> = db.query_row(
            &format!("SELECT ({ARTIFACT_TASK}) FROM journal a WHERE a.id=?1"),
            [id],
            |row| row.get(0),
        )?;
        if let Some(work) = task
            .map(|task| task_work(db, task, None))
            .transpose()?
            .flatten()
        {
            refresh_artifacts(db, work, now)?;
        }
        Ok(())
    });
}

// Also reconcile artifacts saved before work was assigned to their task.
fn refresh_artifacts(db: &Connection, work: i64, now: i64) -> rusqlite::Result<i64> {
    let artifacts: i64 = db.prepare_cached(&format!(
        "WITH tasks(id) AS (
            SELECT anchor FROM bot_work WHERE id=?1 AND anchor IS NOT NULL
            UNION
            SELECT task FROM bot_outbox WHERE work=?1 AND task IS NOT NULL
              AND NOT EXISTS (SELECT 1 FROM bot_state WHERE key='person_steered:'||task)
              AND NOT EXISTS (SELECT 1 FROM bot_work WHERE anchor=task AND id!=?1)
         )
         SELECT count(DISTINCT a.id) FROM tasks JOIN journal t ON t.id=tasks.id
         JOIN journal a ON a.core_id=t.core_id AND a.address IS t.address AND a.created_ms=t.created_ms
           AND a.id>t.id AND a.kind='artifact'
         JOIN artifacts ON artifacts.id=a.id
         WHERE ({ARTIFACT_TASK})=t.id"
    ))?.query_row([work], |row| row.get(0))?;
    db.execute(
        "INSERT INTO bot_work_breaker(work_id,artifact_count,updated_ms) VALUES(?1,?2,?3)
         ON CONFLICT(work_id) DO UPDATE SET artifact_count=max(artifact_count,excluded.artifact_count),
           updated_ms=max(updated_ms,excluded.updated_ms)",
        params![work, artifacts, now],
    )?;
    db.query_row(
        "SELECT artifact_count FROM bot_work_breaker WHERE work_id=?1",
        [work],
        |row| row.get(0),
    )
}

#[derive(Default)]
struct Stats {
    hops: i64,
    bots: BTreeSet<String>,
    pairs: BTreeMap<(String, String), [u64; 2]>,
    blocks: i64,
    artifacts: i64,
}

fn encode(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("breaker data is serializable")
}

fn observe(
    db: &Connection,
    work: i64,
    now: i64,
    block: bool,
    rejection: Option<&str>,
) -> rusqlite::Result<()> {
    let artifacts = refresh_artifacts(db, work, now)?;
    let (blocks, previous): (i64, Option<String>) = db.query_row(
        "SELECT block_replies,shadow_tripped_reason FROM bot_work_breaker WHERE work_id=?1",
        [work],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut stats = Stats {
        blocks: blocks + i64::from(block && artifacts == 0),
        artifacts,
        ..Stats::default()
    };
    let mut recent = 0;
    let mut stmt = db.prepare_cached(
        "SELECT sender,receiver,sent_ms FROM bot_messages WHERE work=?1 AND kind IN ('ask','handoff')",
    )?;
    let hops = stmt.query_map([work], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for hop in hops {
        let (from, to, at) = hop?;
        stats.hops += 1;
        recent += i64::from((now.saturating_sub(45 * MINUTE_MS)..=now).contains(&at));
        stats.bots.extend([from.clone(), to.clone()]);
        let (pair, direction) = if from < to {
            ((from, to), 0)
        } else {
            ((to, from), 1)
        };
        stats.pairs.entry(pair).or_default()[direction] += 1;
    }
    let trips: BTreeMap<_, _> = stats
        .pairs
        .iter()
        .map(|(pair, &[out, back])| (encode(pair), out.min(back)))
        .collect();
    let reason = if artifacts > 0 || previous.is_some() {
        None
    } else if stats.bots.len() >= 3 {
        Some("distinct_bots_limit")
    } else if recent >= 4 {
        Some("hop_rate_limit")
    } else if trips.values().any(|count| *count >= 2) {
        Some("pair_ping_pong")
    } else if stats.blocks >= 2 {
        Some("repeated_block")
    } else {
        None
    };
    db.execute(
        "UPDATE bot_work_breaker SET hop_count=?2,distinct_bots_json=?3,pair_trips_json=?4,block_replies=?5,
           breaker_state=CASE WHEN ?6 IS NULL THEN breaker_state ELSE 'shadow_tripped' END,
           shadow_tripped_reason=coalesce(?6,shadow_tripped_reason),
           shadow_tripped_at_ms=CASE WHEN ?6 IS NULL THEN shadow_tripped_at_ms ELSE ?7 END
         WHERE work_id=?1",
        params![work, stats.hops, encode(&stats.bots), encode(&trips), stats.blocks, reason, now],
    )?;
    if let Some(reason) = reason {
        audit(db, work, reason, &stats, None, now)?;
    }
    if let Some(source) = rejection {
        audit(
            db,
            work,
            "codex_auto_review_reject",
            &stats,
            Some(source),
            now,
        )?;
    }
    Ok(())
}

fn audit(
    db: &Connection,
    work: i64,
    reason: &str,
    stats: &Stats,
    detail: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO bot_circuit_breaker_shadow_log
           (work_id,reason,hop_count,distinct_bots_json,block_replies,artifact_count,detail,created_ms)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(detail) WHERE reason='codex_auto_review_reject' DO NOTHING",
        params![work, reason, stats.hops, encode(&stats.bots), stats.blocks, stats.artifacts, detail, now],
    )?;
    Ok(())
}

pub(crate) fn hourly_shadow_count(db: &Connection, now_ms: i64) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT count(*) FROM bot_circuit_breaker_shadow_log
         WHERE created_ms>?1 AND created_ms<=?2 AND reason!='codex_auto_review_reject'",
        params![now_ms.saturating_sub(HOUR_MS), now_ms],
        |row| row.get(0),
    )
}

fn decode(text: String) -> rusqlite::Result<Value> {
    serde_json::from_str(&text)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

pub(super) fn inspect(db: &Connection, command: Command, now: i64) -> rusqlite::Result<String> {
    let report = match command {
        Command::Status => {
            let open = db.prepare_cached(
                "SELECT b.work_id,b.hop_count,b.distinct_bots_json,b.pair_trips_json,b.block_replies,
                        b.artifact_count,b.breaker_state,b.shadow_tripped_reason,b.shadow_tripped_at_ms,b.updated_ms
                 FROM bot_work_breaker b JOIN bot_work w ON w.id=b.work_id
                 WHERE w.state='open' AND b.artifact_count=0 ORDER BY b.updated_ms DESC,b.work_id DESC",
            )?.query_map([], |r| Ok(json!({
                "work_id": r.get::<_, i64>(0)?, "hop_count": r.get::<_, i64>(1)?,
                "distinct_bots": decode(r.get(2)?)?, "pair_trips": decode(r.get(3)?)?,
                "block_replies": r.get::<_, i64>(4)?, "artifact_count": r.get::<_, i64>(5)?,
                "breaker_state": r.get::<_, String>(6)?, "shadow_tripped_reason": r.get::<_, Option<String>>(7)?,
                "shadow_tripped_at_ms": r.get::<_, Option<i64>>(8)?, "updated_ms": r.get::<_, i64>(9)?,
            })))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let hourly = hourly_shadow_count(db, now)?;
            json!({"hourly_shadow_count": hourly, "hourly_shadow_limit": 4,
                   "exceeds_hourly_shadow_limit": hourly > 4, "open_zero_artifact_work": open})
        }
        Command::ShadowLog { limit } => {
            let rows = db.prepare_cached(
                "SELECT id,work_id,reason,hop_count,distinct_bots_json,block_replies,artifact_count,detail,created_ms
                 FROM bot_circuit_breaker_shadow_log WHERE created_ms>=?1 AND created_ms<=?2
                 ORDER BY created_ms DESC,id DESC LIMIT ?3",
            )?.query_map(params![now.saturating_sub(48 * HOUR_MS), now, limit], |r| {
                let work = r.get::<_, i64>(1)?;
                Ok(json!({
                    "id": r.get::<_, i64>(0)?, "work_id": (work != 0).then_some(work),
                    "reason": r.get::<_, String>(2)?, "hop_count": r.get::<_, i64>(3)?,
                    "distinct_bots": decode(r.get(4)?)?, "block_replies": r.get::<_, i64>(5)?,
                    "artifact_count": r.get::<_, i64>(6)?, "detail": r.get::<_, Option<String>>(7)?,
                    "created_ms": r.get::<_, i64>(8)?,
                }))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            json!(rows)
        }
    };
    Ok(serde_json::to_string_pretty(&report).expect("breaker report serializes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;

    fn start(db: &Connection) -> i64 {
        db.query_row(
            "INSERT INTO bot_work(started_by,owner,origin,chain,started_ms)
             VALUES('a','a','none','[]',0) RETURNING id",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn hop(db: &Connection, work: i64, from: &str, to: &str, now: i64) {
        db.execute(
            "INSERT INTO bot_messages(work,kind,sender,receiver,text,state,sent_ms)
             VALUES(?1,'ask',?2,?3,'check','open',?4)",
            params![work, from, to, now],
        )
        .unwrap();
        sent(db, work, now);
    }

    fn status(db: &Connection, now: i64) -> Value {
        serde_json::from_str(&inspect(db, Command::Status, now).unwrap()).unwrap()
    }

    fn log(db: &Connection, now: i64, limit: u32) -> Value {
        serde_json::from_str(&inspect(db, Command::ShadowLog { limit }, now).unwrap()).unwrap()
    }

    #[test]
    fn hop_rate_uses_a_rolling_45_minute_window_and_wins_over_pair_trips() {
        let (_scratch, history) = testing::journal(&[]);
        let db = history.db().unwrap();
        let work = start(&db);
        hop(&db, work, "a", "b", 1);
        for at in [60, 75, 90] {
            hop(&db, work, "a", "b", at * MINUTE_MS);
        }
        assert_eq!(log(&db, 90 * MINUTE_MS, 10), json!([]));
        hop(&db, work, "b", "a", 105 * MINUTE_MS);
        assert_eq!(log(&db, 105 * MINUTE_MS, 10)[0]["reason"], "hop_rate_limit");
        assert_eq!(log(&db, 105 * MINUTE_MS, 10)[0]["hop_count"], 5);
        hop(&db, work, "b", "a", 106 * MINUTE_MS);
        assert_eq!(log(&db, 106 * MINUTE_MS, 10).as_array().unwrap().len(), 1);
    }

    #[test]
    fn two_round_trips_require_both_directions() {
        let (_scratch, history) = testing::journal(&[]);
        let db = history.db().unwrap();
        let work = start(&db);
        for at in [1, HOUR_MS, 2 * HOUR_MS] {
            hop(&db, work, "a", "b", at);
        }
        hop(&db, work, "b", "a", 3 * HOUR_MS);
        assert_eq!(log(&db, 3 * HOUR_MS, 10), json!([]));
        hop(&db, work, "b", "a", 4 * HOUR_MS);
        assert_eq!(log(&db, 4 * HOUR_MS, 10)[0]["reason"], "pair_ping_pong");
        assert_eq!(
            status(&db, 4 * HOUR_MS)["open_zero_artifact_work"][0]["pair_trips"][r#"["a","b"]"#],
            2
        );
    }

    #[test]
    fn block_patterns_and_declines_count_only_without_artifacts() {
        for text in [
            "HTTP 401",
            "403 Forbidden",
            "AUTHENTICATION_REQUIRED",
            "No access",
            "Cannot retrieve the file",
            "Please log in",
            "Waiting for approval",
        ] {
            assert!(blocked(text), "{text}");
        }
        assert!(!blocked("Finished item 4012"));
        let (_scratch, history) = testing::journal(&[]);
        let db = history.db().unwrap();
        let work = start(&db);
        hop(&db, work, "a", "b", 10);
        replied(&db, work, 11, 2, "Waiting for approval", false);
        assert_eq!(log(&db, 11, 10), json!([]));
        replied(&db, work, 12, 3, "Insufficient time", true);
        assert_eq!(log(&db, 12, 10)[0]["reason"], "repeated_block");
        assert_eq!(log(&db, 12, 10)[0]["block_replies"], 2);
        db.execute(
            "UPDATE bot_work_breaker SET artifact_count=1 WHERE work_id=?1",
            [work],
        )
        .unwrap();
        replied(&db, work, 13, 4, "HTTP 403", false);
        let blocks: i64 = db
            .query_row("SELECT block_replies FROM bot_work_breaker", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(blocks, 2);
    }

    #[test]
    fn standalone_rejection_is_deduplicated_by_source_and_outside_alert_volume() {
        let (_scratch, history) = testing::journal(&[]);
        let db = history.db().unwrap();
        for at in [10, 11] {
            turn(&db, "a", None, at, 55, REJECTION);
        }
        assert_eq!(
            log(&db, 11, 5),
            json!([{
                "id": 1, "work_id": null, "reason": "codex_auto_review_reject", "hop_count": 0,
                "distinct_bots": [], "block_replies": 0, "artifact_count": 0,
                "detail": "journal_reply:55", "created_ms": 10
            }])
        );
        assert_eq!(hourly_shadow_count(&db, 11).unwrap(), 0);
        assert_eq!(log(&db, 49 * HOUR_MS, 5), json!([]));
    }

    #[test]
    fn status_and_log_format_recent_rows_without_changing_saved_state() {
        let (_scratch, history) = testing::journal(&[]);
        let db = history.db().unwrap();
        for _ in 0..5 {
            let work = start(&db);
            hop(&db, work, "a", "b", 100);
            hop(&db, work, "b", "c", 101);
        }
        db.pragma_update(None, "query_only", true).unwrap();
        assert_eq!(hourly_shadow_count(&db, 100).unwrap(), 0);
        assert_eq!(hourly_shadow_count(&db, 101).unwrap(), 5);
        assert_eq!(hourly_shadow_count(&db, 101 + HOUR_MS).unwrap(), 0);
        let status = status(&db, 101);
        assert_eq!(status["hourly_shadow_count"], 5);
        assert_eq!(status["exceeds_hourly_shadow_limit"], true);
        let work = &status["open_zero_artifact_work"][0];
        assert_eq!(work["work_id"], 5);
        assert_eq!(work["distinct_bots"], json!(["a", "b", "c"]));
        assert_eq!(work["breaker_state"], "shadow_tripped");
        assert_eq!(work["artifact_count"], 0);
        let log = log(&db, 101, 2);
        assert_eq!(log.as_array().unwrap().len(), 2);
        assert_eq!(log[0]["reason"], "distinct_bots_limit");
        assert_eq!(log[0]["work_id"], 5);
        assert_eq!(log[1]["work_id"], 4);
    }
}
