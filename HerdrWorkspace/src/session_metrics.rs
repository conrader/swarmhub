//! How long each helper and each job ran, and how many tools a helper called, so efficiency can be measured.
//!
//! `session_metrics` (migration 113) has one row per helper launch and per finished job attempt. A job's row is
//! written by a trigger when its completion is recorded: submitted to finished. A helper's row is written when it
//! starts (a trigger on `helpers`) and closed here once its terminal is gone, with the tool calls the workspace saw
//! from its hooks (`tool_activity`). Counts kept in memory are lost on a workspace restart, so a helper that was
//! running then has no count. Read-only at `GET /api/metrics/sessions?bot=ID&from=YYYY-MM-DD&to=YYYY-MM-DD`.

use crate::{
    ApiError, Workspace,
    core::{Failure, Terminal},
    history::{History, StoreError, now},
};
use axum::{
    Json, Router,
    extract::{Query, State},
    routing::get,
};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
const LIMIT: i64 = 500;

/// Closes the rows of helpers whose terminal has ended: their end time and tool count.
pub(crate) fn close_ended_helpers(
    history: &History,
    core_id: &str,
    agents: &[Terminal],
    drafts: &crate::live_reply::Drafts,
) -> Result<(), StoreError> {
    let live: HashSet<&str> = agents
        .iter()
        .filter(|agent| agent.require_live().is_ok())
        .filter_map(Terminal::launch_key)
        .collect();
    let db = history.db()?;
    let open: Vec<(String, String)> = db
        .prepare_cached(
            "SELECT m.ref,j.launch_key FROM session_metrics m JOIN journal j ON j.id=CAST(m.ref AS INTEGER)
             WHERE m.kind='helper' AND m.ended_ms IS NULL AND j.core_id=?1
               AND (j.address IS NOT NULL OR j.state='not_sent')",
        )?
        .query_map([core_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (reference, key) in open {
        if live.contains(key.as_str()) {
            continue;
        }
        let calls = drafts.ended_tool_calls(&key)?;
        db.execute(
            "UPDATE session_metrics SET ended_ms=max(?3,started_ms),tool_calls=?4
             WHERE kind='helper' AND ref=?1 AND ended_ms IS NULL AND ?2 IS NOT NULL",
            params![reference, key, now(), calls.map(|n| n as i64)],
        )?;
    }
    Ok(())
}

pub(crate) fn routes() -> Router<Workspace> {
    Router::new().route("/api/metrics/sessions", get(list))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    bot: Option<String>,
    /// First day (UTC), `YYYY-MM-DD`, on which a session started.
    from: Option<String>,
    /// Last day (UTC), `YYYY-MM-DD`, on which a session started.
    to: Option<String>,
}

fn day(value: Option<&str>) -> Result<Option<i64>, ApiError> {
    value
        .map(|text| {
            chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|start| start.and_utc().timestamp_millis())
                .ok_or(ApiError::Core(Failure::Input("Give from and to as dates, like 2026-12-04.")))
        })
        .transpose()
}

async fn list(State(w): State<Workspace>, Query(filter): Query<Filter>) -> Result<Json<Value>, ApiError> {
    let from = day(filter.from.as_deref())?.unwrap_or(i64::MIN);
    let to = day(filter.to.as_deref())?.map_or(i64::MAX, |start| start + DAY_MS);
    let db = w.history.db()?;
    let sessions = db
        .prepare_cached(
            "SELECT kind,ref,bot,name,started_ms,ended_ms,tool_calls FROM session_metrics
             WHERE (?1 IS NULL OR bot=?1) AND started_ms>=?2 AND started_ms<?3
             ORDER BY started_ms DESC LIMIT ?4+1",
        )
        .map_err(StoreError::from)?
        .query_map(params![filter.bot, from, to, LIMIT], |row| {
            let started: i64 = row.get(4)?;
            let ended: Option<i64> = row.get(5)?;
            Ok(json!({
                "kind": row.get::<_, String>(0)?,
                "ref": row.get::<_, String>(1)?,
                "bot": row.get::<_, Option<String>>(2)?,
                "name": row.get::<_, String>(3)?,
                "started_ms": started,
                "ended_ms": ended,
                "duration_ms": ended.map(|ended| ended - started),
                "tool_calls": row.get::<_, Option<i64>>(6)?,
            }))
        })
        .map_err(StoreError::from)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)?;
    // One row past the limit says the list was cut short; it is not returned.
    let mut sessions = sessions;
    let truncated = sessions.len() > LIMIT as usize;
    sessions.truncate(LIMIT as usize);
    Ok(Json(json!({ "sessions": sessions, "truncated": truncated })))
}
