//! The first accepted completion opens a fixed window and follows normal delivery.
//! Followers wait until we know whether the window has crossed the burst threshold.

use super::{CAPPED, Ctx, new_batch, turns_reserved, write_batch};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

const WINDOW_MS: i64 = 60_000;
pub(super) const BURST_THRESHOLD: i64 = 5;
pub(super) const HELD: &str = "Held until the 60-second sb-codejob window closes.";

pub(super) fn stale_reason(payload: &Value, now: i64) -> Option<String> {
    let ended = payload["ended"].as_str()?.trim();
    let time = chrono::DateTime::parse_from_rfc3339(ended)
        .or_else(|_| chrono::DateTime::parse_from_str(ended, "%Y-%m-%dT%H:%M:%S%.f%#z"))
        .or_else(|_| chrono::DateTime::parse_from_str(ended, "%Y%m%dT%H%M%S%.f%#z"))
        .ok()?;
    (time.timestamp_millis() < now - 2 * 3_600_000).then(|| format!("stale replay (ended {ended})"))
}

/// Called inside the ingest write transaction, after cooldown and staleness checks.
pub(super) fn hold_follower(ctx: &Ctx<'_>, trigger: i64, event: i64) -> rusqlite::Result<bool> {
    let window: Option<(i64, i64)> = ctx.db.query_row(
        "SELECT closes_ms, position FROM trigger_codejob_events WHERE trigger_id=?1 AND closes_ms>?2
         ORDER BY closes_ms DESC, position DESC LIMIT 1",
        params![trigger, ctx.now], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let (closes, position) = window.map_or((ctx.now + WINDOW_MS, 1), |(closes, last)| {
        (closes, last + 1)
    });
    ctx.db.execute(
        "INSERT INTO trigger_codejob_events(event,trigger_id,closes_ms,position,window_delivery) VALUES (?1,?2,?3,?4,?4>1)",
        params![event, trigger, closes, position],
    )?;
    if position > 1 {
        ctx.db.execute(
            "UPDATE trigger_events SET outcome_summary=?2 WHERE id=?1",
            params![event, HELD],
        )?;
    }
    Ok(position > 1)
}

// A definitely untyped batch is eligible again one hour after the outbox row was created.
const RETRY_DUE: &str = "(loose.batch IS NULL OR NOT EXISTS
    (SELECT 1 FROM bot_outbox o WHERE o.id=loose.batch AND o.created_ms>?1))";

/// On ingest, give the owner's digests first claim on newly available turns.
/// Small windows are released into normal batching by the clock.
pub(super) fn release(ctx: &Ctx<'_>, owner: Option<&str>) -> rusqlite::Result<usize> {
    let retry_before = ctx.now - 3_600_000;
    let windows = ctx
        .db
        .prepare_cached(&format!(
            "SELECT DISTINCT j.trigger_id,j.closes_ms,t.owner_bot,t.daily_action_cap,
           EXISTS (SELECT 1 FROM trigger_codejob_events x WHERE x.trigger_id=j.trigger_id
                   AND x.closes_ms=j.closes_ms AND x.position=?3)
         FROM trigger_loose_events loose JOIN trigger_codejob_events j ON j.event=loose.event
         JOIN triggers t ON t.id=j.trigger_id
         WHERE j.window_delivery AND j.closes_ms<=?2 AND {RETRY_DUE}
           AND (?4 IS NULL OR t.owner_bot=?4)
           AND NOT EXISTS (SELECT 1 FROM trigger_codejob_events first JOIN trigger_loose_events missing
                           ON missing.event=first.event WHERE first.trigger_id=j.trigger_id
                           AND first.closes_ms=j.closes_ms AND first.position=1)
         ORDER BY j.closes_ms,j.trigger_id"
        ))?
        .query_map(params![retry_before, ctx.now, BURST_THRESHOLD + 1, owner], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, bool>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut written = 0;
    for (trigger, closes, window_owner, cap, burst) in windows {
        if owner.is_some() && !burst {
            continue;
        }
        let members = "SELECT event FROM trigger_codejob_events WHERE trigger_id=?1 AND closes_ms=?2 AND window_delivery";
        let capped = turns_reserved(ctx, trigger, None)? >= cap;
        ctx.db.execute(
            &format!("UPDATE trigger_events SET outcome_summary=?3 WHERE id IN ({members})
                      AND state='dispatched' AND outcome_summary IN (?4,?5) AND outcome_summary!=?3"),
            params![trigger, closes, if capped { CAPPED } else { "" }, HELD, CAPPED],
        )?;
        if !burst {
            // At most four followers. Make them eligible for the ordinary per-owner batch on this tick.
            ctx.db.execute(
                "UPDATE trigger_codejob_events SET window_delivery=0 WHERE trigger_id=?1 AND closes_ms=?2 AND window_delivery",
                params![trigger, closes],
            )?;
        } else if !capped {
            // Keep the entire digest separate even if its first wake is still pending. Its membership
            // also keeps later arrivals out of it and survives an outbox retry or a process restart.
            let row = new_batch(ctx, &window_owner)?;
            ctx.db.execute(
                &format!("UPDATE trigger_event_batches AS b SET batch=?4 FROM trigger_loose_events loose
                    JOIN trigger_codejob_events j ON j.event=loose.event WHERE loose.event=b.event AND j.trigger_id=?2
                    AND j.closes_ms=?3 AND j.window_delivery AND {RETRY_DUE}"),
                params![retry_before, trigger, closes, row],
            )?;
            write_batch(ctx, row, true)?;
            written += 1;
        }
    }
    Ok(written)
}
