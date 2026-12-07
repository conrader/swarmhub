//! Harness-level main-turn auto-steer watchdog.
//!
//! Tracks active main-bot working turns and emits a rate-limited (once per turn) mid-turn steer
//! nudge when:
//! 1. A main bot runs a background outbox turn for more than 15 seconds while a direct person
//!    message is waiting; or
//! 2. A main bot runs heavy inline tools for more than 45 seconds with 0 active helpers.

#![allow(dead_code)]

use crate::{Workspace, core::Terminal, live_reply::Drafts};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};

/// Inline tool turn age threshold (45 seconds) before nudging a main bot with 0 active helpers.
pub(crate) const HEAVY_INLINE_MS: i64 = 45_000;
/// Background outbox turn age threshold (15 seconds) when a direct person message is waiting.
pub(crate) const BACKGROUND_PERSON_WAITING_MS: i64 = 15_000;

pub(crate) const HEAVY_INLINE_NUDGE: &str = "[From SwarmHub] Your main session has been running inline tools for over 45s with no active helper. Offload heavy or multi-step work via `swarmhub-herdr helper start --difficulty easy|medium|hard --worktree --after \"NEXT STEP\" \"TASK\"` (or MCP `helper_start` with `after`), then finish this turn so main chat stays responsive.";

pub(crate) const PERSON_WAITING_NUDGE: &str = "[From SwarmHub] A message from the person is waiting while this background turn runs (>15s). Offload remaining work via `helper start --after \"NEXT STEP\"` (or save state) and finish this turn promptly so the person gets an answer.";

/// Whether a sidebar tool label from `tool_activity::HelperActivity` represents inline work
/// (shell commands, file edits, reads, searches, generic tool calls) rather than subagent delegation.
pub(crate) fn is_heavy_inline_tool(label: &str) -> bool {
    label == "Shell command"
        || label == "Edit"
        || label.starts_with("Edit · ")
        || label == "Edit files"
        || label == "Search"
        || label == "Read"
        || label.starts_with("Read · ")
        || label == "Tool call"
}

/// Snapshot of one main bot's current turn at a watchdog tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub bot_id: String,
    pub launch_key: String,
    /// Stable identifier for the current turn (for example, the latest journal task ID).
    pub turn_id: i64,
    /// Epoch milliseconds when this turn began (if `<= 0`, falls back to the tick's `now_ms`).
    pub started_ms: i64,
    /// Whether the bot's terminal is currently in a working state.
    pub working: bool,
    /// Whether this turn is a background outbox delivery (check-in, trigger, mission, outcome, peer message).
    pub background_outbox: bool,
    /// Whether a direct message from the person is waiting to be delivered to this bot.
    pub person_waiting: bool,
    /// Number of active (live or pending) helpers owned by this launch.
    pub active_helpers: usize,
}

/// Why the watchdog decided to steer a main bot's active turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NudgeReason {
    HeavyInlineTools,
    BackgroundPersonWaiting,
}

/// A rate-limited mid-turn steer emitted by `TurnGuard::tick`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Steer {
    pub bot_id: String,
    pub launch_key: String,
    pub turn_id: i64,
    pub reason: NudgeReason,
    pub message: &'static str,
}

#[derive(Clone, Debug)]
struct ActiveTurn {
    launch_key: String,
    turn_id: i64,
    first_seen_ms: i64,
    nudged: bool,
}

/// Tracks active main-bot working turns and ensures at most one auto-steer nudge per turn.
#[derive(Default, Debug)]
pub(crate) struct TurnGuard {
    turns: HashMap<String, ActiveTurn>,
}

