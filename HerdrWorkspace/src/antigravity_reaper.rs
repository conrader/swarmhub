//! Periodic reaper for idle Antigravity (`agy`) bot terminals on memory-constrained hosts.
//!
//! When live non-helper Antigravity bot terminals exceed `SWARMHUB_AGY_MAX_IDLE_COUNT` (default 12),
//! the oldest idle terminals inactive for at least `SWARMHUB_AGY_IDLE_REAP_SECS` (default 2700s = 45m)
//! are stopped cleanly by the backend that runs them (Core or the holder) while preserving conversation resume state and open hand-offs.

use crate::{
    Workspace,
    bots::{self, Bot, Who},
    core::Terminal,
    history::now,
};
use rusqlite::{Connection, params};
use std::collections::HashSet;

pub(crate) const MAX_IDLE_COUNT_ENV: &str = "SWARMHUB_AGY_MAX_IDLE_COUNT";
pub(crate) const IDLE_REAP_SECS_ENV: &str = "SWARMHUB_AGY_IDLE_REAP_SECS";
pub(crate) const DEFAULT_MAX_IDLE_COUNT: usize = 12;
pub(crate) const DEFAULT_IDLE_REAP_SECS: u64 = 2_700;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) max_idle_count: usize,
    pub(crate) idle_reap_ms: i64,
}

impl Config {
    pub(crate) fn from_env() -> Self {
        let max_idle_count = std::env::var(MAX_IDLE_COUNT_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_IDLE_COUNT);
        let idle_reap_secs = std::env::var(IDLE_REAP_SECS_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_IDLE_REAP_SECS);
        Self {
            max_idle_count,
            idle_reap_ms: i64::try_from(idle_reap_secs.saturating_mul(1_000)).unwrap_or(i64::MAX),
        }
    }
}

pub(crate) struct Candidate {
    pub(crate) index: usize,
    pub(crate) launch_key: String,
    pub(crate) bot: Bot,
    pub(crate) last_active_ms: i64,
}

fn is_idle_status(agent: &Terminal) -> bool {
    agent
        .status
        .as_ref()
        .is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
}

fn is_antigravity_terminal(db: &Connection, agent: &Terminal, key: &str) -> rusqlite::Result<bool> {
    if agent.status.as_ref().is_some_and(|s| s.app == "antigravity") {
        return Ok(true);
    }
    if agent
        .template
        .as_deref()
        .is_some_and(|t| t.to_ascii_lowercase().contains("antigravity"))
    {
        return Ok(true);
    }
    db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM journal
             WHERE launch_key=?1
               AND (lower(coalesce(launch_template,'')) LIKE '%antigravity%'
                 OR lower(coalesce(launch_runtime,'')) LIKE '%antigravity%')
         )",
        [key],
        |row| row.get(0),
    )
}

