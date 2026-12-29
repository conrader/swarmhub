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
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
const LIMIT: i64 = 500;
/// Grace window for freshly-admitted `pending` launches that do not have a Core address yet.
const PENDING_GRACE_MS: i64 = 5 * 60 * 1_000;

/// Captures open helper metric rows eligible for closure before asking Core for its terminal list.
/// A helper that acquires an address during or after that RPC must not be closed against a stale snapshot.
pub(crate) fn open_helper_candidates(
    history: &History,
    core_id: &str,
) -> Result<Vec<(String, String)>, StoreError> {
    let db = history.db()?;
    let open = db
        .prepare_cached(
            "SELECT m.ref,j.launch_key FROM session_metrics m JOIN journal j ON j.id=CAST(m.ref AS INTEGER)
             WHERE m.kind='helper' AND m.ended_ms IS NULL AND j.core_id=?1
               AND (j.address IS NOT NULL OR j.state='not_sent')",
        )?
        .query_map([core_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(open)
}

/// Closes pre-snapshotted helper rows whose terminal has ended: their end time and tool count.
pub(crate) fn close_ended_helpers(
    history: &History,
    agents: &[Terminal],
    drafts: &crate::live_reply::Drafts,
    open: Vec<(String, String)>,
) -> Result<(), StoreError> {
    if open.is_empty() {
        return Ok(());
    }
    let live: HashSet<&str> = agents
        .iter()
        .filter(|agent| agent.require_live().is_ok())
        .filter_map(Terminal::launch_key)
        .collect();
    let db = history.db()?;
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

/// Captures open helper metric refs that are already eligible for stale-row reconciliation
/// before asking Core for its terminal list.
pub(crate) fn stale_helper_candidates(
    history: &History,
    now_ms: i64,
) -> Result<HashSet<String>, StoreError> {
    let db = history.db()?;
    let pending_cutoff = now_ms.saturating_sub(PENDING_GRACE_MS);
    let refs = db
        .prepare_cached(
            "SELECT m.ref
             FROM session_metrics m
             LEFT JOIN journal j ON m.kind='helper' AND j.id = CAST(m.ref AS INTEGER)
             WHERE m.kind='helper' AND m.ended_ms IS NULL
               AND (j.id IS NULL
                    OR j.address IS NOT NULL
                    OR j.state IN ('sent','unconfirmed','not_sent','start_not_observed')
                    OR m.started_ms <= ?1)",
        )?
        .query_map([pending_cutoff], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(refs)
}

struct OpenMetric {
    kind: String,
    reference: String,
    started_ms: i64,
    journal_id: Option<i64>,
    journal_core: Option<String>,
    launch_key: Option<String>,
    address: Option<String>,
    created_ms: Option<i64>,
    state: Option<String>,
    at_ms: Option<i64>,
}

/// Reconciles `session_metrics` rows with `ended_ms IS NULL` whose underlying terminal/launch is
/// no longer alive (missing/dead in Core, from a previous Core session, failed to start, or
/// orphaned), populating `ended_ms` from last known activity or `now_ms`.
pub(crate) fn reconcile_stale_rows(
    history: &History,
    core_id: Option<&str>,
    agents: Option<&[Terminal]>,
    drafts: Option<&crate::live_reply::Drafts>,
    now_ms: i64,
) -> Result<usize, StoreError> {
    reconcile_stale_rows_with_candidates(history, core_id, agents, drafts, now_ms, None)
}

/// Same as `reconcile_stale_rows`, optionally restricted to helper refs snapshotted before
/// `agents` was fetched from Core so newly-launched helpers cannot be closed against a stale list.
pub(crate) fn reconcile_stale_rows_with_candidates(
    history: &History,
    core_id: Option<&str>,
    agents: Option<&[Terminal]>,
    drafts: Option<&crate::live_reply::Drafts>,
    now_ms: i64,
    allowed_helpers: Option<&HashSet<String>>,
) -> Result<usize, StoreError> {
    let live: HashSet<&str> = agents
        .into_iter()
        .flatten()
        .filter(|agent| agent.require_live().is_ok())
        .filter_map(Terminal::launch_key)
        .collect();
    let db = history.db()?;
    let open: Vec<OpenMetric> = db
        .prepare_cached(
            "SELECT m.kind, m.ref, m.started_ms,
                    j.id, j.core_id, j.launch_key, j.address, j.created_ms, j.state, j.at_ms
             FROM session_metrics m
             LEFT JOIN journal j ON m.kind='helper' AND j.id = CAST(m.ref AS INTEGER)
             WHERE m.ended_ms IS NULL",
        )?
        .query_map([], |row| {
            Ok(OpenMetric {
                kind: row.get(0)?,
                reference: row.get(1)?,
                started_ms: row.get(2)?,
                journal_id: row.get(3)?,
                journal_core: row.get(4)?,
                launch_key: row.get(5)?,
                address: row.get(6)?,
                created_ms: row.get(7)?,
                state: row.get(8)?,
                at_ms: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut reconciled = 0usize;
    for row in open {
        if row.kind == "helper" {
            if allowed_helpers.is_some_and(|allowed| !allowed.contains(&row.reference)) {
                continue;
            }
            let is_live = agents.is_some()
                && row.launch_key.as_deref().is_some_and(|k| live.contains(k));
            let stale = if is_live {
                false
            } else if row.journal_id.is_none()
                || (matches!(row.state.as_deref(), Some("not_sent" | "start_not_observed"))
                    && (row.address.is_none() || agents.is_some()))
                || core_id.is_some_and(|cid| row.journal_core.as_deref() != Some(cid))
            {
                true
            } else if agents.is_some() {
                if row.started_ms > now_ms {
                    false
                } else if row.address.is_some()
                    || matches!(row.state.as_deref(), Some("sent" | "unconfirmed"))
                {
                    true
                } else {
                    now_ms.saturating_sub(row.started_ms) >= PENDING_GRACE_MS
                }
            } else {
                row.state.as_deref() == Some("pending")
                    && now_ms.saturating_sub(row.started_ms) >= PENDING_GRACE_MS
            };
            if !stale {
                continue;
            }
            let last_activity: Option<i64> = match (&row.launch_key, row.journal_id) {
                (Some(key), Some(jid)) => db.query_row(
                    "SELECT max(at_ms) FROM journal
                     WHERE (reply_for=?1 AND kind='reply')
                        OR (?2 IS NOT NULL AND core_id=?3 AND address=?2 AND created_ms=?4 AND id!=?5)",
                    params![key, row.address, row.journal_core, row.created_ms, jid],
                    |r| r.get(0),
                )?,
                _ => None,
            };
            let ended_ms = match last_activity {
                Some(at) => at.max(row.started_ms),
                None if matches!(row.state.as_deref(), Some("not_sent" | "start_not_observed")) => {
                    row.at_ms.unwrap_or(row.started_ms).max(row.started_ms)
                }
                None => now_ms.max(row.started_ms),
            };
            let calls = match (drafts, row.launch_key.as_deref()) {
                (Some(drafts), Some(key)) => drafts.ended_tool_calls(key)?,
                _ => None,
            };
            reconciled += db.execute(
                "UPDATE session_metrics
                 SET ended_ms=?2, tool_calls=coalesce(tool_calls,?3)
                 WHERE kind='helper' AND ref=?1 AND ended_ms IS NULL",
                params![row.reference, ended_ms, calls.map(|n| n as i64)],
            )?;
        } else if row.kind == "job" {
            let ended_ms = match row
                .reference
                .split_once('#')
                .and_then(|(job_id, attempt)| attempt.parse::<i64>().ok().map(|a| (job_id, a)))
            {
                Some((job_id, attempt)) => {
                    let completed: Option<i64> = db
                        .query_row(
                            "SELECT created_ms FROM job_completions WHERE job_id=?1 AND attempt=?2",
                            params![job_id, attempt],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(at) = completed {
                        Some(at.max(row.started_ms))
                    } else {
                        let exists: bool = db.query_row(
                            "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=?1)",
                            [job_id],
                            |r| r.get(0),
                        )?;
                        (!exists).then(|| now_ms.max(row.started_ms))
                    }
                }
                None => Some(now_ms.max(row.started_ms)),
            };
            if let Some(ended_ms) = ended_ms {
                reconciled += db.execute(
                    "UPDATE session_metrics SET ended_ms=?2
                     WHERE kind='job' AND ref=?1 AND ended_ms IS NULL",
                    params![row.reference, ended_ms],
                )?;
            }
        }
    }
    Ok(reconciled)
}

/// Reconciles stale `session_metrics` rows once on workspace startup.
pub(crate) async fn reconcile_startup(w: &Workspace) {
    let now_ms = now();
    let allowed = match stale_helper_candidates(&w.history, now_ms) {
        Ok(candidates) => candidates,
        Err(error) => {
            eprintln!("Could not snapshot stale session_metrics candidates on startup: {error:?}");
            HashSet::new()
        }
    };
    let (hello, agents) = tokio::join!(w.core.identify(), w.listed_agents());
    let (core_id, agents) = match (&hello, &agents) {
        // A session that the holder did not list can still run, so nothing is judged by its absence then.
        (Ok(hello), Ok((agents, true))) => (Some(hello.core.id.as_str()), Some(agents.as_slice())),
        _ => (None, None),
    };
    if let Err(error) = reconcile_stale_rows_with_candidates(
        &w.history,
        core_id,
        agents,
        Some(&w.drafts),
        now_ms,
        Some(&allowed),
    ) {
        eprintln!("Could not reconcile stale session_metrics on startup: {error:?}");
    }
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
    let turn_outcomes = count_outcomes(&db, &filter, from, to,
        "SELECT work_outcome,count(*) FROM journal
         WHERE work_outcome IS NOT NULL AND at_ms>=?2 AND at_ms<?3
           AND (?1 IS NULL OR work_outcome_bot=?1) GROUP BY work_outcome").map_err(StoreError::from)?;
    let work_outcomes = count_outcomes(&db, &filter, from, to,
        "SELECT work_outcome,count(*) FROM bot_work
         WHERE work_outcome IS NOT NULL AND work_outcome_at_ms>=?2 AND work_outcome_at_ms<?3
           AND (?1 IS NULL OR started_by=?1) GROUP BY work_outcome").map_err(StoreError::from)?;
    Ok(Json(json!({
        "sessions": sessions, "truncated": truncated,
        "turn_outcomes": turn_outcomes, "work_outcomes": work_outcomes,
    })))
}

fn count_outcomes(
    db: &rusqlite::Connection, filter: &Filter, from: i64, to: i64, sql: &str,
) -> rusqlite::Result<std::collections::BTreeMap<String, i64>> {
    use crate::bots::rules::WorkOutcome::*;
    let mut outcomes = std::collections::BTreeMap::new();
    for outcome in [CompletedVerified, BlockedAccess, BlockedPolicy, EscalatedHuman, RescuedCompleted] {
        outcomes.insert(outcome.name().to_owned(), 0_i64);
    }
    let mut statement = db.prepare_cached(sql)?;
    let counts = statement.query_map(params![filter.bot, from, to], |row| Ok((row.get(0)?, row.get(1)?)))?;
    for count in counts {
        let (name, count) = count?;
        outcomes.insert(name, count);
    }
    Ok(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_terminal(address: &str, key: &str, created_ms: u64) -> Terminal {
        serde_json::from_value(json!({
            "address": address,
            "state": "live",
            "created_ms": created_ms,
            "labels": {
                "swarmhub.launch": key,
            }
        }))
        .unwrap()
    }

    #[test]
    fn reconcile_closes_orphaned_and_dead_helpers_while_keeping_live_rows_open() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let now_ms = 10_000_000;
        let recent_ms = now_ms - 60_000;
        let stale_ms = now_ms - PENDING_GRACE_MS - 1_000;

        history
            .db()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                   (1,'parent-key','core-2','t1',1,'parent','task','sent','work',1000),
                   (2,'live-key','core-2','t2',2,'helper','task','sent','still running',{recent_ms}),
                   (3,'dead-replied-key','core-2','t3',3,'helper','task','sent','finished earlier',2000),
                   (4,'old-core-key','core-1','t4',4,'helper','task','sent','previous core',3000),
                   (5,'failed-key','core-2',NULL,NULL,'helper','task','start_not_observed','never started',4000),
                   (6,'fresh-pending-key','core-2',NULL,NULL,'helper','task','pending','just admitted',{recent_ms}),
                   (7,'stuck-pending-key','core-2',NULL,NULL,'helper','task','pending','crashed mid-launch',{stale_ms});
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                   (2,'parent-key','live-h','easy','code','default'),
                   (3,'parent-key','dead-h','easy','code','default'),
                   (4,'parent-key','old-core-h','easy','code','default'),
                   (5,'parent-key','failed-h','easy','code','default'),
                   (6,'parent-key','fresh-pending-h','easy','code','default'),
                   (7,'parent-key','stuck-pending-h','easy','code','default');
                 INSERT INTO journal(core_id,reply_for,agent,kind,state,text,at_ms)
                   VALUES('core-2','dead-replied-key','helper','reply','received','DONE',2500);
                 INSERT INTO session_metrics(kind,ref,bot,name,started_ms)
                   VALUES('helper','999','owner','orphan-h',1500);"
            ))
            .unwrap();

        let agents = [live_terminal("t2", "live-key", 2)];
        let count = reconcile_stale_rows(
            &history,
            Some("core-2"),
            Some(agents.as_slice()),
            None,
            now_ms,
        )
        .unwrap();
        assert_eq!(count, 5);

        let ended_of = |reference: &str| -> Option<i64> {
            history
                .db()
                .unwrap()
                .query_row(
                    "SELECT ended_ms FROM session_metrics WHERE kind='helper' AND ref=?1",
                    [reference],
                    |row| row.get(0),
                )
                .unwrap()
        };

        // Live helper and freshly-pending helper remain open.
        assert_eq!(ended_of("2"), None);
        assert_eq!(ended_of("6"), None);
        // Dead helper with reply uses its last known activity timestamp.
        assert_eq!(ended_of("3"), Some(2500));
        // Previous-core helper, stuck pending launch, and orphan row use now_ms.
        assert_eq!(ended_of("4"), Some(now_ms));
        assert_eq!(ended_of("7"), Some(now_ms));
        assert_eq!(ended_of("999"), Some(now_ms));
        // Failed launch (start_not_observed) uses its launch timestamp.
        assert_eq!(ended_of("5"), Some(4000));

        // Second pass is a no-op.
        assert_eq!(
            reconcile_stale_rows(
                &history,
                Some("core-2"),
                Some(agents.as_slice()),
                None,
                now_ms,
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn reconcile_preserves_live_not_sent_and_post_snapshot_helpers() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let now_ms = 10_000_000;

        history
            .db()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                   (1,'parent-key','core-2','t1',1,'parent','task','sent','work',1000),
                   (2,'live-not-sent-key','core-2','t2',2,'helper','task','not_sent','auth prompt',{now_ms}),
                   (3,'pending-at-snap-key','core-2',NULL,NULL,'helper','task','pending','launching',{now_ms});
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                   (2,'parent-key','review-21','easy','swarmhub-antigravity','default'),
                   (3,'parent-key','impl-ios-fast-load','hard','swarmhub-antigravity','default');"
            ))
            .unwrap();

        // Snapshot candidates BEFORE Core's terminal list is queried.
        let allowed = stale_helper_candidates(&history, now_ms).unwrap();
        let open_candidates = open_helper_candidates(&history, "core-2").unwrap();
        assert!(allowed.contains("2"));
        assert!(!allowed.contains("3"), "freshly pending launch must not be in stale pre-snapshot");
        assert_eq!(open_candidates.len(), 1);
        assert_eq!(open_candidates[0].0, "2");

        // Simulate helpers #3 transitioning pending->sent and #4 launching completely AFTER the snapshot.
        history
            .db()
            .unwrap()
            .execute_batch(&format!(
                "UPDATE journal SET state='sent',address='t3',created_ms=3 WHERE id=3;
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
                   VALUES(4,'brand-new-key','core-2','t4',4,'helper','task','sent','ship-08221',{});
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                   VALUES(4,'parent-key','ship-08221','hard','swarmhub-antigravity','default');",
                now_ms + 500
            ))
            .unwrap();

        // Core snapshot only knows about t2 (live, despite initial not_sent) because t3/t4 launched after.
        let agents = [live_terminal("t2", "live-not-sent-key", 2)];
        let drafts = crate::live_reply::Drafts::default();
        close_ended_helpers(&history, &agents, &drafts, open_candidates).unwrap();
        let count = reconcile_stale_rows_with_candidates(
            &history,
            Some("core-2"),
            Some(agents.as_slice()),
            None,
            now_ms,
            Some(&allowed),
        )
        .unwrap();
        assert_eq!(count, 0, "live not_sent helper and post-snapshot helpers must remain open");

        let ended_of = |reference: &str| -> Option<i64> {
            history
                .db()
                .unwrap()
                .query_row(
                    "SELECT ended_ms FROM session_metrics WHERE kind='helper' AND ref=?1",
                    [reference],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(ended_of("2"), None);
        assert_eq!(ended_of("3"), None);
        assert_eq!(ended_of("4"), None);
    }

    #[test]
    fn reconcile_fail_closed_with_empty_allowed_set_skips_helpers() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let now_ms = 10_000_000;

        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                   (1,'parent-key','core-2','t1',1,'parent','task','sent','work',1000),
                   (2,'dead-key','core-2','t2',2,'helper','task','sent','dead helper',2000),
                   (3,'failed-key','core-2',NULL,NULL,'helper','task','start_not_observed','never started',3000);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                   (2,'parent-key','dead-h','easy','code','default'),
                   (3,'parent-key','failed-h','easy','code','default');
                 INSERT INTO session_metrics(kind,ref,bot,name,started_ms)
                   VALUES('helper','999','owner','orphan-h',1500);",
            )
            .unwrap();

        // Fail-closed: an empty allowed set (used when stale_helper_candidates errors) must close 0 helpers.
        let empty = HashSet::new();
        let count = reconcile_stale_rows_with_candidates(
            &history,
            Some("core-2"),
            Some(&[]),
            None,
            now_ms,
            Some(&empty),
        )
        .unwrap();
        assert_eq!(count, 0, "empty allowed set must fail closed and leave helper metrics open");

        let ended_of = |reference: &str| -> Option<i64> {
            history
                .db()
                .unwrap()
                .query_row(
                    "SELECT ended_ms FROM session_metrics WHERE kind='helper' AND ref=?1",
                    [reference],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(ended_of("2"), None);
        assert_eq!(ended_of("3"), None);
        assert_eq!(ended_of("999"), None);

        // Once the snapshot succeeds, those genuinely stale rows are reconciled.
        let allowed = stale_helper_candidates(&history, now_ms).unwrap();
        let count = reconcile_stale_rows_with_candidates(
            &history,
            Some("core-2"),
            Some(&[]),
            None,
            now_ms,
            Some(&allowed),
        )
        .unwrap();
        assert_eq!(count, 3);
        assert!(ended_of("2").is_some());
        assert_eq!(ended_of("3"), Some(3000));
        assert_eq!(ended_of("999"), Some(now_ms));
    }

    #[test]
    fn reconcile_when_agents_none_preserves_not_sent_and_start_not_observed_with_address() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let now_ms = 10_000_000;

        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES('owner','Parent','parent',1,1);
                 INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                   (1,'parent-key','core-2','t1',1,'parent','task','sent','work',1000),
                   (2,'not-sent-addr-key','core-2','t2',2,'helper','task','not_sent','auth prompt',2000),
                   (3,'unobserved-addr-key','core-2','t3',3,'helper','task','start_not_observed','slow start',3000),
                   (4,'not-sent-no-addr-key','core-2',NULL,NULL,'helper','task','not_sent','no terminal',4000),
                   (5,'unobserved-no-addr-key','core-2',NULL,NULL,'helper','task','start_not_observed','no terminal',5000);
                 INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                   (2,'parent-key','not-sent-addr-h','easy','code','default'),
                   (3,'parent-key','unobserved-addr-h','easy','code','default'),
                   (4,'parent-key','not-sent-no-addr-h','easy','code','default'),
                   (5,'parent-key','unobserved-no-addr-h','easy','code','default');",
            )
            .unwrap();

        let allowed = stale_helper_candidates(&history, now_ms).unwrap();

        // Core unreachable (`agents: None`): rows with a Core address must stay open because
        // we cannot confirm whether those terminals are still live; address-less failures still close.
        let count = reconcile_stale_rows_with_candidates(
            &history,
            None,
            None,
            None,
            now_ms,
            Some(&allowed),
        )
        .unwrap();
        assert_eq!(count, 2);

        let ended_of = |reference: &str| -> Option<i64> {
            history
                .db()
                .unwrap()
                .query_row(
                    "SELECT ended_ms FROM session_metrics WHERE kind='helper' AND ref=?1",
                    [reference],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(ended_of("2"), None, "not_sent with address must stay open when Core is unreachable");
        assert_eq!(ended_of("3"), None, "start_not_observed with address must stay open when Core is unreachable");
        assert_eq!(ended_of("4"), Some(4000));
        assert_eq!(ended_of("5"), Some(5000));

        // Once Core is reachable and confirms neither terminal is live, both close.
        let count = reconcile_stale_rows_with_candidates(
            &history,
            Some("core-2"),
            Some(&[]),
            None,
            now_ms,
            Some(&allowed),
        )
        .unwrap();
        assert_eq!(count, 2);
        assert_eq!(ended_of("2"), Some(2000));
        assert_eq!(ended_of("3"), Some(3000));
    }
}