impl TurnGuard {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Evaluates active main-bot turns against `drafts.helper_activity` and turn age, returning
    /// any newly triggered steers (at most once per turn).
    pub(crate) fn tick(
        &mut self,
        observations: &[Observation],
        drafts: &Drafts,
        now_ms: i64,
    ) -> Vec<Steer> {
        let seen_bots: HashSet<&str> = observations
            .iter()
            .filter(|obs| obs.working)
            .map(|obs| obs.bot_id.as_str())
            .collect();
        self.turns.retain(|bot_id, _| seen_bots.contains(bot_id.as_str()));

        let mut steers = Vec::new();
        for obs in observations {
            if !obs.working {
                continue;
            }
            let started = if obs.started_ms > 0 {
                obs.started_ms.min(now_ms)
            } else {
                now_ms
            };
            let entry = self
                .turns
                .entry(obs.bot_id.clone())
                .or_insert_with(|| ActiveTurn {
                    launch_key: obs.launch_key.clone(),
                    turn_id: obs.turn_id,
                    first_seen_ms: started,
                    nudged: false,
                });
            if entry.launch_key != obs.launch_key || entry.turn_id != obs.turn_id {
                *entry = ActiveTurn {
                    launch_key: obs.launch_key.clone(),
                    turn_id: obs.turn_id,
                    first_seen_ms: started,
                    nudged: false,
                };
            }
            if entry.nudged {
                continue;
            }
            let age_ms = now_ms.saturating_sub(entry.first_seen_ms);
            if obs.background_outbox
                && obs.person_waiting
                && age_ms >= BACKGROUND_PERSON_WAITING_MS
            {
                entry.nudged = true;
                steers.push(Steer {
                    bot_id: obs.bot_id.clone(),
                    launch_key: obs.launch_key.clone(),
                    turn_id: obs.turn_id,
                    reason: NudgeReason::BackgroundPersonWaiting,
                    message: PERSON_WAITING_NUDGE,
                });
                continue;
            }
            if obs.active_helpers == 0 && age_ms >= HEAVY_INLINE_MS {
                let heavy = drafts
                    .helper_activity(&obs.launch_key, entry.first_seen_ms)
                    .ok()
                    .flatten()
                    .is_some_and(|activity| is_heavy_inline_tool(&activity.label));
                if heavy {
                    entry.nudged = true;
                    steers.push(Steer {
                        bot_id: obs.bot_id.clone(),
                        launch_key: obs.launch_key.clone(),
                        turn_id: obs.turn_id,
                        reason: NudgeReason::HeavyInlineTools,
                        message: HEAVY_INLINE_NUDGE,
                    });
                }
            }
        }
        steers
    }

    #[cfg(test)]
    fn tracked_count(&self) -> usize {
        self.turns.len()
    }
}

fn matches_bot_agent(bot: &super::Bot, agent_name: &str) -> bool {
    agent_name == bot.agent_name
        || (agent_name.contains('-')
            && super::suffix(agent_name) == super::suffix(&bot.agent_name))
}