fn has_active_work(
    db: &Connection,
    core_id: &str,
    agent: &Terminal,
    key: &str,
    bot_id: &str,
    live_keys: &HashSet<&str>,
) -> rusqlite::Result<bool> {
    let busy_db: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?1 AND state IN ('pending','typing'))
             OR EXISTS(SELECT 1 FROM journal WHERE core_id=?2 AND address=?3 AND created_ms=?4
                       AND kind='task' AND state IN ('pending','unconfirmed'))
             OR EXISTS(SELECT 1 FROM helper_followups WHERE bot=?1 AND outbox IS NULL AND cancelled=0)
             OR EXISTS(SELECT 1 FROM helpers h JOIN journal j ON j.id=h.launch
                       WHERE h.parent_key=?5 AND j.state='pending')
             OR EXISTS(SELECT 1 FROM native_children n JOIN journal j ON j.id=n.launch
                       WHERE j.launch_key=?5
                         AND json_extract(n.summary,'$.state') IN ('working','running','blocked','starting'))",
        params![bot_id, core_id, agent.address, agent.created_ms, key],
        |row| row.get(0),
    )?;
    if busy_db {
        return Ok(true);
    }
    let mut stmt = db.prepare_cached(
        "SELECT j.launch_key
         FROM helpers h
         JOIN journal j ON j.id=h.launch
         WHERE h.parent_key=?1 AND j.core_id=?2",
    )?;
    let helper_keys = stmt
        .query_map(params![key, core_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(helper_keys.iter().any(|hk| live_keys.contains(hk.as_str())))
}

fn last_active_ms(
    db: &Connection,
    core_id: &str,
    agent: &Terminal,
    key: &str,
) -> rusqlite::Result<i64> {
    let journal_ms: i64 = db.query_row(
        "SELECT coalesce(max(at_ms), 0)
         FROM journal
         WHERE reply_for=?1
            OR (core_id=?2 AND address=?3 AND created_ms=?4)",
        params![key, core_id, agent.address, agent.created_ms],
        |row| row.get(0),
    )?;
    let status_ms = agent.status_ms.unwrap_or(0);
    let created_ms = i64::try_from(agent.created_ms).unwrap_or(0);
    Ok(status_ms.max(journal_ms).max(created_ms))
}

/// Selects the oldest eligible idle non-helper Antigravity bot terminals to reap when live
/// Antigravity bot count exceeds `config.max_idle_count`.
pub(crate) fn select_candidates<F>(
    db: &Connection,
    core_id: &str,
    agents: &[Terminal],
    config: Config,
    now_ms: i64,
    has_pending_approval: F,
) -> rusqlite::Result<Vec<Candidate>>
where
    F: Fn(&str) -> bool,
{
    if config.idle_reap_ms <= 0 {
        return Ok(Vec::new());
    }
    let live_keys: HashSet<&str> = agents
        .iter()
        .filter(|agent| agent.require_live().is_ok())
        .filter_map(Terminal::launch_key)
        .collect();

    let mut live_agy_bot_count = 0usize;
    let mut candidates = Vec::new();

    for (index, agent) in agents.iter().enumerate() {
        if agent.require_live().is_err() {
            continue;
        }
        let Some(key) = agent.launch_key() else {
            continue;
        };
        let on_core: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM journal WHERE launch_key=?1 AND core_id=?2)",
            params![key, core_id],
            |row| row.get(0),
        )?;
        if !on_core || !is_antigravity_terminal(db, agent, key)? {
            continue;
        }
        let Who::Bot(bot) = bots::of_launch(db, key)? else {
            continue;
        };
        live_agy_bot_count += 1;

        if !is_idle_status(agent) || has_pending_approval(key) {
            continue;
        }
        if has_active_work(db, core_id, agent, key, &bot.id, &live_keys)? {
            continue;
        }
        let active_ms = last_active_ms(db, core_id, agent, key)?;
        if active_ms <= 0 || now_ms.saturating_sub(active_ms) < config.idle_reap_ms {
            continue;
        }
        candidates.push(Candidate {
            index,
            launch_key: key.to_owned(),
            bot: *bot,
            last_active_ms: active_ms,
        });
    }

    let excess = live_agy_bot_count.saturating_sub(config.max_idle_count);
    if excess == 0 {
        return Ok(Vec::new());
    }
    candidates.sort_by(|a, b| {
        a.last_active_ms
            .cmp(&b.last_active_ms)
            .then_with(|| agents[a.index].created_ms.cmp(&agents[b.index].created_ms))
            .then_with(|| agents[a.index].address.cmp(&agents[b.index].address))
    });
    candidates.truncate(excess);
    Ok(candidates)
}

/// Stops excess idle Antigravity bot terminals cleanly, preserving resume state and open hand-offs.
pub(crate) async fn reap_idle(w: &Workspace, core_id: &str, agents: &[Terminal]) {
    reap(w, core_id, agents, Config::from_env()).await;
}