/// Builds an `Observation` for the workspace's main bot from SQLite state and live Core terminals.
pub(crate) fn observe_main_bot(
    db: &Connection,
    core_id: &str,
    agents: &[Terminal],
    person_waiting_bots: &HashSet<String>,
) -> rusqlite::Result<Option<Observation>> {
    let Some(bot) = super::main_bot(db)? else {
        return Ok(None);
    };
    let live_terminal = agents.iter().find(|agent| {
        agent.state == "live"
            && agent
                .name
                .as_deref()
                .is_some_and(|name| matches_bot_agent(&bot, name))
            && agent.launch_key().is_some()
    });
    let Some(terminal) = live_terminal else {
        return Ok(None);
    };
    let Some(launch_key) = terminal.launch_key() else {
        return Ok(None);
    };
    let working = terminal
        .status
        .as_ref()
        .is_some_and(|status| matches!(status.state.as_str(), "working" | "running"));

    let latest_task: Option<(i64, i64)> = db
        .query_row(
            "SELECT id, at_ms FROM journal
             WHERE kind='task' AND core_id=?1 AND address=?2 AND created_ms=?3 AND state!='not_sent'
             ORDER BY id DESC LIMIT 1",
            params![core_id, terminal.address, terminal.created_ms as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (turn_id, started_ms) = latest_task.unwrap_or((0, 0));

    let background_outbox = if turn_id > 0 {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_outbox WHERE task=?1)",
            [turn_id],
            |row| row.get(0),
        )?
    } else {
        false
    };

    let live_keys: HashSet<&str> = agents
        .iter()
        .filter(|agent| agent.state == "live")
        .filter_map(Terminal::launch_key)
        .collect();
    let mut stmt = db.prepare_cached(
        "SELECT j.launch_key, j.state FROM helpers h JOIN journal j ON j.id=h.launch WHERE h.parent_key=?1",
    )?;
    let helper_rows = stmt.query_map([launch_key], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut active_helpers = 0usize;
    for row in helper_rows {
        let (helper_key, state) = row?;
        if state == "pending" || live_keys.contains(helper_key.as_str()) {
            active_helpers += 1;
        }
    }

    Ok(Some(Observation {
        bot_id: bot.id.clone(),
        launch_key: launch_key.to_owned(),
        turn_id,
        started_ms,
        working,
        background_outbox,
        person_waiting: person_waiting_bots.contains(&bot.id),
        active_helpers,
    }))
}

/// Runs one watchdog tick for the workspace's main bot and sends any triggered mid-turn steer via
/// `core.send_if_working`.
pub(crate) async fn tick_and_steer(
    w: &Workspace,
    guard: &mut TurnGuard,
    core_id: &str,
    agents: &[Terminal],
    person_waiting_bots: &HashSet<String>,
) -> Vec<Steer> {
    let observation = match w
        .history
        .db()
        .ok()
        .and_then(|db| observe_main_bot(&db, core_id, agents, person_waiting_bots).ok())
        .flatten()
    {
        Some(obs) => vec![obs],
        None => Vec::new(),
    };
    let steers = guard.tick(&observation, &w.drafts, crate::history::now());
    for steer in &steers {
        if let Some(terminal) = agents
            .iter()
            .find(|agent| agent.state == "live" && agent.launch_key() == Some(steer.launch_key.as_str()))
        {
            let _ = w.core.send_if_working(terminal, steer.message).await;
        }
    }
    steers
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MAIN_KEY: &str = "00112233445566778899aabbccddeeff";
    const MAIN_KEY_2: &str = "ffeeddccbbaa99887766554433221100";

    fn tool_frame(key: &str, tool: &str, call: &str) -> crate::tool_activity::Frame {
        serde_json::from_value(json!({
            "key": key,
            "activity": {
                "phase": "started",
                "tool": tool,
                "detail": null,
                "call": call,
            }
        }))
        .unwrap()
    }

    fn base_obs(started_ms: i64) -> Observation {
        Observation {
            bot_id: "main-bot".into(),
            launch_key: MAIN_KEY.into(),
            turn_id: 10,
            started_ms,
            working: true,
            background_outbox: false,
            person_waiting: false,
            active_helpers: 0,
        }
    }

    #[test]
    fn heavy_inline_tools_over_45s_with_zero_helpers_nudges_once_per_turn() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();
        drafts.apply_tool(tool_frame(MAIN_KEY, "bash", "c1"));

        // Under 45s: no nudge.
        let early = base_obs(now - 44_999);
        assert!(guard.tick(&[early], &drafts, now).is_empty());

        // Reset guard to test exact 45s boundary.
        let mut guard = TurnGuard::new();
        let overdue = base_obs(now - HEAVY_INLINE_MS);
        let first = guard.tick(&[overdue.clone()], &drafts, now);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].reason, NudgeReason::HeavyInlineTools);
        assert_eq!(first[0].message, HEAVY_INLINE_NUDGE);

        // Rate-limited: subsequent ticks on the same turn emit nothing.
        assert!(guard.tick(&[overdue.clone()], &drafts, now + 10_000).is_empty());
        assert!(guard.tick(&[overdue], &drafts, now + 60_000).is_empty());

        // A new turn_id resets the per-turn rate limit.
        let mut next_turn = base_obs(now - HEAVY_INLINE_MS);
        next_turn.turn_id = 11;
        let second = guard.tick(&[next_turn], &drafts, now);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].turn_id, 11);
    }

    #[test]
    fn active_helpers_or_delegation_tools_suppress_heavy_inline_nudge() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();
        drafts.apply_tool(tool_frame(MAIN_KEY, "edit_file", "c1"));

        // Active helper present: no nudge even well past 45s.
        let mut with_helper = base_obs(now - 90_000);
        with_helper.active_helpers = 1;
        assert!(guard.tick(&[with_helper], &drafts, now).is_empty());

        // No tool activity at all on a different launch key: no nudge.
        let mut quiet = base_obs(now - 90_000);
        quiet.launch_key = MAIN_KEY_2.into();
        assert!(guard.tick(&[quiet.clone()], &drafts, now).is_empty());

        // Native subagent delegation (`Agent task`) is not considered heavy inline work.
        drafts.apply_tool(tool_frame(MAIN_KEY_2, "Agent", "c2"));
        assert!(guard.tick(&[quiet], &drafts, now).is_empty());
    }

    #[test]
    fn background_outbox_turn_over_15s_with_person_waiting_nudges_once() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();

        let mut bg = base_obs(now - 14_000);
        bg.background_outbox = true;
        bg.person_waiting = true;
        // Even with an active helper, a background turn blocking a waiting person is nudged after 15s.
        bg.active_helpers = 1;
        assert!(guard.tick(&[bg.clone()], &drafts, now).is_empty());

        // At 15s elapsed (now + 1_000), nudge fires once.
        let fired = guard.tick(&[bg.clone()], &drafts, now + 1_000);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].reason, NudgeReason::BackgroundPersonWaiting);
        assert_eq!(fired[0].message, PERSON_WAITING_NUDGE);

        // Second tick on same turn is rate-limited.
        assert!(guard.tick(&[bg], &drafts, now + 30_000).is_empty());
    }

    #[test]
    fn person_waiting_nudge_requires_both_background_outbox_and_person_waiting() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();

        let mut direct_turn = base_obs(now - 30_000);
        direct_turn.background_outbox = false;
        direct_turn.person_waiting = true;
        assert!(guard.tick(&[direct_turn], &drafts, now).is_empty());

        let mut bg_no_person = base_obs(now - 30_000);
        bg_no_person.background_outbox = true;
        bg_no_person.person_waiting = false;
        assert!(guard.tick(&[bg_no_person], &drafts, now).is_empty());
    }

    #[test]
    fn leaving_working_state_prunes_tracking_and_reallows_next_turn() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();
        drafts.apply_tool(tool_frame(MAIN_KEY, "exec_command", "c1"));

        let obs = base_obs(now - 60_000);
        assert_eq!(guard.tick(&[obs.clone()], &drafts, now).len(), 1);
        assert_eq!(guard.tracked_count(), 1);

        // Idle tick prunes tracking.
        let mut idle = obs.clone();
        idle.working = false;
        assert!(guard.tick(&[idle], &drafts, now + 1_000).is_empty());
        assert_eq!(guard.tracked_count(), 0);
    }

    #[test]
    fn nudge_messages_are_valid_prompts_and_tool_classifier_covers_sidebar_labels() {
        assert!(crate::core::validate_task(HEAVY_INLINE_NUDGE).is_ok());
        assert!(crate::core::validate_task(PERSON_WAITING_NUDGE).is_ok());
        assert!(crate::person_profile::validate_prompt(HEAVY_INLINE_NUDGE).is_ok());
        assert!(crate::person_profile::validate_prompt(PERSON_WAITING_NUDGE).is_ok());

        for heavy in [
            "Shell command",
            "Edit",
            "Edit · main.rs",
            "Edit files",
            "Search",
            "Read",
            "Read · notes.rs",
            "Tool call",
        ] {
            assert!(is_heavy_inline_tool(heavy), "{heavy}");
        }
        for non_heavy in ["Agent task", "View image", "Generate image", ""] {
            assert!(!is_heavy_inline_tool(non_heavy), "{non_heavy}");
        }
    }

    #[test]
    fn observe_main_bot_reads_outbox_turn_and_active_helpers_from_history() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Infra"]);
        let main = crate::bots::testing::bot(&history, "Jarvis");
        let db = history.db().unwrap();
        db.execute_batch(&format!(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                 (1,'{MAIN_KEY}','core','t1',100,'{}','task','sent','first',1000),
                 (2,NULL,'core','t1',100,'{}','task','sent','checkin prompt',5000),
                 (3,'{MAIN_KEY_2}','core','t2',200,'helper-t1','task','sent','subtask',5100);
             INSERT INTO bot_outbox(id,bot,cause,text,state,created_ms,give_up_ms,task)
                 VALUES(9,'{}','checkin','checkin prompt','typed',5000,60000,2);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                 VALUES(3,'{MAIN_KEY}','worker','easy','code','default');",
            main.agent_name, main.agent_name, main.id
        ))
        .unwrap();

        let main_terminal: Terminal = serde_json::from_value(json!({
            "address": "t1",
            "name": main.agent_name,
            "state": "live",
            "created_ms": 100,
            "status": { "state": "working", "msg": "running" },
            "labels": { "swarmhub.launch": MAIN_KEY },
        }))
        .unwrap();
        let helper_terminal: Terminal = serde_json::from_value(json!({
            "address": "t2",
            "name": "helper-t1",
            "state": "live",
            "created_ms": 200,
            "labels": { "swarmhub.launch": MAIN_KEY_2 },
        }))
        .unwrap();

        let mut waiting = HashSet::new();
        waiting.insert(main.id.clone());

        // With live helper terminal present, active_helpers == 1.
        let terminals = [main_terminal, helper_terminal];
        let obs = observe_main_bot(&db, "core", &terminals, &waiting)
            .unwrap()
            .unwrap();
        assert_eq!(obs.bot_id, main.id);
        assert_eq!(obs.launch_key, MAIN_KEY);
        assert_eq!(obs.turn_id, 2);
        assert_eq!(obs.started_ms, 5000);
        assert!(obs.working);
        assert!(obs.background_outbox);
        assert!(obs.person_waiting);
        assert_eq!(obs.active_helpers, 1);

        // Without live helper terminal, active_helpers == 0.
        let obs_no_helper = observe_main_bot(&db, "core", &terminals[..1], &waiting)
            .unwrap()
            .unwrap();
        assert_eq!(obs_no_helper.active_helpers, 0);
    }
}