pub(crate) async fn reap(w: &Workspace, core_id: &str, agents: &[Terminal], config: Config) {
    let candidates = match w.history.db() {
        Ok(db) => match select_candidates(
            &db,
            core_id,
            agents,
            config,
            now(),
            |key| w.approvals.waits_on(key).unwrap_or(true),
        ) {
            Ok(candidates) => candidates,
            Err(error) => {
                eprintln!("Could not scan idle Antigravity terminals: {error:?}");
                return;
            }
        },
        Err(_) => return,
    };
    if candidates.is_empty() {
        return;
    }
    let live_keys: HashSet<&str> = agents
        .iter()
        .filter(|agent| agent.require_live().is_ok())
        .filter_map(Terminal::launch_key)
        .collect();
    for candidate in candidates {
        let agent = &agents[candidate.index];
        let Ok(_turn) =
            crate::terminal_gate(w, &agent.address, agent.created_ms, crate::TerminalAccess::Task)
                .try_write_owned()
        else {
            continue;
        };
        let Ok(_interactive) = crate::terminal_gate(
            w,
            &agent.address,
            agent.created_ms,
            crate::TerminalAccess::Interactive,
        )
        .try_write_owned()
        else {
            continue;
        };
        let Ok(current) = w.refresh_agent(agent).await else {
            continue;
        };
        // The holder reports no status. The structured transport of its session has it.
        let current = crate::dispatch::structured::reconcile_terminal(&w.history, current);
        if current.require_live().is_err()
            || current.launch_key() != Some(candidate.launch_key.as_str())
            || current.turn() != agent.turn()
            || !is_idle_status(&current)
            || w.approvals.waits_on(&candidate.launch_key).unwrap_or(true)
        {
            continue;
        }
        let still_free = w
            .history
            .db()
            .ok()
            .and_then(|db| {
                let key = &candidate.launch_key;
                let busy = has_active_work(&db, core_id, &current, key, &candidate.bot.id, &live_keys).ok()?;
                // The holder counts no turns, so `turn()` above does not show one that ran in the meantime.
                let since = current.is_holder()
                    && last_active_ms(&db, core_id, &current, key).ok()? > candidate.last_active_ms;
                Some(busy || since)
            })
            .is_some_and(|busy| !busy);
        if !still_free {
            continue;
        }
        if w.end_agent(&current).await.is_ok() {
            bots::desk::replaced_session(w, &candidate.bot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;
    use serde_json::json;

    const MIN_MS: i64 = 60_000;

    fn make_terminal(
        address: &str,
        key: &str,
        template: &str,
        app: &str,
        status_state: &str,
        created_ms: u64,
        status_ms: i64,
    ) -> Terminal {
        serde_json::from_value(json!({
            "address": address,
            "state": "live",
            "template": template,
            "created_ms": created_ms,
            "status_ms": status_ms,
            "status": {
                "state": status_state,
                "app": app,
            },
            "labels": {
                "swarmhub.launch": key,
            }
        }))
        .unwrap()
    }

    fn insert_bot_launch(
        db: &Connection,
        bot_id: &str,
        agent_name: &str,
        launch_id: i64,
        key: &str,
        address: &str,
        created_ms: i64,
        template: &str,
        at_ms: i64,
    ) {
        db.execute(
            "INSERT INTO bots(id,name,agent_name,created_ms,updated_ms) VALUES(?1,?2,?3,1,1)",
            params![bot_id, agent_name, agent_name],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,launch_template)
             VALUES(?1,?2,'core',?3,?4,?5,'task','sent','hello',?6,?7)",
            params![launch_id, key, address, created_ms, agent_name, at_ms, template],
        )
        .unwrap();
    }

    #[test]
    fn reaper_respects_threshold_and_reaps_oldest_idle_first() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let now_ms = 1_000 * MIN_MS;

        insert_bot_launch(&db, "b1", "bot1", 1, "k1", "t1", 10, "swarmhub-antigravity", now_ms - 90 * MIN_MS);
        insert_bot_launch(&db, "b2", "bot2", 2, "k2", "t2", 20, "swarmhub-antigravity", now_ms - 70 * MIN_MS);
        insert_bot_launch(&db, "b3", "bot3", 3, "k3", "t3", 30, "swarmhub-antigravity", now_ms - 50 * MIN_MS);
        insert_bot_launch(&db, "b4", "bot4", 4, "k4", "t4", 40, "swarmhub-antigravity", now_ms - 10 * MIN_MS);

        let agents = vec![
            make_terminal("t1", "k1", "swarmhub-antigravity", "antigravity", "idle", 10, now_ms - 90 * MIN_MS),
            make_terminal("t2", "k2", "swarmhub-antigravity", "antigravity", "done", 20, now_ms - 70 * MIN_MS),
            make_terminal("t3", "k3", "swarmhub-antigravity", "antigravity", "idle", 30, now_ms - 50 * MIN_MS),
            make_terminal("t4", "k4", "swarmhub-antigravity", "antigravity", "idle", 40, now_ms - 10 * MIN_MS),
        ];

        // At threshold (4 <= 4): reap nothing.
        let none = select_candidates(
            &db,
            "core",
            &agents,
            Config { max_idle_count: 4, idle_reap_ms: 45 * MIN_MS },
            now_ms,
            |_| false,
        )
        .unwrap();
        assert!(none.is_empty());

        // Over threshold by 2 (4 > 2): reap the 2 oldest idle terminals (k1 then k2).
        let picked = select_candidates(
            &db,
            "core",
            &agents,
            Config { max_idle_count: 2, idle_reap_ms: 45 * MIN_MS },
            now_ms,
            |_| false,
        )
        .unwrap();
        let keys: Vec<&str> = picked.iter().map(|c| c.launch_key.as_str()).collect();
        assert_eq!(keys, vec!["k1", "k2"]);
    }

    #[test]
    fn reaper_respects_idle_age_gating() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let now_ms = 1_000 * MIN_MS;

        insert_bot_launch(&db, "b1", "bot1", 1, "k1", "t1", 10, "swarmhub-antigravity", now_ms - 30 * MIN_MS);
        insert_bot_launch(&db, "b2", "bot2", 2, "k2", "t2", 20, "swarmhub-antigravity", now_ms - 20 * MIN_MS);
        insert_bot_launch(&db, "b3", "bot3", 3, "k3", "t3", 30, "swarmhub-antigravity", now_ms - 10 * MIN_MS);

        let agents = vec![
            make_terminal("t1", "k1", "swarmhub-antigravity", "antigravity", "idle", 10, now_ms - 30 * MIN_MS),
            make_terminal("t2", "k2", "swarmhub-antigravity", "antigravity", "idle", 20, now_ms - 20 * MIN_MS),
            make_terminal("t3", "k3", "swarmhub-antigravity", "antigravity", "idle", 30, now_ms - 10 * MIN_MS),
        ];

        let picked = select_candidates(
            &db,
            "core",
            &agents,
            Config { max_idle_count: 1, idle_reap_ms: 45 * MIN_MS },
            now_ms,
            |_| false,
        )
        .unwrap();
        assert!(picked.is_empty());
    }

    #[test]
    fn reaper_protects_working_approvals_pending_work_and_active_helpers() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let db = history.db().unwrap();
        let now_ms = 1_000 * MIN_MS;
        let old = now_ms - 90 * MIN_MS;

        // 1: working, 2: pending approval, 3: pending outbox, 4: pending person task,
        // 5: active live child helper, 6: non-antigravity bot, 7: eligible idle antigravity bot.
        insert_bot_launch(&db, "b1", "bot1", 1, "k1", "t1", 1, "swarmhub-antigravity", old);
        insert_bot_launch(&db, "b2", "bot2", 2, "k2", "t2", 2, "swarmhub-antigravity", old);
        insert_bot_launch(&db, "b3", "bot3", 3, "k3", "t3", 3, "swarmhub-antigravity", old);
        insert_bot_launch(&db, "b4", "bot4", 4, "k4", "t4", 4, "swarmhub-antigravity", old);
        insert_bot_launch(&db, "b5", "bot5", 5, "k5", "t5", 5, "swarmhub-antigravity", old);
        insert_bot_launch(&db, "b6", "bot6", 6, "k6", "t6", 6, "swarmhub-codex", old);
        insert_bot_launch(&db, "b7", "bot7", 7, "k7", "t7", 7, "swarmhub-antigravity", old);

        // Pending outbox for b3.
        db.execute(
            "INSERT INTO bot_outbox(bot,text,cause,created_ms,give_up_ms,state)
             VALUES('b3','wake up','note',?1,?2,'pending')",
            params![old, now_ms + 60_000],
        )
        .unwrap();
        // Pending person task on t4.
        db.execute(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES('core','t4',4,'bot4','task','pending','do work',?1)",
            [old],
        )
        .unwrap();
        // Live child helper of b5 (k5).
        db.execute(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,launch_template)
             VALUES(9,'helper-k5','core','t8',8,'helper','task','sent','subtask',?1,'swarmhub-antigravity')",
            [old],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
             VALUES(9,'k5','sub','easy','swarmhub-antigravity','default')",
            [],
        )
        .unwrap();

        let agents = vec![
            make_terminal("t1", "k1", "swarmhub-antigravity", "antigravity", "working", 1, old),
            make_terminal("t2", "k2", "swarmhub-antigravity", "antigravity", "idle", 2, old),
            make_terminal("t3", "k3", "swarmhub-antigravity", "antigravity", "idle", 3, old),
            make_terminal("t4", "k4", "swarmhub-antigravity", "antigravity", "idle", 4, old),
            make_terminal("t5", "k5", "swarmhub-antigravity", "antigravity", "idle", 5, old),
            make_terminal("t6", "k6", "swarmhub-codex", "codex", "idle", 6, old),
            make_terminal("t7", "k7", "swarmhub-antigravity", "antigravity", "idle", 7, old),
            make_terminal("t8", "helper-k5", "swarmhub-antigravity", "antigravity", "idle", 8, old),
        ];

        let picked = select_candidates(
            &db,
            "core",
            &agents,
            Config { max_idle_count: 1, idle_reap_ms: 45 * MIN_MS },
            now_ms,
            |key| key == "k2",
        )
        .unwrap();
        let keys: Vec<&str> = picked.iter().map(|c| c.launch_key.as_str()).collect();
        assert_eq!(keys, vec!["k7"]);
    }
}
