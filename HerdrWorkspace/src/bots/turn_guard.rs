//! Harness-level main-turn auto-steer watchdog and marathon-turn guardrails.
//!
//! Tracks active bot main-chat working turns and emits rate-limited mid-turn steers when:
//! 1. Any bot's main-chat turn hits the marathon ceiling (>=28 tool calls, >=220k context tokens,
//!    or >=12 consecutive pure-poll calls) — sends an urgent wrap-up steer without killing the
//!    interactive session or posting in chat;
//! 2. A bot's turn hits the marathon soft threshold:
//!    - On human turns (or background turns with a human waiting/queued): >=8 tool calls,
//!      >=2 calls after 20s or >=1 call after 25s on a human turn with 0 active helpers,
//!      >=3 calls after 45s otherwise, >=180k context tokens, or >=6 consecutive pure-poll calls;
//!    - On unattended background turns (no human waiting or queued): >=20 tool calls (no early
//!      20s-45s human-chat elapsed soft nudge), >=180k context tokens, or >=6 consecutive pure-poll
//!      calls;
//!    - On turns in which the bot itself drives Browser Box, while no human is waiting or queued:
//!      >=25 tool calls, or >=180s on a human turn, instead of the call and elapsed limits above.
//!      A form cannot be filled in from a check-in minutes later, so it is not cut off per click;
//! 3. A human-initiated turn is running while a new human message is waiting behind it — sends an
//!    urgent wrap-up steer immediately (0s) for normal non-`queue_only` messages (and after 5s for
//!    explicit `queue_only` follow-ups), regardless of active helpers or running tools;
//! 4. The main bot runs a background outbox turn for more than 5 seconds while a direct person
//!    message is waiting; or
//! 5. The main bot runs heavy inline tools on a human turn for more than 45 seconds with 0 active
//!    helpers (never on a turn that drives Browser Box).

#![allow(dead_code)]

use super::rotation::{LARGE_WINDOW_CONTEXT_TOKENS, context_only_shown, is_large_window};
#[cfg(test)]
use crate::history::History;
use crate::{Workspace, core::Terminal, live_reply::Drafts};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Soft inline tool age threshold (45 seconds) for human turns with `active_helpers > 0`,
/// background turns with a human waiting/queued, and the main-bot heavy inline tool nudge on human
/// turns; human turns with 0 active helpers use `HUMAN_SOFT_TOOL_AGE_MS` /
/// `HUMAN_SOFT_SINGLE_TOOL_AGE_MS`.
pub(crate) const HEAVY_INLINE_MS: i64 = 45_000;
/// Human-turn soft age threshold (20 seconds) with >=2 inline tool calls and 0 active helpers.
pub(crate) const HUMAN_SOFT_TOOL_AGE_MS: i64 = 20_000;
/// Human-turn soft age threshold (25 seconds) with >=1 inline tool call and 0 active helpers.
pub(crate) const HUMAN_SOFT_SINGLE_TOOL_AGE_MS: i64 = 25_000;
/// Background outbox turn age threshold (5 seconds) when a direct person message is waiting.
pub(crate) const BACKGROUND_PERSON_WAITING_MS: i64 = 5_000;
/// Active human-turn age threshold (5 seconds) for explicit `queue_only` follow-ups waiting behind it.
/// Normal (non-`queue_only`) human messages nudge an active human turn immediately (0s).
pub(crate) const HUMAN_WAITING_ON_HUMAN_TURN_MS: i64 = 5_000;

/// Soft main-chat turn tool-call limit for human turns (and background turns with a waiting human).
pub(crate) const MAIN_SOFT_TOOL_CALLS: u32 = 8;
/// Soft tool-call limit for unattended background turns (no human waiting or queued) so multi-step
/// background work (such as Browser Box peer handoffs) is not interrupted prematurely.
pub(crate) const BACKGROUND_SOFT_TOOL_CALLS: u32 = 20;
/// Soft tool-call limit for a turn in which the bot itself drives Browser Box and no human waits.
pub(crate) const BROWSER_SOFT_TOOL_CALLS: u32 = 25;
/// Soft age limit (180 seconds) for a human turn in which the bot itself drives Browser Box.
pub(crate) const BROWSER_SOFT_AGE_MS: i64 = 180_000;
/// Soft main-chat context threshold (tokens) before nudging the bot to wrap up & offload.
pub(crate) const MAIN_SOFT_CONTEXT_TOKENS: i64 = 180_000;
const LARGE_WINDOW_SOFT_CONTEXT_TOKENS: i64 = 400_000;
/// Soft consecutive pure-poll tool-call limit in a main-chat turn.
pub(crate) const MAIN_SOFT_CONSECUTIVE_POLLS: u32 = 6;

/// Ceiling main-chat turn tool-call limit before escalating with an urgent wrap-up steer.
pub(crate) const MAIN_CEILING_TOOL_CALLS: u32 = 28;
/// Ceiling main-chat context threshold (tokens) before escalating with an urgent wrap-up steer.
pub(crate) const MAIN_CEILING_CONTEXT_TOKENS: i64 = 220_000;
/// Ceiling consecutive pure-poll tool-call limit in a main-chat turn.
pub(crate) const MAIN_CEILING_CONSECUTIVE_POLLS: u32 = 12;

/// Prefix shared by marathon-turn steers so Antigravity transcript inspection does not reset
/// current-turn counters when a guardrail steer is injected mid-turn.
pub(crate) const MARATHON_STEER_PREFIX: &str = "[From SwarmHub] Main-turn guardrail";
pub(crate) const HEAVY_INLINE_NUDGE: &str = "[From SwarmHub] Your main session has been running inline tools for over 45s with no active helper. Offload heavy or multi-step work via `swarmhub-herdr helper start --difficulty easy|medium|hard --worktree --after \"NEXT STEP\" \"TASK\"` (or MCP `helper_start` with `after`) or schedule a check-in, then finish this turn so main chat stays responsive. There is no automatic next turn — never end with \"continuing in the next turn\" without starting a helper (`--after`) or scheduling a check-in.";

pub(crate) const PERSON_WAITING_NUDGE: &str = "[From SwarmHub] A message from the person is waiting while this background turn runs (>5s). Save state and finish this turn promptly so the person gets an answer.";

pub(crate) const HUMAN_WAITING_ON_HUMAN_TURN_STEER: &str = "[From SwarmHub] URGENT — A new message from the person just arrived and is queued waiting for you. Wrap up this turn concisely right now (offload any remaining work to helpers) so their new message is delivered immediately.";

pub(crate) const HUMAN_PREEMPT_HELPER_STEER: &str = "[From SwarmHub] URGENT — A human message just arrived while you are handling a background helper wakeup. Pause and wrap up this background housekeeping immediately and finish this turn now so the human's message can be delivered and answered directly. Nothing is lost: the helper result stays readable via `swarmhub-herdr helper read`.";

pub(crate) const HUMAN_PREEMPT_CHECKIN_STEER: &str = "[From SwarmHub] URGENT — A human message just arrived while you are running a planned check-in. Pause and wrap up this background housekeeping immediately and finish this turn now so the human's message can be delivered and answered directly. Any pending helper results stay readable via `swarmhub-herdr helper read`.";

/// Classifies the active turn a bot session is currently executing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ActiveTurnKind {
    /// Human-initiated turn (direct message, steer, or no active background outbox task).
    #[default]
    Human,
    /// Background helper wakeup (`bot_outbox.cause = 'outcome' AND message IS NULL`).
    HelperWakeup,
    /// Background planned check-in (`bot_outbox.cause = 'checkin'`).
    Checkin,
    /// Other background outbox delivery (peer ask/handoff/reply/tell/note/mission/goal).
    OtherBackground,
}

impl ActiveTurnKind {
    /// Whether this turn is background housekeeping (helper wakeup or planned check-in)
    /// that must yield immediately when a human message arrives.
    pub(crate) fn is_background_housekeeping(self) -> bool {
        matches!(self, Self::HelperWakeup | Self::Checkin)
    }

    /// Whether this turn originated from a background `bot_outbox` delivery.
    pub(crate) fn is_background_outbox(self) -> bool {
        !matches!(self, Self::Human)
    }
}

const HUMAN_PREEMPT_BACKGROUND_STEER: &str = "[From SwarmHub] URGENT — A human message just arrived while you are handling background work. Save or hand off remaining work and finish this turn promptly so the human's message can be delivered and answered directly.";

pub(crate) fn preemption_steer_message(kind: ActiveTurnKind) -> Option<&'static str> {
    match kind {
        ActiveTurnKind::HelperWakeup => Some(HUMAN_PREEMPT_HELPER_STEER),
        ActiveTurnKind::Checkin => Some(HUMAN_PREEMPT_CHECKIN_STEER),
        ActiveTurnKind::OtherBackground => Some(HUMAN_PREEMPT_BACKGROUND_STEER),
        ActiveTurnKind::Human => None,
    }
}

fn latest_active_turn_row(
    db: &Connection,
    core_id: &str,
    address: &str,
    created_ms: u64,
    launch_key: Option<&str>,
) -> rusqlite::Result<Option<(i64, i64, Option<String>, Option<String>, String)>> {
    db.prepare_cached(
        "SELECT id, at_ms, task_origin, detail, text FROM journal
         WHERE kind='task' AND core_id=?1 AND address=?2 AND created_ms=?3 AND state!='not_sent' AND detail IS NOT 'fast_desk_direct' AND detail IS NOT 'fast_desk_action' AND detail IS NOT 'trigger_steer'
           AND id NOT IN (SELECT launch FROM warm_launches WHERE first_task_ms IS NULL)
           AND NOT EXISTS (SELECT 1 FROM person_pending p WHERE p.task=journal.id
               AND p.state!='delivered'
               AND (p.state!='delivering' OR NOT EXISTS (
                   SELECT 1 FROM session_active_task a WHERE a.launch_key=?4 AND a.task_id=p.task)))
           AND (task_origin IS NOT 'user' OR state NOT IN ('pending','sending') OR EXISTS (
               SELECT 1 FROM session_active_task a WHERE a.launch_key=?4 AND a.task_id=journal.id))
           AND NOT EXISTS (SELECT 1 FROM person_turn_members m WHERE m.task=journal.id AND m.lead!=m.task)
         ORDER BY id DESC LIMIT 1",
    )?
    .query_row(params![core_id, address, created_ms as i64, launch_key], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
    })
    .optional()
}

/// Returns the latest active turn's `journal.id` for a bot's live session, sharing the exact
/// filtering rules used by `active_turn_kind` (excluding `trigger_steer`, `fast_desk_direct`,
/// `fast_desk_action`, unstarted `person_pending`, warm launches, etc.).
pub(crate) fn active_turn_id(
    db: &Connection,
    core_id: &str,
    address: &str,
    created_ms: u64,
    launch_key: Option<&str>,
) -> rusqlite::Result<Option<i64>> {
    Ok(latest_active_turn_row(db, core_id, address, created_ms, launch_key)?.map(|(id, ..)| id))
}

/// Determines the latest task ID, start timestamp, and `ActiveTurnKind` for a bot's live session.
pub(crate) fn active_turn_kind(
    db: &Connection,
    core_id: &str,
    address: &str,
    created_ms: u64,
    launch_key: Option<&str>,
) -> rusqlite::Result<(i64, i64, ActiveTurnKind)> {
    let Some((turn_id, started_ms, task_origin, detail, text)) =
        latest_active_turn_row(db, core_id, address, created_ms, launch_key)?
    else {
        return Ok((0, 0, ActiveTurnKind::Human));
    };
    if task_origin.as_deref() == Some("user") || detail.as_deref() == Some("steer") {
        return Ok((turn_id, started_ms, ActiveTurnKind::Human));
    }
    let outbox: Option<(String, Option<i64>)> = db
        .prepare_cached(
            "SELECT cause, message FROM bot_outbox WHERE task=?1 ORDER BY id DESC LIMIT 1",
        )?
        .query_row([turn_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let kind = match outbox {
        Some((ref cause, None)) if cause == "outcome" => ActiveTurnKind::HelperWakeup,
        Some((ref cause, _)) if cause == "checkin" => ActiveTurnKind::Checkin,
        Some(_) => ActiveTurnKind::OtherBackground,
        None => super::rotation::background_marker(&text).unwrap_or_else(|| {
            if task_origin.as_deref() == Some("system") {
                ActiveTurnKind::OtherBackground
            } else {
                ActiveTurnKind::Human
            }
        }),
    };
    Ok((turn_id, started_ms, kind))
}

fn bg_preempt_state_key(turn_id: i64) -> String {
    format!("bg_preempted:{turn_id}")
}

fn human_nudge_state_key(turn_id: i64) -> String {
    format!("human_waiting_steered:{turn_id}")
}

fn is_human_turn_already_nudged(db: &Connection, turn_id: i64) -> bool {
    if turn_id <= 0 {
        return false;
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key=?1)",
        [human_nudge_state_key(turn_id)],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn mark_human_turn_nudged(db: &Connection, turn_id: i64) {
    if turn_id <= 0 {
        return;
    }
    let _ = db.execute(
        "INSERT OR REPLACE INTO bot_state(key, value) VALUES (?1, '1')",
        [human_nudge_state_key(turn_id)],
    );
}

fn is_turn_already_preempted(db: &Connection, turn_id: i64) -> bool {
    if turn_id <= 0 {
        return false;
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key IN (?1, ?2))",
        params![bg_preempt_state_key(turn_id), format!("person_steered:{turn_id}")],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn mark_turn_preempted(db: &Connection, turn_id: i64) {
    if turn_id <= 0 {
        return;
    }
    let _ = db.execute(
        "INSERT OR REPLACE INTO bot_state(key, value) VALUES (?1, '1')",
        [bg_preempt_state_key(turn_id)],
    );
}

fn format_background_soft_nudge(reasons: &str) -> String {
    format!(
        "{MARATHON_STEER_PREFIX}: {reasons}. Keep remaining steps tight and finish cleanly before hitting the turn ceiling. There is no automatic next turn — if work remains, either finish it or start a helper with `--after` / schedule a check-in before ending your turn."
    )
}

fn format_background_soft_wrapup_nudge(reasons: &str) -> String {
    format!(
        "{MARATHON_STEER_PREFIX}: {reasons}. Keep remaining steps tight and wrap up cleanly before hitting the turn ceiling. There is no automatic next turn — if work remains, either finish it or schedule a check-in before ending your turn."
    )
}

fn format_human_soft_nudge(reasons: &str) -> String {
    format!(
        "{MARATHON_STEER_PREFIX}: {reasons}. Stop running inline web searches, scans, or multi-file reads. If work remains, launch 1 concise `--worktree` helper via `swarmhub-herdr helper start --difficulty easy|medium|hard --worktree --after \"NEXT STEP\" \"TASK\"` (or MCP `helper_start` with `after` — keep the brief concise, do not stall writing an essay) or schedule a check-in, and reply to the person right now. There is no automatic next turn — never end with \"continuing in the next turn\" without launching a helper (`--after`) or scheduling a check-in."
    )
}

fn format_marathon_soft_wrapup_nudge(reasons: &str) -> String {
    format!(
        "{MARATHON_STEER_PREFIX}: {reasons}. Wrap up this turn soon, stop running extra inline tool calls, and reply concisely so main chat stays responsive. There is no automatic next turn — never end with \"continuing in the next turn\" without scheduling a check-in or waiting on already-active background work."
    )
}

fn format_marathon_ceiling_nudge(reasons: &str) -> String {
    format!(
        "{MARATHON_STEER_PREFIX} ceiling reached: {reasons}. Stop starting new tool calls now, save or commit any progress, and send your concise answer immediately so this session can rotate cleanly."
    )
}

fn format_background_ceiling_nudge(reasons: &str) -> String {
    format!(
        "{MARATHON_STEER_PREFIX} ceiling reached: {reasons}. Stop starting new tool calls now, save progress (or schedule a check-in if follow-up work remains — there is no automatic next turn), and finish this turn so this session can rotate cleanly."
    )
}

/// Added to the human soft nudge while no human waits: a bot can get it before its first browser call.
const BROWSER_STEPS_GO_ON: &str = " This does not apply to steps in your own Browser Box: go on with those in this turn, without a check-in between pages.";

/// Soft nudge for a turn that drives Browser Box. It never asks for a reply, a helper or a check-in
/// in the middle of a form.
fn format_browser_soft_nudge(reasons: &str) -> String {
    format!(
        "{MARATHON_STEER_PREFIX}: {reasons}. You are in the middle of Browser Box steps: finish the page sequence you were asked to do (click Next, fill the fields, continue) in this turn, up to the real boundary (purchase approval, 2FA or CAPTCHA), then reply. Do not put a check-in between pages, do not pass the open form to a helper, and start no other work in this turn."
    )
}

fn format_browser_ceiling_nudge(reasons: &str) -> String {
    format!(
        "{MARATHON_STEER_PREFIX} ceiling reached: {reasons}. Finish only the Browser Box page you are on, then stop and reply with where the form stands and what is left. There is no automatic next turn: if steps remain, schedule one check-in for right away to do all of them from the open tab, never one check-in per page."
    )
}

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

/// Snapshot of one bot's current main-chat turn at a watchdog tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub bot_id: String,
    pub is_main_bot: bool,
    pub launch_key: String,
    /// Stable identifier for the current turn (for example, the latest journal task ID).
    pub turn_id: i64,
    /// Epoch milliseconds when this turn began (if `<= 0`, falls back to the tick's `now_ms`).
    pub started_ms: i64,
    /// Whether the bot's terminal is currently in a working state.
    pub working: bool,
    /// Whether this turn is a background outbox delivery (check-in, trigger, mission, outcome, peer message).
    pub background_outbox: bool,
    /// Classification of the active turn (Human vs HelperWakeup vs Checkin vs OtherBackground).
    pub turn_kind: ActiveTurnKind,
    /// Whether this background turn already received an immediate human-preemption steer.
    pub already_preempted: bool,
    /// Whether this human turn already received a waiting-human wrap-up steer.
    pub already_human_nudged: bool,
    /// Whether a due direct message from the person is waiting (`preempt_after_ms <= now`, eligible for background preemption).
    pub person_waiting: bool,
    /// Whether any direct message from the person is pending in `person_pending` (including `queue_only` follow-ups).
    pub person_queued: bool,
    /// Number of active (live or pending) helpers owned by this launch.
    pub active_helpers: usize,
    /// Includes helpers that already finished between watchdog ticks.
    pub delegated: bool,
    pub helpers_enabled: bool,
    /// Antigravity has its own transcript. Other providers use live tool hooks.
    pub transcript_running: Option<bool>,
    /// Current-turn tool calls observed from the provider's transcript (e.g. Antigravity), if any.
    pub turn_tool_calls: u32,
    /// Latest context size in tokens (max of current turn transcript and `session_usage`).
    pub context_tokens: i64,
    pub large_window: bool,
    /// Native children still in a state that blocks rotation.
    pub active_native_children: bool,
    /// Trailing consecutive pure-poll tool calls in the current turn.
    pub consecutive_polls: u32,
    /// Whether this session itself had a Browser Box call let through in the current turn
    /// (`mark_browser_turns`). Holding the browser, or a helper that uses it, is not enough.
    pub browser_active: bool,
}

impl Observation {
    fn context_thresholds(&self) -> (i64, i64) {
        if self.large_window {
            (LARGE_WINDOW_SOFT_CONTEXT_TOKENS, LARGE_WINDOW_CONTEXT_TOKENS)
        } else {
            (MAIN_SOFT_CONTEXT_TOKENS, MAIN_CEILING_CONTEXT_TOKENS)
        }
    }

    fn tool_running(&self, drafts: &Drafts) -> bool {
        self.transcript_running.unwrap_or_else(|| {
            drafts.helper_activity(&self.launch_key, self.started_ms)
                .ok().flatten().is_some_and(|activity| activity.running)
        })
    }

    fn can_offload(&self) -> bool {
        self.helpers_enabled && !self.delegated && self.active_helpers == 0 && !self.active_native_children
    }

    fn any_person_waiting(&self) -> bool {
        self.person_waiting || self.person_queued
    }

    /// Whether the turn gets the Browser Box budget: it ends the moment a human message waits.
    fn browser_turn(&self) -> bool {
        self.browser_active && !self.any_person_waiting()
    }
}

/// Why the watchdog decided to steer a bot's active main-chat turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NudgeReason {
    HeavyInlineTools,
    HumanPreemptBackground,
    BackgroundPersonWaiting,
    HumanWaitingOnHumanTurn,
    MarathonSoftWarn,
    MarathonCeiling,
}

/// A rate-limited mid-turn steer proposed by `TurnGuard::candidates`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Steer {
    pub bot_id: String,
    pub launch_key: String,
    pub turn_id: i64,
    pub started_ms: i64,
    pub reason: NudgeReason,
    pub reasons_summary: Option<String>,
    pub message: String,
    /// Whether the limits and the wording were those of a Browser Box turn.
    pub browser_turn: bool,
}

impl Steer {
    fn still_applicable(&self, obs: &Observation, drafts: &Drafts) -> bool {
        obs.working && obs.launch_key == self.launch_key && obs.turn_id == self.turn_id
            && obs.started_ms == self.started_ms
            && match self.reason {
                NudgeReason::BackgroundPersonWaiting | NudgeReason::HumanPreemptBackground => {
                    obs.background_outbox && obs.person_waiting && !obs.already_preempted
                }
                NudgeReason::HumanWaitingOnHumanTurn => {
                    !obs.background_outbox
                        && !obs.turn_kind.is_background_outbox()
                        && !obs.already_human_nudged
                        && obs.any_person_waiting()
                }
                NudgeReason::MarathonCeiling => obs.tool_running(drafts),
                NudgeReason::HeavyInlineTools => {
                    obs.tool_running(drafts) && obs.can_offload() && !obs.browser_active
                }
                NudgeReason::MarathonSoftWarn => {
                    obs.tool_running(drafts)
                        // The first browser call, or a human message, can land after the tick looked.
                        && self.browser_turn == obs.browser_turn()
                        && (!self.message.contains(BROWSER_STEPS_GO_ON) || !obs.any_person_waiting())
                        && ((!self.message.contains("helper start")
                            && !self.message.contains("start a helper"))
                            || (obs.can_offload() && !obs.browser_active))
                }
            }
    }
}

#[derive(Clone, Debug)]
struct ActiveTurn {
    launch_key: String,
    turn_id: i64,
    first_seen_ms: i64,
    baseline_tool_calls: u64,
    inline_or_waiting_nudged: bool,
    background_preempted: bool,
    human_waiting_nudged: bool,
    marathon_soft_warned: bool,
    marathon_ceiling_hit: bool,
}

/// Tracks active bot main-chat working turns and enforces rate-limited mid-turn steers.
#[derive(Default, Debug)]
pub(crate) struct TurnGuard {
    turns: HashMap<String, ActiveTurn>,
    // A transient idle or missing Core snapshot is not a new dispatch. Keep
    // at most the last warned turn per bot until it resumes or is replaced.
    paused: HashMap<String, ActiveTurn>,
    context_ceiling_launches: HashMap<String, String>,
}

fn ceiling_reasons(
    turn_tool_calls: u32,
    context_tokens: i64,
    consecutive_polls: u32,
    context_ceiling: i64,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if turn_tool_calls >= MAIN_CEILING_TOOL_CALLS {
        reasons.push(format!(
            "{turn_tool_calls}/{MAIN_CEILING_TOOL_CALLS} tool calls in this turn"
        ));
    }
    if context_tokens >= context_ceiling {
        reasons.push(format!(
            "{}k/{}k context tokens",
            context_tokens / 1_000,
            context_ceiling / 1_000
        ));
    }
    if consecutive_polls >= MAIN_CEILING_CONSECUTIVE_POLLS {
        reasons.push(format!(
            "{consecutive_polls}/{MAIN_CEILING_CONSECUTIVE_POLLS} consecutive poll calls"
        ));
    }
    reasons
}

fn soft_reasons(
    turn_tool_calls: u32,
    soft_tool_calls: u32,
    context_tokens: i64,
    consecutive_polls: u32,
    context_soft: i64,
    context_ceiling: i64,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if turn_tool_calls >= soft_tool_calls {
        reasons.push(format!(
            "{turn_tool_calls} tool calls in this turn (ceiling {MAIN_CEILING_TOOL_CALLS})"
        ));
    }
    if context_tokens >= context_soft {
        reasons.push(format!(
            "{}k context tokens (ceiling {}k)",
            context_tokens / 1_000,
            context_ceiling / 1_000
        ));
    }
    if consecutive_polls >= MAIN_SOFT_CONSECUTIVE_POLLS {
        reasons.push(format!(
            "{consecutive_polls} consecutive poll calls (ceiling {MAIN_CEILING_CONSECUTIVE_POLLS})"
        ));
    }
    reasons
}

impl TurnGuard {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Evaluates active bot turns against marathon thresholds (tool calls, context tokens,
    /// consecutive polls), `drafts.helper_activity`, and turn age, returning any newly triggered
    /// steers (at most one steer per tick per bot, rate-limited per tier per turn).
    fn candidates<'a>(
        &mut self,
        observations: &'a [Observation],
        drafts: &Drafts,
        now_ms: i64,
    ) -> Vec<(&'a Observation, Steer)> {
        let seen_bots: HashSet<&str> = observations
            .iter()
            .filter(|obs| obs.working)
            .map(|obs| obs.bot_id.as_str())
            .collect();
        self.turns.retain(|bot_id, turn| {
            if seen_bots.contains(bot_id.as_str()) {
                return true;
            }
            if turn.marathon_soft_warned || turn.inline_or_waiting_nudged {
                self.paused.insert(bot_id.clone(), turn.clone());
            }
            false
        });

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
            let new_turn = || {
                let (total_tools, recent_tools) = drafts
                    .tool_call_counts(&obs.launch_key, started)
                    .unwrap_or((0, 0));
                ActiveTurn {
                    launch_key: obs.launch_key.clone(),
                    turn_id: obs.turn_id,
                    first_seen_ms: started,
                    baseline_tool_calls: total_tools.saturating_sub(recent_tools),
                    inline_or_waiting_nudged: false,
                    background_preempted: false,
                    human_waiting_nudged: false,
                    marathon_soft_warned: false,
                    marathon_ceiling_hit: false,
                }
            };
            let entry = self
                .turns
                .entry(obs.bot_id.clone())
                .or_insert_with(|| self.paused.remove(&obs.bot_id).unwrap_or_else(new_turn));
            if entry.launch_key != obs.launch_key
                || entry.turn_id != obs.turn_id
                || (obs.started_ms > 0 && entry.first_seen_ms != started)
            {
                *entry = new_turn();
            }

            let (total_tools, _) = drafts
                .tool_call_counts(&obs.launch_key, entry.first_seen_ms)
                .unwrap_or((0, 0));
            let draft_turn_calls = total_tools
                .saturating_sub(entry.baseline_tool_calls)
                .min(u32::MAX as u64) as u32;
            let turn_tool_calls = if obs.transcript_running.is_some() {
                obs.turn_tool_calls
            } else {
                draft_turn_calls
            };
            let started_ms = obs.started_ms;

            if obs.turn_kind.is_background_outbox()
                && obs.person_waiting
                && !obs.already_preempted
                && !entry.background_preempted
            {
                if let Some(message) = preemption_steer_message(obs.turn_kind) {
                    steers.push((obs, Steer {
                        bot_id: obs.bot_id.clone(),
                        launch_key: obs.launch_key.clone(),
                        turn_id: obs.turn_id,
                        started_ms,
                        browser_turn: obs.browser_turn(),
                        reason: NudgeReason::HumanPreemptBackground,
                        reasons_summary: None,
                        message: message.to_owned(),
                    }));
                    continue;
                }
            }

            let age_ms = now_ms.saturating_sub(entry.first_seen_ms);
            if obs.is_main_bot && !entry.inline_or_waiting_nudged && obs.background_outbox
                && obs.person_waiting && !obs.already_preempted
                && age_ms >= BACKGROUND_PERSON_WAITING_MS
            {
                steers.push((obs, Steer {
                    bot_id: obs.bot_id.clone(),
                    launch_key: obs.launch_key.clone(),
                    turn_id: obs.turn_id,
                    started_ms,
                    browser_turn: obs.browser_turn(),
                    reason: NudgeReason::BackgroundPersonWaiting,
                    reasons_summary: None,
                    message: PERSON_WAITING_NUDGE.to_owned(),
                }));
                continue;
            }
            if !obs.background_outbox
                && !obs.turn_kind.is_background_outbox()
                && obs.any_person_waiting()
                && !obs.already_human_nudged
                && !entry.human_waiting_nudged
                && (obs.person_waiting || age_ms >= HUMAN_WAITING_ON_HUMAN_TURN_MS)
            {
                steers.push((obs, Steer {
                    bot_id: obs.bot_id.clone(),
                    launch_key: obs.launch_key.clone(),
                    turn_id: obs.turn_id,
                    started_ms,
                    browser_turn: obs.browser_turn(),
                    reason: NudgeReason::HumanWaitingOnHumanTurn,
                    reasons_summary: None,
                    message: HUMAN_WAITING_ON_HUMAN_TURN_STEER.to_owned(),
                }));
                continue;
            }
            // Human waiting steers above are independent of tool use. Never wake a bot
            // just because its last completed tool or session usage crossed a threshold.
            if !obs.tool_running(drafts) {
                continue;
            }

            let (context_soft, context_ceiling) = obs.context_thresholds();
            let context_only_ceiling = obs.context_tokens >= context_ceiling
                && turn_tool_calls < MAIN_CEILING_TOOL_CALLS
                && obs.consecutive_polls < MAIN_CEILING_CONSECUTIVE_POLLS;
            let suppress_context = context_only_ceiling
                && (obs.active_helpers > 0
                    || obs.active_native_children
                    || self.context_ceiling_launches.get(&obs.bot_id) == Some(&obs.launch_key));
            // A suppressed context ceiling must not fall through to a soft context nudge.
            let context_tokens = if suppress_context { 0 } else { obs.context_tokens };

            let is_human_turn =
                !obs.background_outbox && !obs.turn_kind.is_background_outbox();
            let background_unattended = !is_human_turn && !obs.any_person_waiting();
            let browser_turn = obs.browser_turn();

            if !entry.marathon_ceiling_hit {
                let reasons = ceiling_reasons(
                    turn_tool_calls,
                    context_tokens,
                    obs.consecutive_polls,
                    context_ceiling,
                );
                if !reasons.is_empty() {
                    let summary = reasons.join(", ");
                    let message = if browser_turn {
                        format_browser_ceiling_nudge(&summary)
                    } else if is_human_turn {
                        format_marathon_ceiling_nudge(&summary)
                    } else {
                        format_background_ceiling_nudge(&summary)
                    };
                    steers.push((obs, Steer {
                        bot_id: obs.bot_id.clone(),
                        launch_key: obs.launch_key.clone(),
                        turn_id: obs.turn_id,
                        started_ms,
                        browser_turn: obs.browser_turn(),
                        reason: NudgeReason::MarathonCeiling,
                        message,
                        reasons_summary: Some(summary),
                    }));
                    continue;
                }
            }

            if !entry.marathon_soft_warned {
                // While helpers or native children block rotation, do not fire a
                // context-only soft nudge on the first tool call of a turn.
                let soft_context = if obs.active_helpers > 0 || obs.active_native_children {
                    0
                } else {
                    context_tokens
                };
                let soft_tool_calls = if browser_turn {
                    BROWSER_SOFT_TOOL_CALLS
                } else if background_unattended {
                    BACKGROUND_SOFT_TOOL_CALLS
                } else {
                    MAIN_SOFT_TOOL_CALLS
                };
                let mut reasons = soft_reasons(
                    turn_tool_calls,
                    soft_tool_calls,
                    soft_context,
                    obs.consecutive_polls,
                    context_soft,
                    context_ceiling,
                );
                if browser_turn {
                    if is_human_turn && turn_tool_calls >= 1 && age_ms >= BROWSER_SOFT_AGE_MS {
                        reasons.push(format!(
                            "{turn_tool_calls} tool calls after 180 seconds in Browser Box"
                        ));
                    }
                } else if is_human_turn && obs.active_helpers == 0 {
                    if turn_tool_calls >= 2 && age_ms >= HUMAN_SOFT_TOOL_AGE_MS {
                        reasons.push(format!(
                            "{turn_tool_calls} tool calls after 20 seconds on a human turn"
                        ));
                    } else if turn_tool_calls >= 1 && age_ms >= HUMAN_SOFT_SINGLE_TOOL_AGE_MS {
                        reasons.push(format!(
                            "{turn_tool_calls} tool call after 25 seconds on a human turn"
                        ));
                    }
                } else if !background_unattended && turn_tool_calls >= 3 && age_ms >= HEAVY_INLINE_MS {
                    reasons.push(format!("{turn_tool_calls} tool calls after 45 seconds"));
                }
                if !reasons.is_empty() {
                    let summary = reasons.join(", ");
                    // An open form is not work for a helper, not even while a human message waits.
                    let can_offload = obs.can_offload() && !obs.browser_active;
                    let message = match (is_human_turn, can_offload) {
                        _ if browser_turn => format_browser_soft_nudge(&summary),
                        (true, true) if !obs.any_person_waiting() => {
                            format_human_soft_nudge(&summary) + BROWSER_STEPS_GO_ON
                        }
                        (true, true) => format_human_soft_nudge(&summary),
                        (true, false) => format_marathon_soft_wrapup_nudge(&summary),
                        (false, true) => format_background_soft_nudge(&summary),
                        (false, false) => format_background_soft_wrapup_nudge(&summary),
                    };
                    steers.push((obs, Steer {
                        bot_id: obs.bot_id.clone(),
                        launch_key: obs.launch_key.clone(),
                        turn_id: obs.turn_id,
                        started_ms,
                        browser_turn: obs.browser_turn(),
                        reason: NudgeReason::MarathonSoftWarn,
                        message,
                        reasons_summary: Some(summary),
                    }));
                    continue;
                }
            }

            // Heavy inline tool nudge specifically asks the main bot to spawn a helper on a human turn.
            // A browser call shows as a plain "Tool call", and an open form is not work for a helper.
            if obs.browser_active || !is_human_turn || !obs.can_offload() || !obs.is_main_bot || entry.inline_or_waiting_nudged {
                continue;
            }
            if !entry.marathon_soft_warned && age_ms >= HEAVY_INLINE_MS
            {
                let heavy = drafts
                    .helper_activity(&obs.launch_key, entry.first_seen_ms)
                    .ok()
                    .flatten()
                    .is_some_and(|activity| activity.running && is_heavy_inline_tool(&activity.label));
                if heavy {
                    steers.push((obs, Steer {
                        bot_id: obs.bot_id.clone(),
                        launch_key: obs.launch_key.clone(),
                        turn_id: obs.turn_id,
                        started_ms,
                        browser_turn: obs.browser_turn(),
                        reason: NudgeReason::HeavyInlineTools,
                        reasons_summary: None,
                        message: HEAVY_INLINE_NUDGE.to_owned(),
                    }));
                }
            }
        }
        steers
    }

    // A skipped or rejected send must leave both turn and launch limits available.
    fn delivered(&mut self, obs: &Observation, reason: NudgeReason) {
        let entry = self.turns.get_mut(&obs.bot_id).expect("tracked candidate");
        match reason {
            NudgeReason::HumanPreemptBackground => {
                entry.background_preempted = true;
                entry.inline_or_waiting_nudged = true;
            }
            NudgeReason::BackgroundPersonWaiting => entry.inline_or_waiting_nudged = true,
            NudgeReason::HumanWaitingOnHumanTurn => entry.human_waiting_nudged = true,
            NudgeReason::HeavyInlineTools => {
                entry.inline_or_waiting_nudged = true;
                entry.marathon_soft_warned = true;
            }
            NudgeReason::MarathonSoftWarn => entry.marathon_soft_warned = true,
            NudgeReason::MarathonCeiling => {
                entry.marathon_ceiling_hit = true;
                entry.marathon_soft_warned = true;
                let (_, context_ceiling) = obs.context_thresholds();
                if obs.context_tokens >= context_ceiling {
                    self.context_ceiling_launches
                        .insert(obs.bot_id.clone(), obs.launch_key.clone());
                }
            }
        }
    }

    /// Simulate a tick with successful delivery of every candidate.
    #[cfg(test)]
    fn tick(&mut self, observations: &[Observation], drafts: &Drafts, now_ms: i64) -> Vec<Steer> {
        self.candidates(observations, drafts, now_ms)
            .into_iter()
            .map(|(obs, steer)| {
                self.delivered(obs, steer.reason);
                steer
            })
            .collect()
    }

    #[cfg(test)]
    fn tracked_count(&self) -> usize {
        self.turns.len()
    }
}

pub(super) fn matches_bot_agent(bot: &super::Bot, agent_name: &str) -> bool {
    agent_name == bot.agent_name
        || (agent_name.contains('-')
            && super::suffix(agent_name) == super::suffix(&bot.agent_name))
}

fn observe_bots(
    db: &Connection,
    core_id: &str,
    bots: &[super::Bot],
    agents: &[Terminal],
    person_waiting_bots: &HashSet<String>,
    home: Option<&Path>,
) -> rusqlite::Result<Vec<Observation>> {
    use crate::helpers::policy::{Policy, Unusable};
    let helpers_enabled = match db.path().map(|path| Policy::load(Path::new(path))) {
        Some(Ok(policy)) => policy.max_running > 0,
        Some(Err(Unusable::Invalid)) => false,
        _ => true, // Missing policy uses the on-demand default.
    };
    let live_keys: HashSet<&str> = agents
        .iter()
        .filter(|agent| agent.state == "live")
        .filter_map(Terminal::launch_key)
        .collect();

    let mut launch_stmt = db.prepare_cached(
        "SELECT j.id,
                EXISTS(SELECT 1 FROM helpers h WHERE h.launch=j.id),
                coalesce(json_extract(CASE WHEN json_valid(j.launch_runtime) THEN j.launch_runtime END, '$.harness')='Antigravity CLI', 0),
                coalesce(s.conversation, j.usage_thread),
                json_extract(CASE WHEN json_valid(j.session_usage) THEN j.session_usage END, '$.context_tokens'),
                CASE WHEN json_type(CASE WHEN json_valid(j.session_usage) THEN j.session_usage END, '$.window_tokens') = 'integer'
                       AND typeof(json_extract(CASE WHEN json_valid(j.session_usage) THEN j.session_usage END, '$.window_tokens')) = 'integer'
                     THEN json_extract(j.session_usage, '$.window_tokens') END,
                CASE WHEN json_type(CASE WHEN json_valid(j.session_usage) THEN j.session_usage END, '$.model') = 'text'
                     THEN json_extract(j.session_usage, '$.model') END,
                j.codex_session_model,
                EXISTS(SELECT 1 FROM native_children n WHERE n.launch=j.id
                       AND json_extract(n.summary,'$.state') IN ('working','running','blocked','starting'))
         FROM journal j
         LEFT JOIN antigravity_sessions s ON s.launch=j.id
         WHERE j.launch_key=?1 AND j.core_id=?2",
    )?;
    let mut helpers_stmt = db.prepare_cached(
        "SELECT j.launch_key, j.state, j.at_ms FROM helpers h JOIN journal j ON j.id=h.launch WHERE h.parent_key=?1",
    )?;
    let mut queued_person_stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM person_pending p JOIN bots b ON b.id=p.bot
                       WHERE p.bot=?1 AND p.state='pending' AND b.removed_ms IS NULL AND NOT b.sleeping
                         AND p.core_id IN ('',?2)
                         AND (p.bot_message OR p.address='' OR (p.address=?3 AND p.created_ms=?4)))",
    )?;

    let mut out = Vec::new();
    for bot in bots {
        let live_terminal = agents.iter().find(|agent| {
            agent.state == "live"
                && agent
                    .name
                    .as_deref()
                    .is_some_and(|name| matches_bot_agent(bot, name))
                && agent.launch_key().is_some()
        });
        let Some(terminal) = live_terminal else {
            continue;
        };
        let Some(launch_key) = terminal.launch_key() else {
            continue;
        };
        let launch_row = launch_stmt
            .query_row(params![launch_key, core_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, bool>(8)?,
                ))
            })
            .optional()?;
        let (
            launch_id,
            db_antigravity,
            conversation_id,
            session_usage_ctx,
            window,
            model,
            codex_session_model,
            active_native_children,
        ) = match launch_row {
            Some((_, true, ..)) => continue,
            Some((id, false, agy, conv, ctx, window, model, codex_model, children)) => {
                (Some(id), agy, conv, ctx, window, model, codex_model, children)
            }
            None => (None, false, None, None, None, None, None, false),
        };
        // Without a size no context limit is reached. The limits on calls, polls and time stay.
        let session_usage_ctx = if context_only_shown(db, launch_key)? { None } else { session_usage_ctx };
        let large_window = is_large_window(
            window,
            terminal.template.as_deref().unwrap_or(&bot.template),
            model.as_deref(),
            codex_session_model.as_deref(),
        );
        let working = terminal
            .status
            .as_ref()
            .is_some_and(|status| matches!(status.state.as_str(), "working" | "running"));

        let (turn_id, started_ms, turn_kind) = active_turn_kind(
            db,
            core_id,
            &terminal.address,
            terminal.created_ms,
            Some(launch_key),
        )?;
        // A queued task can predate the previous answer. Use dispatch time, not
        // enqueue time, for both tool attribution and elapsed time.
        let (started_ms, after_step): (i64, Option<i64>) = db.query_row(
            "SELECT coalesce(d.dispatched_ms, a.dispatched_ms, w.first_task_ms, t.at_ms),
                    CASE WHEN d.conversation=?3 THEN d.after_step END
             FROM journal t
             LEFT JOIN session_active_task a ON a.launch_key=?1 AND a.task_id=t.id
             LEFT JOIN warm_launches w ON w.launch=t.id
             LEFT JOIN antigravity_dispatches d ON d.task=t.id AND d.launch=?1
             WHERE t.id=?2",
            params![launch_key, turn_id, conversation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?.unwrap_or((started_ms, None));
        let working = working && turn_id > 0 && started_ms > 0 && !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM journal WHERE reply_for=?1 AND kind='reply'
                 AND detail IS NOT 'fast_desk' AND detail IS NOT 'quota_choice'
                 AND id>?2 AND (at_ms>?3 OR reply_to_id=?2))",
            params![launch_key, turn_id, started_ms],
            |r| r.get::<_, bool>(0),
        )?;
        let background_outbox = turn_kind.is_background_outbox();
        let already_preempted = is_turn_already_preempted(db, turn_id);
        let already_human_nudged = is_human_turn_already_nudged(db, turn_id);

        let helper_rows = helpers_stmt.query_map([launch_key], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
        })?;
        let mut active_helpers = 0usize;
        let mut delegated = false;
        for row in helper_rows {
            let (helper_key, state, at_ms) = row?;
            delegated |= at_ms >= started_ms && state != "not_sent";
            if state == "pending" || live_keys.contains(helper_key.as_str()) {
                active_helpers += 1;
            }
        }

        let is_antigravity = db_antigravity
            || terminal
                .status
                .as_ref()
                .is_some_and(|s| s.app == "antigravity")
            || terminal
                .template
                .as_deref()
                .is_some_and(|t| t.to_ascii_lowercase().contains("antigravity"));
        let mut transcript_running = is_antigravity.then_some(false);
        let (turn_tool_calls, context_tokens, consecutive_polls) = if working {
            let metrics = if is_antigravity {
                match (home, conversation_id.as_deref()) {
                    (Some(home_dir), Some(conv_id)) => {
                        let account = db.path().map(|journal| crate::antigravity_agent::account_home(
                            Path::new(journal), terminal.template.as_deref(), home_dir,
                        ));
                        crate::antigravity_agent::main_turn_metrics(
                            account.as_deref().unwrap_or(home_dir),
                            conv_id,
                            session_usage_ctx,
                        )
                    }
                    _ => None,
                }
            } else {
                None
            };
            // The transcript can still end in the previous turn while a new
            // dispatch is being accepted. Prefer its exact pre-send step boundary.
            match metrics.filter(|m| match after_step {
                Some(step) => m.input_index.is_some_and(|index| index > step),
                // The first input has no preceding step. Provider timestamps
                // have second precision, so allow rounding on a fresh launch.
                None if launch_id == Some(turn_id) => m.input_ms
                    .is_some_and(|at| at >= started_ms - 999),
                // Follow-ups without a step boundary can also be rounded to seconds.
                None => m.input_ms.is_some_and(|at| at >= started_ms - started_ms % 1000),
            }) {
                Some(m) => {
                    transcript_running = Some(m.tool_running);
                    (m.tool_calls, m.context_tokens, m.consecutive_polls)
                }
                None => (0, session_usage_ctx.unwrap_or(0).max(0), 0),
            }
        } else {
            (0, 0, 0)
        };

        let person_queued: bool = queued_person_stmt
            .query_row(
                params![&bot.id, core_id, &terminal.address, terminal.created_ms as i64],
                |row| row.get(0),
            )?;
        out.push(Observation {
            bot_id: bot.id.clone(),
            is_main_bot: bot.main,
            launch_key: launch_key.to_owned(),
            turn_id,
            started_ms,
            working,
            background_outbox,
            turn_kind,
            already_preempted,
            already_human_nudged,
            person_waiting: person_waiting_bots.contains(&bot.id),
            person_queued,
            active_helpers,
            delegated,
            helpers_enabled,
            transcript_running,
            turn_tool_calls,
            context_tokens,
            large_window,
            active_native_children,
            consecutive_polls,
            browser_active: false, // `mark_browser_turns`: the calls are kept in memory, not in the journal.
        });
    }
    Ok(out)
}

/// Sets `browser_active` from the browser calls the relay let through. It sees the calls of every
/// provider, and only those of the bot's own session: a helper calls with its own launch key.
fn mark_browser_turns(observations: &mut [Observation], boxes: &crate::browser_box::Boxes) {
    for obs in observations {
        obs.browser_active =
            obs.started_ms > 0 && boxes.browser_used_since(&obs.launch_key, obs.started_ms);
    }
}

/// Builds `Observation`s for every live bot's main-chat session from SQLite state, live Core
/// terminals, and (for working Antigravity sessions) bounded read-only transcript inspection.
pub(crate) fn observe_bot_turns(
    db: &Connection,
    core_id: &str,
    agents: &[Terminal],
    person_waiting_bots: &HashSet<String>,
    home: Option<&Path>,
) -> rusqlite::Result<Vec<Observation>> {
    let bots = super::all(db)?;
    observe_bots(db, core_id, &bots, agents, person_waiting_bots, home)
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
    let mut rows = observe_bots(db, core_id, &[bot], agents, person_waiting_bots, None)?;
    Ok(rows.pop())
}

/// How the workspace gets a word into the running turn of a session.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reach {
    /// Core types into its terminal.
    Typed,
    /// Its structured transport adds a note to the turn.
    Nudge,
    /// Its structured transport takes nothing during a turn and can only stop it.
    Interrupt,
}

/// `None`: the turn is left alone. That is also so for a structured session in a Core terminal, as before.
fn reach(w: &Workspace, agent: &Terminal) -> Option<Reach> {
    use crate::dispatch::structured::{Protocol, route};
    match route(&w.history, agent, None) {
        Ok(None) if !agent.is_holder() => Some(Reach::Typed),
        Ok(Some(direct)) if agent.is_holder() => Some(match direct.protocol {
            Protocol::Codex => Reach::Nudge,
            Protocol::Acp | Protocol::Claude => Reach::Interrupt,
        }),
        _ => None,
    }
}

/// Whether the session reports a running turn. The holder reports none, so its transport says it there.
fn reports_work(w: &Workspace, agent: &Terminal) -> bool {
    if agent.is_holder() {
        return matches!(crate::dispatch::structured::route(&w.history, agent, None),
            Ok(Some(direct)) if direct.busy(agent).unwrap_or(false));
    }
    agent.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "working" | "running"))
}

/// Adds `text` to the running turn of `agent` on the backend that runs it. Never typed into an idle session.
pub(crate) async fn nudge_turn(w: &Workspace, agent: &Terminal, text: &str) -> Result<(), crate::core::Failure> {
    use crate::core::Failure;
    if agent.is_holder() {
        return match crate::dispatch::structured::route(&w.history, agent, None)? {
            Some(direct) => direct.nudge(agent, text).await,
            None => Err(Failure::Rejected("no_steer".into(), "This session takes no messages.".into())),
        };
    }
    let sent = w.core.send_if_working(agent, text).await?;
    if sent.delivery.started == Some(false) {
        return Err(Failure::Rejected("not_working".into(), "The session did not take the message.".into()));
    }
    Ok(())
}

/// Runs one watchdog tick for all live bot main-chat sessions and sends any triggered mid-turn
/// steer to the backend that runs the session (`nudge_turn`).
pub(crate) async fn tick_and_steer(
    w: &Workspace,
    guard: &mut TurnGuard,
    core_id: &str,
    agents: &[Terminal],
    person_waiting_bots: &HashSet<String>,
) -> Vec<Steer> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let mut observations = w
        .history
        .db()
        .ok()
        .and_then(|db| {
            observe_bot_turns(&db, core_id, agents, person_waiting_bots, home.as_deref()).ok()
        })
        .unwrap_or_default();
    mark_browser_turns(&mut observations, &w.browser_boxes);
    let mut agy_preemptions = HashSet::new();
    for obs in &observations {
        if obs.working && obs.person_waiting
            && obs.turn_kind.is_background_outbox()
            && let Some(agent) = agents.iter().find(|agent| {
                agent.launch_key() == Some(obs.launch_key.as_str())
                    && crate::antigravity_agent::working(agent)
            })
        {
            agy_preemptions.insert(obs.launch_key.as_str());
            preempt_antigravity_background_turn(w, core_id, &obs.bot_id, agent).await;
        }
    }
    let mut steers = Vec::new();
    for (obs, steer) in guard.candidates(&observations, &w.drafts, crate::history::now()) {
        if agy_preemptions.contains(steer.launch_key.as_str()) {
            continue;
        }
        if let Some(terminal) = agents
            .iter()
            .find(|agent| agent.state == "live" && agent.launch_key() == Some(steer.launch_key.as_str()))
        {
            if steer.reason == NudgeReason::HumanPreemptBackground {
                if preempt_background_turn(w, core_id, terminal, Some(steer.turn_id)).await {
                    guard.delivered(obs, steer.reason);
                    steers.push(steer);
                }
                continue;
            }
            // Serialise with dispatch, then re-read Core and the journal. A quick
            // reply or a new turn may have landed while handling another bot.
            // A session that takes nothing during its turn is left alone.
            if !matches!(reach(w, terminal), Some(Reach::Typed | Reach::Nudge)) { continue; }
            let _gate = crate::task_turn(w, &terminal.address, terminal.created_ms).await;
            let Ok(mut live) = w.agents().await else { continue };
            crate::dispatch::structured::reconcile_holder(&w.history, &mut live);
            let Some(current) = live.iter().find(|agent| {
                agent.address == terminal.address && agent.created_ms == terminal.created_ms
                    && agent.launch_key() == terminal.launch_key() && agent.turn() == terminal.turn()
            }) else { continue };
            if !approval_clear(w, current) || !super::desk::effectively_working(w, current).await {
                continue;
            }
            let fresh = w.history.db().ok().and_then(|db| {
                let bot = super::one(&db, &steer.bot_id).ok()??;
                let mut rows =
                    observe_bots(&db, core_id, &[bot], &live, person_waiting_bots, home.as_deref())
                        .ok()?;
                mark_browser_turns(&mut rows, &w.browser_boxes);
                rows.pop()
            });
            // Internal only. Even a read, non-notifying bot_history notice appears in chat.
            if fresh.is_some_and(|current_obs| steer.still_applicable(&current_obs, &w.drafts))
                && !crate::antigravity_agent::reply_finished(&w.history, current)
                && nudge_turn(w, current, &steer.message).await.is_ok()
            {
                if steer.reason == NudgeReason::HumanWaitingOnHumanTurn
                    && let Ok(db) = w.history.db()
                {
                    mark_human_turn_nudged(&db, steer.turn_id);
                }
                guard.delivered(obs, steer.reason);
                steers.push(steer);
            }
        }
    }
    steers
}

const AGY_PREEMPT_GRACE: std::time::Duration = std::time::Duration::from_secs(4);
const AGY_PREEMPT_STEER: &str = "[From SwarmHub] Human waiting. Wrap up this turn now.";

/// The caller holds the terminal task gate while validating the pending request and recording the result.
#[cfg(test)]
pub(crate) async fn interrupt_fast_desk_turn(
    w: &Workspace,
    core_id: &str,
    original: &Terminal,
    active_task: i64,
    pending: crate::fast_desk::PendingAction<'_>,
) -> bool {
    let Ok(current) = w.core.agent(&original.address, original.created_ms).await else {
        return false;
    };
    if current.launch_key() != original.launch_key()
        || current.turn() != original.turn()
        || current.require_live().is_err()
        || !approval_clear(w, &current)
        || !current.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "working" | "running"))
        || !w.history.reader().is_ok_and(|db| {
            active_turn_kind(&db, core_id, &current.address, current.created_ms, current.launch_key())
                .is_ok_and(|(task, _, _)| task == active_task)
                && pending.waiting(&db).unwrap_or(false)
        })
    {
        return false;
    }
    if crate::antigravity_agent::working(&current) {
        return w.core.escape_antigravity(&current).await.is_ok();
    }
    if current.uses_opencode_api() {
        match crate::opencode_agent::follow_up::interrupt(w.history.file(), &current).await {
            Ok(Some(stopped)) => return stopped,
            Ok(None) => {}
            Err(_) => return false,
        }
    }
    // The stop key would answer an open dialog.
    if w.core.dialog_open(&current).await {
        return false;
    }
    w.core.interrupt(&current).await.is_ok_and(|outcome| outcome == "stopped")
}

/// Re-read the FIFO head under the turn gate, including at the delayed Escape.
/// A cancelled waiter, a different Core or a replaced launch cannot authorize a yield.
pub(super) fn due_waiter(
    db: &Connection, core: &str, bot: &str, agent: &Terminal,
) -> rusqlite::Result<Option<(i64, i64)>> {
    let Some(key) = agent.launch_key() else { return Ok(None) };
    due_waiter_for_launch(db, core, bot, agent, key)
}

fn due_human_waiter_turn(
    db: &Connection, core: &str, bot: &str, agent: &Terminal,
) -> rusqlite::Result<Option<(i64, i64, i64)>> {
    let Some(key) = agent.launch_key() else { return Ok(None) };
    let head = db.query_row(
        "SELECT p.task,p.created_at_ms,p.bot_message FROM person_pending p
         JOIN bots b ON b.id=p.bot
         WHERE p.id=(SELECT min(id) FROM person_pending WHERE bot=?1 AND state IN ('pending','delivering'))
           AND p.state='pending' AND p.preempt_after_ms<=?2 AND b.removed_ms IS NULL AND NOT b.sleeping
           AND p.core_id IN ('',?3)
           AND (p.bot_message OR p.address='' OR (p.address=?4 AND p.created_ms=?5))",
        params![bot, crate::history::now(), core, agent.address, agent.created_ms],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)),
    ).optional()?;
    let Some((task, at, durable)) = head else { return Ok(None) };
    if durable && (super::completions::owner_launch(db, core, key, bot)?.is_none()
        || !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM journal WHERE launch_key=?1 AND address=?2 AND created_ms=?3)",
            params![key, agent.address, agent.created_ms], |r| r.get::<_, bool>(0))?)
    {
        return Ok(None);
    }
    let (turn_id, started_ms, kind) =
        active_turn_kind(db, core, &agent.address, agent.created_ms, Some(key))?;
    if turn_id <= 0
        || kind.is_background_outbox()
        || is_human_turn_already_nudged(db, turn_id)
        || active_turn_replied(db, key, turn_id, started_ms)?
    {
        return Ok(None);
    }
    Ok(Some((task, at, turn_id)))
}

/// Like `due_waiter`, but matches only when the active turn is an un-nudged, non-background human
/// turn so a newly arrived non-`queue_only` human message can nudge an active human turn at 0s
/// without churning on background turns or already-nudged turns.
pub(super) fn due_human_waiter(
    db: &Connection, core: &str, bot: &str, agent: &Terminal,
) -> rusqlite::Result<Option<(i64, i64)>> {
    Ok(due_human_waiter_turn(db, core, bot, agent)?.map(|(task, at, _)| (task, at)))
}

fn due_waiter_for_launch(
    db: &Connection, core: &str, bot: &str, agent: &Terminal, key: &str,
) -> rusqlite::Result<Option<(i64, i64)>> {
    let head = db.query_row(
        "SELECT p.task,p.created_at_ms,p.bot_message FROM person_pending p
         JOIN bots b ON b.id=p.bot
         WHERE p.id=(SELECT min(id) FROM person_pending WHERE bot=?1 AND state IN ('pending','delivering'))
           AND p.state='pending' AND p.preempt_after_ms<=?2 AND b.removed_ms IS NULL AND NOT b.sleeping
           AND p.core_id IN ('',?3)
           AND (p.bot_message OR p.address='' OR (p.address=?4 AND p.created_ms=?5))
           AND NOT EXISTS (SELECT 1 FROM session_active_task WHERE launch_key=?6 AND is_user=1)",
        params![bot, crate::history::now(), core, agent.address, agent.created_ms, key],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)),
    ).optional()?;
    let Some((task, at, durable)) = head else { return Ok(None) };
    if durable && (agent.launch_key() != Some(key)
        || super::completions::owner_launch(db, core, key, bot)?.is_none()
        || !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM journal WHERE launch_key=?1 AND address=?2 AND created_ms=?3)",
            params![key, agent.address, agent.created_ms], |r| r.get::<_, bool>(0))?)
    {
        return Ok(None);
    }
    Ok(Some((task, at)))
}

fn approval_clear(w: &Workspace, agent: &Terminal) -> bool {
    agent.launch_key().is_some_and(|key| matches!(w.approvals.waits_on(key), Ok(false)))
}

fn turn_dispatched_ms(
    db: &Connection,
    launch_key: &str,
    turn_id: i64,
    fallback_started_ms: i64,
) -> rusqlite::Result<i64> {
    Ok(db
        .query_row(
            "SELECT coalesce(d.dispatched_ms, a.dispatched_ms, w.first_task_ms, t.at_ms)
             FROM journal t
             LEFT JOIN session_active_task a ON a.launch_key=?1 AND a.task_id=t.id
             LEFT JOIN warm_launches w ON w.launch=t.id
             LEFT JOIN antigravity_dispatches d ON d.task=t.id AND d.launch=?1
             WHERE t.id=?2",
            params![launch_key, turn_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(fallback_started_ms))
}

fn active_turn_replied(
    db: &Connection,
    launch_key: &str,
    turn_id: i64,
    started_ms: i64,
) -> rusqlite::Result<bool> {
    if turn_id <= 0 {
        return Ok(false);
    }
    if super::desk::latest_turn_replied(db, launch_key) {
        return Ok(true);
    }
    let dispatched_ms = turn_dispatched_ms(db, launch_key, turn_id, started_ms)?;
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM journal WHERE reply_for=?1 AND kind='reply'
             AND detail IS NOT 'fast_desk' AND detail IS NOT 'quota_choice'
             AND id>?2 AND (at_ms>=?3 OR reply_to_id=?2))",
        params![launch_key, turn_id, dispatched_ms],
        |r| r.get::<_, bool>(0),
    )
}

fn interruptible_agy_turn(
    db: &Connection,
    core_id: &str,
    bot_id: &str,
    agent: &Terminal,
) -> rusqlite::Result<Option<(i64, ActiveTurnKind)>> {
    let Some(key) = agent.launch_key() else {
        return Ok(None);
    };
    if !crate::antigravity_agent::working(agent) {
        return Ok(None);
    }
    interruptible_turn(db, core_id, bot_id, agent, key)
}

/// The background turn of `agent` that may be stopped for the person waiting behind it. The caller knows that it runs.
fn interruptible_turn(
    db: &Connection,
    core_id: &str,
    bot_id: &str,
    agent: &Terminal,
    key: &str,
) -> rusqlite::Result<Option<(i64, ActiveTurnKind)>> {
    if due_waiter(db, core_id, bot_id, agent)?.is_none() {
        return Ok(None);
    }
    let (id, started_ms, kind) =
        active_turn_kind(db, core_id, &agent.address, agent.created_ms, Some(key))?;
    if id <= 0 || !kind.is_background_outbox() {
        return Ok(None);
    }
    if active_turn_replied(db, key, id, started_ms)? {
        return Ok(None);
    }
    let person_steered = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key=?1)",
        [format!("person_steered:{id}")],
        |row| row.get::<_, bool>(0),
    )?;
    Ok((!person_steered).then_some((id, kind)))
}

fn claim_agy_preemption(db: &Connection, turn_id: i64) -> rusqlite::Result<bool> {
    db.execute(
        "INSERT OR IGNORE INTO bot_state(key, value) VALUES (?1, '1')",
        [format!("agy_preempt:{turn_id}")],
    )
    .map(|changed| changed == 1)
}

pub(crate) async fn preempt_antigravity_background_turn(
    w: &Workspace,
    core_id: &str,
    bot_id: &str,
    agent: &Terminal,
) {
    if !matches!(crate::dispatch::structured::route(&w.history, agent, None), Ok(None)) { return; }
    let gate = crate::task_turn(w, &agent.address, agent.created_ms).await;
    let Ok(current) = w.core.agent(&agent.address, agent.created_ms).await else {
        return;
    };
    if current.launch_key() != agent.launch_key() || current.turn() != agent.turn() || !approval_clear(w, &current) {
        return;
    }
    let precheck_ok = w.history.reader().is_ok_and(|db| {
        matches!(interruptible_agy_turn(&db, core_id, bot_id, &current), Ok(Some(_)))
    });
    if !precheck_ok
        || crate::antigravity_agent::reply_finished(&w.history, &current)
        || !super::desk::effectively_working(w, &current).await
    {
        return;
    }
    let (turn_id, message, waiting_since) = {
        let Ok(db) = w.history.db() else {
            return;
        };
        let Ok(Some((turn_id, _))) = interruptible_agy_turn(&db, core_id, bot_id, &current) else {
            return;
        };
        if !claim_agy_preemption(&db, turn_id).unwrap_or(false) {
            return;
        }
        let message = (!is_turn_already_preempted(&db, turn_id)).then_some(AGY_PREEMPT_STEER);
        let waiting_since = due_waiter(&db, core_id, bot_id, &current).ok().flatten().map(|(_, at)| at);
        (turn_id, message, waiting_since)
    };
    let waited = waiting_since.map_or(0, |at| crate::history::now().saturating_sub(at).max(0) as u64);
    let deadline = tokio::time::Instant::now()
        + AGY_PREEMPT_GRACE.saturating_sub(
            std::time::Duration::from_millis(waited).min(crate::fast_desk::BUSY_TRIAGE_TIMEOUT),
        );
    if let Some(message) = message
        && w.core.send_if_working(&current, message).await.is_ok()
        && let Ok(db) = w.history.db()
    {
        mark_turn_preempted(&db, turn_id);
    }
    drop(gate);

    let (w, core_id, bot_id) = (w.clone(), core_id.to_owned(), bot_id.to_owned());
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        finish_agy_preemption(&w, &core_id, &bot_id, &current, turn_id, message).await;
    });
}

async fn finish_agy_preemption(
    w: &Workspace,
    core_id: &str,
    bot_id: &str,
    original: &Terminal,
    turn_id: i64,
    message: Option<&str>,
) {
    let _gate = crate::task_turn(w, &original.address, original.created_ms).await;
    if !w.core.identify().await.is_ok_and(|hello| {
        hello.core.id == core_id && hello.supports("terminal.keys")
    }) {
        return;
    }
    let Ok(current) = w.core.agent(&original.address, original.created_ms).await else {
        return;
    };
    if current.launch_key() != original.launch_key() || current.turn() != original.turn() || !approval_clear(w, &current) {
        return;
    }
    let still_waiting = || {
        w.history.db().is_ok_and(|db| {
            matches!(interruptible_agy_turn(&db, core_id, bot_id, &current), Ok(Some((id, _))) if id == turn_id)
        })
    };
    let should_escape = if !still_waiting() {
        false
    } else if !super::desk::effectively_working(w, &current).await {
        super::desk::kick();
        false
    } else {
        // Recheck DB after reading the terminal screen in case the reply landed meanwhile.
        still_waiting()
    };
    if should_escape {
        let escaped = w.core.escape_antigravity(&current).await;
        if matches!(escaped, Ok(()) | Err(crate::core::Failure::Uncertain))
            && let Some(message) = message
        {
            w.core.clear_interrupted_antigravity_steer(&current, message).await;
        }
        super::desk::kick();
    }
}

static PENDING_HELD_INTERRUPTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<(std::path::PathBuf, i64)>>,
> = std::sync::LazyLock::new(Default::default);

struct PendingHeldInterrupt(std::path::PathBuf, i64);

impl PendingHeldInterrupt {
    fn claim(history: &crate::history::History, turn_id: i64) -> Option<Self> {
        let key = (history.file().to_owned(), turn_id);
        let mut set = PENDING_HELD_INTERRUPTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.insert(key.clone()).then_some(Self(key.0, key.1))
    }
}

impl Drop for PendingHeldInterrupt {
    fn drop(&mut self) {
        let mut set = PENDING_HELD_INTERRUPTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.remove(&(self.0.clone(), self.1));
    }
}

/// Stops a background turn in the holder that cannot be told to wrap up. It had the same grace as an Antigravity
/// turn in Core. Everything is read again under the turn gate: the turn, its approvals and the person who waits.
/// `bg_preempt_state_key(turn_id)` is only recorded in SQLite once `interrupt_turn` succeeds, so errors, approvals,
/// or a restart during grace leave preemption retryable.
async fn stop_held_background_turn(
    w: &Workspace,
    core_id: &str,
    bot_id: &str,
    original: &Terminal,
    turn_id: i64,
) {
    let _gate = crate::task_turn(w, &original.address, original.created_ms).await;
    let Ok(current) = w.refresh_agent(original).await else { return };
    let Some(key) = current.launch_key().filter(|key| Some(*key) == original.launch_key()) else { return };
    if current.require_live().is_err() || !approval_clear(w, &current) {
        return;
    }
    if !reports_work(w, &current) {
        super::desk::kick();
        return;
    }
    let still_waiting = w.history.db().is_ok_and(|db| {
        let already_marked: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key IN (?1,?2,?3))",
                params![
                    bg_preempt_state_key(turn_id),
                    format!("person_steered:{turn_id}"),
                    format!("agy_preempt:{turn_id}"),
                ],
                |r| r.get(0),
            )
            .unwrap_or(true);
        !already_marked
            && matches!(interruptible_turn(&db, core_id, bot_id, &current, key), Ok(Some((id, _))) if id == turn_id)
    });
    if !still_waiting {
        return;
    }
    if let Ok(Some(direct)) = crate::dispatch::structured::route(&w.history, &current, None) {
        use crate::dispatch::TurnTransport;
        match direct.interrupt_turn(&current).await {
            Ok(_) => {
                if let Ok(db) = w.history.db() {
                    let _ = db.execute(
                        "INSERT OR IGNORE INTO bot_state(key,value) SELECT ?1,'1'
                         WHERE NOT EXISTS(SELECT 1 FROM bot_state WHERE key IN (?2,?3))",
                        params![
                            bg_preempt_state_key(turn_id),
                            format!("person_steered:{turn_id}"),
                            format!("agy_preempt:{turn_id}"),
                        ],
                    );
                }
            }
            Err(error) => {
                eprintln!("Could not stop a background turn for a waiting person: {error:?}");
            }
        }
    }
    super::desk::kick();
}

/// How long the model has to rest after its reply before the rest of the turn is ended for a waiting person.
const ANSWERED_REST_PERSON: std::time::Duration = std::time::Duration::from_secs(5);
/// The same for any other message. The background tasks of the turn may end with it, so they get time to finish.
const ANSWERED_REST_OTHER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Antigravity ends an ACP turn only when the background tasks that it started have ended as well, and some never do.
/// The reply is saved long before, but the session takes no message until then (#todo-8491). For every such session
/// with a message that waits, this ends the turn. It goes on beside the watch.
pub(crate) fn release_answered_turns(w: &Workspace, agents: &[Terminal]) {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else { return };
    for agent in agents {
        let held = agent.require_live().is_ok()
            && held_acp_turn(w, agent).is_some()
            && w.history.reader().is_ok_and(|db| matches!(rest_for_waiting(&db, agent), Ok(Some(_))));
        if held {
            let (w, agent, home) = (w.clone(), agent.clone(), home.clone());
            tokio::spawn(async move { release_answered_turn(&w, &agent, &home).await });
        }
    }
}

/// The message whose turn holds an ACP session.
fn held_acp_turn(w: &Workspace, agent: &Terminal) -> Option<(String, i64)> {
    let direct = crate::dispatch::structured::route(&w.history, agent, None).ok()??;
    if direct.protocol != crate::dispatch::structured::Protocol::Acp {
        return None;
    }
    direct.held_by(agent).ok()?
}

/// How long the model has to rest before its turn is ended for what waits. `None` when nothing waits for the session.
fn rest_for_waiting(db: &Connection, agent: &Terminal) -> rusqlite::Result<Option<std::time::Duration>> {
    let bot = match agent.launch_key().map(|key| super::of_launch(db, key)).transpose()? {
        Some(super::Who::Bot(bot)) => Some(bot.id),
        _ => None,
    };
    let (person, other): (bool, bool) = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM person_pending
                    WHERE state='pending' AND (bot=?1 OR (address=?2 AND created_ms=?3))),
                EXISTS(SELECT 1 FROM bot_outbox
                    WHERE state='pending' AND bot=?1 AND give_up_ms>?4 AND retry_after_ms<=?4)",
        params![bot, agent.address, agent.created_ms, crate::history::now()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(if person {
        Some(ANSWERED_REST_PERSON)
    } else {
        other.then_some(ANSWERED_REST_OTHER)
    })
}

/// Frees one session for the message that waits for it. The wrapper of the session decides: only it knows whether a
/// turn runs, and it takes no message before that one has ended, whatever the journal says. So the journal alone is
/// never changed here. A turn that runs is ended only when its reply is saved and the model rests. The live draft says
/// nothing about that: the wrapper shows it until the end of the turn. True when the session was freed.
pub(crate) async fn release_answered_turn(w: &Workspace, original: &Terminal, home: &Path) -> bool {
    let Some((logical, task)) = held_acp_turn(w, original) else { return false };
    let Some(_pending) = PendingHeldInterrupt::claim(&w.history, task) else { return false };
    let _gate = crate::task_turn(w, &original.address, original.created_ms).await;
    let Ok(current) = w.refresh_agent(original).await else { return false };
    if current.launch_key() != original.launch_key()
        || current.require_live().is_err()
        || !approval_clear(w, &current)
        || held_acp_turn(w, &current).is_none_or(|(held, _)| held != logical)
    {
        return false;
    }
    let Ok(Some(direct)) = crate::dispatch::structured::route(&w.history, &current, None) else { return false };
    let mut freed = direct.settle(&current, &logical).await.unwrap_or(false);
    if !freed {
        let wait = w.history.reader().ok().and_then(|db| rest_for_waiting(&db, &current).ok().flatten());
        let rested = match (direct.answered(&logical), direct.endpoint(&current)) {
            (Ok(Some(since)), Ok((_, conversation))) => {
                crate::antigravity_agent::resting(&w.history, &current, &conversation, since, home)
            }
            _ => None,
        };
        let due = wait.zip(rested).is_some_and(|(wait, rested)| rested >= wait);
        if !due {
            return false;
        }
        freed = direct.stop(&current, &logical).await.unwrap_or(false);
    }
    if freed {
        eprintln!("Freed session {} from the answered turn {logical} for a waiting message.", current.address);
        super::desk::kick();
    }
    freed
}

/// Immediately injects a high-priority preemption steer (`nudge_turn`) when a human
/// message arrives while the bot is mid-turn on background work. A holder session that takes nothing
/// during a turn is stopped instead, after `AGY_PREEMPT_GRACE`.
/// No-ops on human-initiated turns, non-working agents, or already-preempted
/// turns. Returns `true` when a preemption steer was sent or the stop is due.
pub(crate) async fn preempt_background_turn_if_working(
    w: &Workspace,
    core_id: &str,
    agent: &Terminal,
) -> bool {
    preempt_background_turn(w, core_id, agent, None).await
}

async fn preempt_background_turn(
    w: &Workspace,
    core_id: &str,
    agent: &Terminal,
    expected_turn: Option<i64>,
) -> bool {
    let Some(reach) = reach(w, agent).filter(|_| agent.require_live().is_ok()) else { return false };
    if !reports_work(w, agent) {
        return false;
    }
    let turn = crate::task_turn(w, &agent.address, agent.created_ms).await;
    let Ok(current) = w.refresh_agent(agent).await else { return false };
    if current.launch_key() != agent.launch_key() || current.turn() != agent.turn()
        || !reports_work(w, &current)
        || !super::desk::effectively_working(w, &current).await
        || crate::antigravity_agent::reply_finished(&w.history, &current)
    {
        return false;
    }
    let is_interrupt = reach == Reach::Interrupt;
    let (message, bot_id, turn_id, waiting_since, pending_interrupt) = {
        let Ok(db) = w.history.db() else { return false };
        // Legacy Core can omit the label. Permit a nudge only for a unique journal
        // incarnation and a session-bound waiter. Never use this fallback for Escape.
        let saved: Option<String>;
        let key = if let Some(key) = current.launch_key() {
            key
        } else {
            saved = db.query_row(
                "SELECT CASE WHEN count(*)=1 THEN min(launch_key) END FROM journal
                 WHERE core_id=?1 AND address=?2 AND created_ms=?3 AND launch_key IS NOT NULL",
                params![core_id, current.address, current.created_ms], |r| r.get(0),
            ).ok().flatten();
            let Some(key) = saved.as_deref() else { return false };
            key
        };
        if w.approvals.waits_on(key).unwrap_or(true) { return false; }
        let Ok(super::Who::Bot(bot)) = super::of_launch(&db, key) else { return false };
        let Ok(Some((_, waiting_since))) = due_waiter_for_launch(&db, core_id, &bot.id, &current, key) else {
            return false;
        };
        let Ok((turn_id, started_ms, kind)) = active_turn_kind(
            &db, core_id, &current.address, current.created_ms, Some(key),
        ) else { return false };
        let Ok(false) = active_turn_replied(&db, key, turn_id, started_ms) else {
            return false;
        };
        let Some(message) = preemption_steer_message(kind) else { return false };
        if expected_turn.is_some_and(|expected| expected != turn_id) {
            return false;
        }
        let pending_interrupt = if is_interrupt {
            // Do not permanently mark SQLite before AGY_PREEMPT_GRACE completes and interrupt_turn succeeds.
            let already_marked: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM bot_state WHERE key IN (?1,?2,?3))",
                    params![
                        bg_preempt_state_key(turn_id),
                        format!("person_steered:{turn_id}"),
                        format!("agy_preempt:{turn_id}"),
                    ],
                    |r| r.get(0),
                )
                .unwrap_or(true);
            if already_marked {
                return false;
            }
            let Some(guard) = PendingHeldInterrupt::claim(&w.history, turn_id) else {
                return false;
            };
            Some(guard)
        } else {
            // Claim before the RPC. A timeout or crash after the write cannot prove
            // non-delivery, so never retry that signal on this turn.
            if db.execute(
                "INSERT OR IGNORE INTO bot_state(key,value) SELECT ?1,'1'
                 WHERE NOT EXISTS(SELECT 1 FROM bot_state WHERE key IN (?2,?3))",
                params![bg_preempt_state_key(turn_id), format!("person_steered:{turn_id}"),
                        format!("agy_preempt:{turn_id}")],
            ).ok() != Some(1) {
                return false;
            }
            None
        };
        (message, bot.id, turn_id, waiting_since, pending_interrupt)
    };
    if !is_interrupt {
        return nudge_turn(w, &current, message).await.is_ok();
    }
    let Some(pending_interrupt) = pending_interrupt else { return false };
    drop(turn);
    let waited = crate::history::now().saturating_sub(waiting_since).max(0) as u64;
    let deadline = tokio::time::Instant::now()
        + AGY_PREEMPT_GRACE.saturating_sub(
            std::time::Duration::from_millis(waited).min(crate::fast_desk::BUSY_TRIAGE_TIMEOUT),
        );
    let (w, core_id) = (w.clone(), core_id.to_owned());
    tokio::spawn(async move {
        let _pending = pending_interrupt;
        tokio::time::sleep_until(deadline).await;
        stop_held_background_turn(&w, &core_id, &bot_id, &current, turn_id).await;
    });
    true
}

/// Immediately nudges an active human turn on `desk::kick()` (0s) when a non-`queue_only`
/// human message arrives behind it, rate-limited once per active `turn_id` in `bot_state`.
/// Never kills or Escapes a human turn; only sends `HUMAN_WAITING_ON_HUMAN_TURN_STEER`.
pub(crate) async fn nudge_human_turn_if_working(
    w: &Workspace,
    core_id: &str,
    bot_id: &str,
    agent: &Terminal,
) -> bool {
    if agent.require_live().is_err()
        || !matches!(reach(w, agent), Some(Reach::Typed | Reach::Nudge))
        || !reports_work(w, agent)
    {
        return false;
    }
    let _turn = crate::task_turn(w, &agent.address, agent.created_ms).await;
    let Ok(current) = w.refresh_agent(agent).await else { return false };
    if current.launch_key() != agent.launch_key()
        || current.turn() != agent.turn()
        || !approval_clear(w, &current)
        || !reports_work(w, &current)
        || !super::desk::effectively_working(w, &current).await
        || crate::antigravity_agent::reply_finished(&w.history, &current)
    {
        return false;
    }
    let Some(turn_id) = w.history.reader().ok().and_then(|db| {
        due_human_waiter_turn(&db, core_id, bot_id, &current)
            .ok()
            .flatten()
            .map(|(_, _, turn_id)| turn_id)
    }) else {
        return false;
    };
    let sent = nudge_turn(w, &current, HUMAN_WAITING_ON_HUMAN_TURN_STEER).await.is_ok();
    if sent && let Ok(db) = w.history.db() {
        mark_human_turn_nudged(&db, turn_id);
    }
    sent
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
            is_main_bot: true,
            launch_key: MAIN_KEY.into(),
            turn_id: 10,
            started_ms,
            working: true,
            background_outbox: false,
            turn_kind: ActiveTurnKind::Human,
            already_preempted: false,
            already_human_nudged: false,
            person_waiting: false,
            person_queued: false,
            active_helpers: 0,
            delegated: false,
            helpers_enabled: true,
            transcript_running: Some(true),
            turn_tool_calls: 0,
            context_tokens: 0,
            large_window: false,
            active_native_children: false,
            consecutive_polls: 0,
            browser_active: false,
        }
    }

    #[test]
    fn an_answered_turn_gives_way_only_to_what_waits_and_sooner_to_a_person() {
        use crate::bots::testing;
        let (_scratch, history) = testing::journal(&["Alpha", "Beta"]);
        let key = testing::session(&history, "Alpha", "t91");
        let (alpha, beta) = (testing::bot(&history, "Alpha"), testing::bot(&history, "Beta"));
        let agent: Terminal = serde_json::from_value(json!({
            "address": "t91", "created_ms": 42, "state": "live", "name": alpha.agent_name,
            "labels": {"swarmhub.launch": key},
        }))
        .unwrap();
        let db = history.db().unwrap();
        let now = crate::history::now();
        let checkin = |bot: &str| {
            db.execute(
                "INSERT INTO bot_outbox(bot,cause,text,state,created_ms,give_up_ms,retry_after_ms)
                 VALUES(?1,'checkin','Look at the build','pending',?2,?2+600000,0)",
                params![bot, now],
            )
            .unwrap();
        };
        checkin(&beta.id);
        assert_eq!(rest_for_waiting(&db, &agent).unwrap(), None, "it waits for another bot");
        checkin(&alpha.id);
        assert_eq!(rest_for_waiting(&db, &agent).unwrap(), Some(ANSWERED_REST_OTHER));
        db.execute(
            "INSERT INTO journal(core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
             VALUES('core','t91',42,?1,'task','pending','Are you there?',?2,'user')",
            params![alpha.agent_name, now],
        )
        .unwrap();
        db.execute(
            "INSERT INTO person_pending(bot,core_id,address,created_ms,task,prompt,created_at_ms)
             VALUES(?1,'core','t91',42,?2,'Are you there?',?3)",
            params![alpha.id, db.last_insert_rowid(), now],
        )
        .unwrap();
        assert_eq!(rest_for_waiting(&db, &agent).unwrap(), Some(ANSWERED_REST_PERSON));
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
    fn background_outbox_turn_over_5s_with_person_waiting_nudges_once() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();

        let mut bg = base_obs(now - 4_000);
        bg.background_outbox = true;
        bg.person_waiting = true;
        // Even with an active helper, a background turn blocking a waiting person is nudged after 5s.
        bg.active_helpers = 1;
        assert!(guard.tick(&[bg.clone()], &drafts, now).is_empty());

        // At 5s elapsed (now + 1_000), nudge fires once.
        let fired = guard.tick(&[bg.clone()], &drafts, now + 1_000);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].reason, NudgeReason::BackgroundPersonWaiting);
        assert_eq!(fired[0].message, PERSON_WAITING_NUDGE);

        // Second tick on same turn is rate-limited.
        assert!(guard.tick(&[bg], &drafts, now + 30_000).is_empty());
    }

    #[test]
    fn waiting_person_still_needs_a_steer_without_tools_or_offload_capacity() {
        let drafts = Drafts::default();
        let mut bg = base_obs(1000);
        bg.turn_kind = ActiveTurnKind::Checkin;
        bg.already_preempted = true;
        bg.background_outbox = true;
        bg.person_waiting = true;
        bg.transcript_running = Some(false);
        bg.helpers_enabled = false;
        // The desk already claimed this turn. A fresh watchdog must not send a second yield.
        assert!(TurnGuard::new().tick(&[bg.clone()], &drafts, 16_000).is_empty());
        bg.already_preempted = false;
        let steers = TurnGuard::new().tick(&[bg.clone()], &drafts, 16_000);
        assert_eq!(steers[0].reason, NudgeReason::HumanPreemptBackground);
        assert!(steers[0].still_applicable(&bg, &drafts));
        bg.person_waiting = false;
        assert!(!steers[0].still_applicable(&bg, &drafts));
        bg.person_waiting = true;
        bg.background_outbox = false;
        assert!(!steers[0].still_applicable(&bg, &drafts));
    }

    #[test]
    fn person_waiting_nudge_requires_both_background_outbox_and_person_waiting() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();

        // Explicit queue_only follow-up under 5s on a human turn does not fire either nudge.
        let mut young_queued_turn = base_obs(now - 4_000);
        young_queued_turn.turn_id = 10;
        young_queued_turn.background_outbox = false;
        young_queued_turn.person_waiting = false;
        young_queued_turn.person_queued = true;
        assert!(guard.tick(&[young_queued_turn.clone()], &drafts, now).is_empty());

        // At 5s elapsed, queue_only follow-up fires HumanWaitingOnHumanTurn (never BackgroundPersonWaiting).
        let queued_steers = guard.tick(&[young_queued_turn], &drafts, now + 1_000);
        assert_eq!(queued_steers.len(), 1);
        assert_eq!(queued_steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);

        // Normal (non-queue_only) human message behind a young human turn fires HumanWaitingOnHumanTurn at 0s,
        // never BackgroundPersonWaiting, and respects persisted `already_human_nudged`.
        let mut direct_turn = base_obs(now - 500);
        direct_turn.turn_id = 12;
        direct_turn.background_outbox = false;
        direct_turn.person_waiting = true;
        direct_turn.already_human_nudged = true;
        assert!(guard.tick(&[direct_turn.clone()], &drafts, now).is_empty());
        direct_turn.already_human_nudged = false;
        let steers = guard.tick(&[direct_turn], &drafts, now);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);

        let mut bg_no_person = base_obs(now - 30_000);
        bg_no_person.turn_id = 11;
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
    fn same_dispatch_survives_idle_and_missing_snapshots_without_repeating_warnings() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let mut obs = base_obs(1000);
        obs.turn_tool_calls = MAIN_SOFT_TOOL_CALLS;
        let mut tick = |obs: &Observation| guard.tick(std::slice::from_ref(obs), &drafts, 2000);
        assert_eq!(tick(&obs)[0].reason, NudgeReason::MarathonSoftWarn);
        obs.working = false;
        assert!(tick(&obs).is_empty());
        obs.working = true;
        assert!(tick(&obs).is_empty(), "idle snapshot rearmed soft warning");
        obs.turn_tool_calls = MAIN_CEILING_TOOL_CALLS;
        assert_eq!(tick(&obs)[0].reason, NudgeReason::MarathonCeiling);
        assert!(guard.tick(&[], &drafts, 2100).is_empty());
        assert!(guard.tick(std::slice::from_ref(&obs), &drafts, 2200).is_empty(),
            "missing snapshot rearmed ceiling");
        obs.turn_id += 1;
        obs.started_ms = 2300;
        assert_eq!(guard.tick(&[obs], &drafts, 2400)[0].reason, NudgeReason::MarathonCeiling);
    }

    #[test]
    fn marathon_soft_and_ceiling_thresholds_dedupe_escalate_and_reset_on_new_turn() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();

        // Specialist bot (Infra): just below every soft threshold -> no steer.
        let mut specialist = base_obs(now);
        specialist.bot_id = "infra-bot".into();
        specialist.is_main_bot = false;
        specialist.turn_tool_calls = MAIN_SOFT_TOOL_CALLS - 1;
        specialist.context_tokens = MAIN_SOFT_CONTEXT_TOKENS - 1;
        specialist.consecutive_polls = MAIN_SOFT_CONSECUTIVE_POLLS - 1;
        drafts.apply_tool(tool_frame(MAIN_KEY, "bash", "c1"));
        assert!(
            guard.tick(&[specialist.clone()], &drafts, now).is_empty(),
            "specialist bots do not receive the 45s heavy-inline nudge below marathon thresholds"
        );

        // Hitting soft tool-call + context + poll thresholds -> MarathonSoftWarn once.
        specialist.turn_tool_calls = MAIN_SOFT_TOOL_CALLS;
        specialist.context_tokens = MAIN_SOFT_CONTEXT_TOKENS;
        specialist.consecutive_polls = MAIN_SOFT_CONSECUTIVE_POLLS;
        let soft = guard.tick(&[specialist.clone()], &drafts, now + 1_000);
        assert_eq!(soft.len(), 1);
        assert_eq!(soft[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(soft[0].message.starts_with(MARATHON_STEER_PREFIX));
        assert!(soft[0].message.contains("8 tool calls in this turn"));
        assert!(soft[0].message.contains("180k context tokens"));
        assert!(soft[0].message.contains("6 consecutive poll calls"));
        assert!(soft[0].message.contains("--worktree"));

        // Second tick at soft level is deduped.
        specialist.turn_tool_calls = MAIN_CEILING_TOOL_CALLS - 1;
        assert!(guard.tick(&[specialist.clone()], &drafts, now + 5_000).is_empty());

        // Escalating to ceiling -> MarathonCeiling fires once.
        specialist.turn_tool_calls = MAIN_CEILING_TOOL_CALLS;
        specialist.context_tokens = MAIN_CEILING_CONTEXT_TOKENS;
        specialist.consecutive_polls = MAIN_CEILING_CONSECUTIVE_POLLS;
        let ceiling = guard.tick(&[specialist.clone()], &drafts, now + 10_000);
        assert_eq!(ceiling.len(), 1);
        assert_eq!(ceiling[0].reason, NudgeReason::MarathonCeiling);
        assert!(ceiling[0].message.starts_with(MARATHON_STEER_PREFIX));
        assert!(ceiling[0].message.contains("28/28 tool calls in this turn"));
        assert!(ceiling[0].message.contains("220k/220k context tokens"));
        assert!(ceiling[0].message.contains("12/12 consecutive poll calls"));

        // Further ticks at ceiling are deduped on the same turn.
        specialist.turn_tool_calls = 90;
        assert!(guard.tick(&[specialist.clone()], &drafts, now + 20_000).is_empty());

        // A new turn_id resets both soft and ceiling rate limits.
        specialist.turn_id = 11;
        specialist.turn_tool_calls = MAIN_SOFT_TOOL_CALLS;
        specialist.context_tokens = 40_000;
        specialist.consecutive_polls = 0;
        let next = guard.tick(&[specialist], &drafts, now + 25_000);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].reason, NudgeReason::MarathonSoftWarn);
        assert_eq!(next[0].turn_id, 11);
    }

    #[test]
    fn marathon_elapsed_threshold_tighter_for_human_turns_and_skips_early_soft_nudge_on_unattended_background() {
        let drafts = Drafts::default();
        drafts.apply_tool(tool_frame(MAIN_KEY, "bash", "c1"));

        // Human turn with 0 active helpers: >=2 tool calls triggers at 20s (not 19.999s).
        let mut human_two = base_obs(1_000);
        human_two.turn_tool_calls = 2;
        assert!(TurnGuard::new().tick(&[human_two.clone()], &drafts, 20_999).is_empty());
        let steers = TurnGuard::new().tick(&[human_two], &drafts, 21_000);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(steers[0].message.contains("2 tool calls after 20 seconds on a human turn"));
        assert!(steers[0].message.contains("Stop running inline web searches, scans, or multi-file reads"));
        assert!(steers[0].message.contains("reply to the person right now"));
        assert!(steers[0].message.contains("--worktree"));
        assert!(steers[0].message.contains("There is no automatic next turn"));
        assert!(steers[0].message.contains("continuing in the next turn"));

        // Human turn with 0 active helpers: >=1 tool call triggers at 25s (not 24.999s).
        let mut human_one = base_obs(1_000);
        human_one.turn_tool_calls = 1;
        assert!(TurnGuard::new().tick(&[human_one.clone()], &drafts, 25_999).is_empty());
        let steers = TurnGuard::new().tick(&[human_one], &drafts, 26_000);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(steers[0].message.contains("1 tool call after 25 seconds on a human turn"));
        assert!(steers[0].message.contains("reply to the person right now"));
        assert!(steers[0].message.contains("There is no automatic next turn"));

        // Human turn with 0 tool calls does not trigger the elapsed soft threshold at 25s.
        let human_zero = base_obs(1_000);
        assert!(TurnGuard::new().tick(&[human_zero], &drafts, 26_000).is_empty());

        // Unattended background/outbox turns (no human waiting or queued) do NOT fire the
        // early 45s elapsed soft guardrail or HeavyInlineTools nudge.
        for kind in [
            ActiveTurnKind::HelperWakeup,
            ActiveTurnKind::Checkin,
            ActiveTurnKind::OtherBackground,
        ] {
            let mut bg = base_obs(1_000);
            bg.background_outbox = true;
            bg.turn_kind = kind;
            bg.turn_tool_calls = 11;
            assert!(
                TurnGuard::new().tick(&[bg.clone()], &drafts, 181_000).is_empty(),
                "unattended kind={kind:?} must not fire early elapsed/8-call soft nudge"
            );

            // When a human message is queued behind the background turn, the 45s + >=3 tool calls
            // threshold still applies.
            bg.person_queued = true;
            bg.turn_tool_calls = 3;
            assert!(
                TurnGuard::new().tick(&[bg.clone()], &drafts, 45_999).is_empty(),
                "queued human on kind={kind:?} must wait until 45s"
            );
            let steers = TurnGuard::new().tick(&[bg.clone()], &drafts, 46_000);
            assert_eq!(steers.len(), 1);
            assert_eq!(steers[0].reason, NudgeReason::MarathonSoftWarn);
            assert!(steers[0].message.contains("3 tool calls after 45 seconds"));
            bg.turn_tool_calls = 2;
            assert!(
                TurnGuard::new().tick(&[bg], &drafts, 46_000).is_empty(),
                "queued human on kind={kind:?} requires >=3 tool calls at 45s"
            );
        }
    }

    /// Operator on a direct human order, `calls` tool calls in, with Browser Box calls among them.
    fn browser_obs(calls: u32) -> Observation {
        Observation {
            bot_id: "operator".into(),
            is_main_bot: false,
            turn_tool_calls: calls,
            browser_active: true,
            ..base_obs(1_000)
        }
    }

    #[test]
    fn a_browser_box_turn_is_not_cut_off_between_checkout_pages() {
        let drafts = Drafts::default();

        // The same turn without the browser gets the 20s guardrail, as before.
        let plain = Observation { browser_active: false, ..browser_obs(2) };
        let steers = TurnGuard::new().tick(&[plain], &drafts, 21_000);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(!steers[0].browser_turn);
        assert!(steers[0].message.contains("2 tool calls after 20 seconds on a human turn"));
        // It can reach a bot before its first browser call, so it says what it does not mean.
        assert!(steers[0].message.ends_with(BROWSER_STEPS_GO_ON));

        // One guard follows the whole checkout: past 20s/2 calls, 25s/1 call, 45s/3 calls and 8 calls.
        let mut guard = TurnGuard::new();
        for (calls, now) in [
            (1, 26_000),
            (2, 30_000),
            (3, 46_000),
            (MAIN_SOFT_TOOL_CALLS, 70_000),
            (15, 120_000),
            (BROWSER_SOFT_TOOL_CALLS - 1, 1_000 + BROWSER_SOFT_AGE_MS - 1),
        ] {
            assert!(
                guard.tick(&[browser_obs(calls)], &drafts, now).is_empty(),
                "{calls} calls at {now} ms"
            );
        }
        // A running helper of its own does not bring the 45s rule back.
        let with_helper = Observation { active_helpers: 1, ..browser_obs(5) };
        assert!(TurnGuard::new().tick(&[with_helper], &drafts, 60_000).is_empty());
    }

    #[test]
    fn the_main_bot_is_not_told_to_offload_a_running_browser_call() {
        let drafts = Drafts::default();
        let now = crate::history::now();
        // A browser call shows as a plain "Tool call", which counts as heavy inline work.
        drafts.apply_tool(tool_frame(MAIN_KEY, "mcp__swarmhub_browser__browser_click", "c1"));
        let plain = base_obs(now - HEAVY_INLINE_MS);
        let steers = TurnGuard::new().tick(&[plain.clone()], &drafts, now);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HeavyInlineTools);

        let browser = Observation { browser_active: true, ..plain };
        assert!(TurnGuard::new().tick(&[browser.clone()], &drafts, now).is_empty());
        // The first browser call can land between the tick and the send.
        assert!(!steers[0].still_applicable(&browser, &drafts));
    }

    #[test]
    fn a_browser_box_turn_still_has_a_safety_cap_with_its_own_wording() {
        let drafts = Drafts::default();
        let no_deferral = |message: &str| {
            assert!(message.starts_with(MARATHON_STEER_PREFIX), "{message}");
            assert!(!message.contains("helper start"), "{message}");
            assert!(!message.contains("reply to the person right now"), "{message}");
            assert!(!message.contains("schedule a check-in"), "{message}");
        };

        // By calls, whatever the age, on human and on background turns.
        let mut handoff = browser_obs(BROWSER_SOFT_TOOL_CALLS);
        handoff.background_outbox = true;
        handoff.turn_kind = ActiveTurnKind::OtherBackground;
        for obs in [browser_obs(BROWSER_SOFT_TOOL_CALLS), handoff.clone()] {
            let below = Observation { turn_tool_calls: BROWSER_SOFT_TOOL_CALLS - 1, ..obs.clone() };
            let mut guard = TurnGuard::new();
            assert!(guard.tick(&[below], &drafts, 60_000).is_empty());
            let soft = guard.tick(&[obs.clone()], &drafts, 61_000);
            assert_eq!(soft.len(), 1);
            assert_eq!(soft[0].reason, NudgeReason::MarathonSoftWarn);
            assert!(soft[0].browser_turn);
            assert!(soft[0].message.contains("25 tool calls in this turn (ceiling 28)"));
            assert!(soft[0].message.contains("purchase approval, 2FA or CAPTCHA"));
            assert!(soft[0].message.contains("Do not put a check-in between pages"));
            no_deferral(&soft[0].message);
            assert!(soft[0].still_applicable(&obs, &drafts));
            // Once per turn, then the ceiling of every turn.
            assert!(guard.tick(&[obs.clone()], &drafts, 62_000).is_empty());
            let ceiling = Observation { turn_tool_calls: MAIN_CEILING_TOOL_CALLS, ..obs };
            let hit = guard.tick(&[ceiling], &drafts, 63_000);
            assert_eq!(hit.len(), 1);
            assert_eq!(hit[0].reason, NudgeReason::MarathonCeiling);
            assert!(hit[0].message.contains("never one check-in per page"));
            no_deferral(&hit[0].message);
        }

        // By age on a human turn; an unattended background turn has no age limit, as before.
        let late = 1_000 + BROWSER_SOFT_AGE_MS;
        let aged = TurnGuard::new().tick(&[browser_obs(12)], &drafts, late);
        assert_eq!(aged.len(), 1);
        assert_eq!(aged[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(aged[0].message.contains("12 tool calls after 180 seconds in Browser Box"));
        no_deferral(&aged[0].message);
        handoff.turn_tool_calls = 12;
        assert!(TurnGuard::new().tick(&[handoff], &drafts, late).is_empty());
    }

    #[test]
    fn a_new_human_message_interrupts_a_browser_box_turn_at_once() {
        let drafts = Drafts::default();
        // Under every limit, and even between two tool calls.
        let mut waiting = browser_obs(1);
        waiting.person_waiting = true;
        waiting.transcript_running = Some(false);
        let mut guard = TurnGuard::new();
        let steers = guard.tick(&[waiting.clone()], &drafts, 1_500);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);
        assert_eq!(steers[0].message, HUMAN_WAITING_ON_HUMAN_TURN_STEER);
        assert!(steers[0].still_applicable(&waiting, &drafts));

        // A bot that clicks on regardless is back under the ordinary limits, without the helper advice.
        waiting.already_human_nudged = true;
        waiting.transcript_running = Some(true);
        waiting.turn_tool_calls = 2;
        let again = guard.tick(&[waiting.clone()], &drafts, 21_000);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(again[0].message.contains("2 tool calls after 20 seconds on a human turn"));
        assert!(!again[0].message.contains("helper start"));
        assert!(!again[0].message.contains("go on with those"));

        // An explicit follow-up waits its 5 seconds, then interrupts too.
        let mut queued = browser_obs(1);
        queued.person_queued = true;
        let mut guard = TurnGuard::new();
        assert!(guard.tick(&[queued.clone()], &drafts, 1_000 + HUMAN_WAITING_ON_HUMAN_TURN_MS - 1).is_empty());
        let steers = guard.tick(&[queued], &drafts, 1_000 + HUMAN_WAITING_ON_HUMAN_TURN_MS);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);

        // A browser turn from a peer's hand-off yields to the person as well.
        let mut handoff = browser_obs(4);
        handoff.background_outbox = true;
        handoff.turn_kind = ActiveTurnKind::OtherBackground;
        handoff.person_waiting = true;
        let steers = TurnGuard::new().tick(&[handoff], &drafts, 1_500);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanPreemptBackground);
    }

    #[test]
    fn a_soft_nudge_is_dropped_when_the_turn_became_a_browser_turn_or_a_person_wrote() {
        let drafts = Drafts::default();
        let browser = browser_obs(BROWSER_SOFT_TOOL_CALLS);
        let plain = Observation { browser_active: false, ..browser.clone() };
        let waiting = Observation { person_waiting: true, ..browser.clone() };
        let ordinary = TurnGuard::new().tick(&[plain.clone()], &drafts, 21_000).remove(0);
        assert!(ordinary.still_applicable(&plain, &drafts));
        assert!(!ordinary.still_applicable(&browser, &drafts));
        let capped = TurnGuard::new().tick(&[browser.clone()], &drafts, 21_000).remove(0);
        assert!(capped.still_applicable(&browser, &drafts));
        assert!(!capped.still_applicable(&waiting, &drafts), "the urgent steer goes first");
    }

    #[test]
    fn only_a_browser_call_of_the_same_session_in_this_turn_makes_a_browser_turn() {
        let boxes = crate::browser_box::Boxes::default();
        let active = |boxes: &crate::browser_box::Boxes, started_ms| {
            let mut rows = [base_obs(started_ms)];
            mark_browser_turns(&mut rows, boxes);
            rows[0].browser_active
        };
        assert!(!active(&boxes, 5_000));
        // A helper drives the browser with its own launch key.
        boxes.mark_browser_call("ffffffffffffffffffffffffffffffff", 6_000);
        assert!(!active(&boxes, 5_000));
        // A call of the turn before.
        boxes.mark_browser_call(MAIN_KEY, 4_999);
        assert!(!active(&boxes, 5_000));
        boxes.mark_browser_call(MAIN_KEY, 5_000);
        assert!(active(&boxes, 5_000));
        assert!(!active(&boxes, 0), "a turn without a known start is never one");
    }

    #[test]
    fn background_turns_skip_early_human_soft_limit_and_use_background_steer_copy() {
        let drafts = Drafts::default();
        let now = crate::history::now();

        // Operator executing a multi-step Browser Box handoff (`OtherBackground`, no human waiting).
        let mut bg = base_obs(now - 120_000);
        bg.bot_id = "operator".into();
        bg.is_main_bot = false;
        bg.background_outbox = true;
        bg.turn_kind = ActiveTurnKind::OtherBackground;
        bg.person_waiting = false;
        bg.person_queued = false;

        // 8..11 tool calls (and up to BACKGROUND_SOFT_TOOL_CALLS - 1) must NOT interrupt.
        let mut guard = TurnGuard::new();
        for calls in [8, 9, 10, 11, BACKGROUND_SOFT_TOOL_CALLS - 1] {
            bg.turn_tool_calls = calls;
            assert!(
                guard.tick(&[bg.clone()], &drafts, now).is_empty(),
                "OtherBackground with person_waiting=false must not fire at {calls} tool calls"
            );
        }

        // If a human message arrives mid-turn (`person_waiting == true`), preemption fires immediately.
        let mut preempted = bg.clone();
        preempted.turn_tool_calls = 9;
        preempted.person_waiting = true;
        let urgent = TurnGuard::new().tick(&[preempted], &drafts, now);
        assert_eq!(urgent.len(), 1);
        assert_eq!(urgent[0].reason, NudgeReason::HumanPreemptBackground);

        // Near the ceiling (`BACKGROUND_SOFT_TOOL_CALLS`), background soft steer fires with
        // non-human copy (no "reply to the person", no "--worktree", explicit no-automatic-next-turn warning).
        bg.turn_tool_calls = BACKGROUND_SOFT_TOOL_CALLS;
        let soft = guard.tick(&[bg.clone()], &drafts, now + 1_000);
        assert_eq!(soft.len(), 1);
        assert_eq!(soft[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(soft[0].message.starts_with(MARATHON_STEER_PREFIX));
        assert!(soft[0].message.contains(&format!(
            "{BACKGROUND_SOFT_TOOL_CALLS} tool calls in this turn (ceiling {MAIN_CEILING_TOOL_CALLS})"
        )));
        assert!(soft[0].message.contains(
            "There is no automatic next turn — if work remains, either finish it or start a helper with `--after` / schedule a check-in before ending your turn."
        ));
        assert!(!soft[0].message.contains("reply to the person"), "msg={}", soft[0].message);
        assert!(!soft[0].message.contains("--worktree"), "msg={}", soft[0].message);
        assert!(!soft[0].message.contains("main chat stays responsive"), "msg={}", soft[0].message);
        assert!(soft[0].still_applicable(&bg, &drafts));

        // If offload capacity disappears before delivery, the helper-mentioning soft steer is skipped.
        let mut delegated_bg = bg.clone();
        delegated_bg.delegated = true;
        assert!(!soft[0].still_applicable(&delegated_bg, &drafts));

        // Deduped below hard ceiling.
        bg.turn_tool_calls = MAIN_CEILING_TOOL_CALLS - 1;
        assert!(guard.tick(&[bg.clone()], &drafts, now + 2_000).is_empty());

        // Hard ceiling safety net still catches runaway background loops.
        bg.turn_tool_calls = MAIN_CEILING_TOOL_CALLS;
        let ceiling = guard.tick(&[bg.clone()], &drafts, now + 3_000);
        assert_eq!(ceiling.len(), 1);
        assert_eq!(ceiling[0].reason, NudgeReason::MarathonCeiling);
        assert!(ceiling[0].message.starts_with(MARATHON_STEER_PREFIX));
        assert!(ceiling[0].message.contains("28/28 tool calls in this turn"));
        assert!(ceiling[0].message.contains("no automatic next turn"));
        assert!(!ceiling[0].message.contains("reply to the person"), "msg={}", ceiling[0].message);
        assert!(!ceiling[0].message.contains("--worktree"), "msg={}", ceiling[0].message);
        assert!(!ceiling[0].message.contains("helper"), "msg={}", ceiling[0].message);

        // Background turn without offload capacity (`helpers_enabled = false`) uses wrap-up copy
        // without mentioning helpers, `--worktree`, or a waiting person.
        let mut no_helpers = bg.clone();
        no_helpers.helpers_enabled = false;
        no_helpers.turn_tool_calls = BACKGROUND_SOFT_TOOL_CALLS;
        let wrapup = TurnGuard::new().tick(&[no_helpers.clone()], &drafts, now);
        assert_eq!(wrapup.len(), 1);
        assert_eq!(wrapup[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(wrapup[0].message.contains("There is no automatic next turn"));
        assert!(!wrapup[0].message.contains("helper"), "msg={}", wrapup[0].message);
        assert!(!wrapup[0].message.contains("reply to the person"), "msg={}", wrapup[0].message);
        assert!(!wrapup[0].message.contains("--worktree"), "msg={}", wrapup[0].message);
        assert!(wrapup[0].still_applicable(&no_helpers, &drafts));
    }

    #[test]
    fn context_thresholds_follow_window_size() {
        let drafts = Drafts::default();
        for (large_window, tokens, expected) in [
            (true, 260_000, None),
            (true, 390_000, None),
            (true, 399_999, None),
            (true, 400_000, Some((NudgeReason::MarathonSoftWarn, "400k context tokens (ceiling 500k)"))),
            (true, 410_000, Some((NudgeReason::MarathonSoftWarn, "410k context tokens (ceiling 500k)"))),
            (true, 500_000, Some((NudgeReason::MarathonCeiling, "500k/500k context tokens"))),
            (false, 185_000, Some((NudgeReason::MarathonSoftWarn, "185k context tokens (ceiling 220k)"))),
            (false, 225_000, Some((NudgeReason::MarathonCeiling, "225k/220k context tokens"))),
        ] {
            let mut obs = base_obs(1_000);
            obs.large_window = large_window;
            obs.context_tokens = tokens;
            let steers = TurnGuard::new().tick(&[obs], &drafts, 2_000);
            assert_eq!(steers.len(), usize::from(expected.is_some()), "tokens={tokens}");
            if let Some((reason, summary)) = expected {
                assert_eq!(steers[0].reason, reason);
                assert_eq!(steers[0].reasons_summary.as_deref(), Some(summary));
            }
        }
    }

    #[test]
    fn astra_guard_uses_only_confirmed_expanded_codex_windows() {
        let (_dir, history) = crate::bots::testing::journal(&["Jarvis"]);
        let key = crate::bots::testing::session(&history, "Jarvis", "t1");
        let main = crate::bots::testing::bot(&history, "Jarvis");
        let db = history.db().unwrap();
        let terminal: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 42, "name": main.agent_name,
            "state": "live", "template": "swarmhub-codex",
            "status": {"state": "working", "msg": "running"},
            "labels": {"swarmhub.launch": key}
        })).unwrap();
        for (window, model, expected) in [
            (None, Some("gpt-6.3-astra"), false),
            (Some(258_400), Some("gpt-6.3-astra"), false),
            (Some(828_399), Some("gpt-6.3-astra"), false),
            (Some(828_400), None, false),
            (Some(828_400), Some("other"), false),
            (Some(828_400), Some("gpt-6.3-astra"), true),
            (Some(872_000), Some("gpt-6.3-astra"), true),
        ] {
            let usage = json!({"window_tokens": window, "context_tokens": 222_000});
            db.execute("UPDATE journal SET session_usage=?1, codex_session_model=?2 WHERE launch_key=?3",
                params![usage.to_string(), model, key]).unwrap();
            let obs = observe_main_bot(&db, "core", std::slice::from_ref(&terminal), &HashSet::new())
                .unwrap().unwrap();
            assert_eq!(obs.large_window, expected, "window={window:?}, model={model:?}");
            assert_eq!(obs.context_thresholds(), if expected { (400_000, 500_000) } else { (180_000, 220_000) });
        }
    }

    #[test]
    fn a_claude_stream_gets_no_context_nudge_before_the_canary_but_keeps_the_other_limits() {
        let (_dir, history) = crate::bots::testing::journal(&["Jarvis"]);
        let key = crate::bots::testing::session(&history, "Jarvis", "t1");
        let main = crate::bots::testing::bot(&history, "Jarvis");
        let db = history.db().unwrap();
        let terminal: Terminal = serde_json::from_value(json!({
            "address": "t1", "created_ms": 42, "name": main.agent_name, "state": "live",
            "status": {"state": "working", "app": "claude", "msg": "running"},
            "labels": {"swarmhub.launch": key}
        })).unwrap();
        let usage = json!({"context_tokens": 950_000, "window_tokens": 1_000_000, "total_tokens": 950_000});
        db.execute("UPDATE journal SET session_usage=?1 WHERE launch_key=?2", params![usage.to_string(), key]).unwrap();
        let observe = || {
            observe_main_bot(&db, "core", std::slice::from_ref(&terminal), &HashSet::new()).unwrap().unwrap()
        };
        let reasons = |obs: &Observation, calls| {
            let (_, ceiling) = obs.context_thresholds();
            ceiling_reasons(calls, obs.context_tokens, obs.consecutive_polls, ceiling).len()
        };
        let before = observe();
        assert_eq!((before.working, before.context_tokens, reasons(&before, 0)), (true, 950_000, 1));
        crate::dispatch::structured::Protocol::Claude.pin(&db, &key).unwrap();
        let held = observe();
        assert_eq!((held.working, held.context_tokens, reasons(&held, 0)), (true, 0, 0));
        assert_eq!(reasons(&held, MAIN_CEILING_TOOL_CALLS), 1, "the limit on tool calls stays");
    }

    #[test]
    fn astra_context_ceiling_retries_until_delivered_then_skips_next_dispatch() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let mut obs = base_obs(1_000);
        obs.large_window = is_large_window(Some(258_400), "swarmhub-codex", None, Some("gpt-6.3-astra"));
        obs.turn_id = 31139;
        obs.context_tokens = 222_000;

        // A rejected send does not call delivered, so the next tick can retry.
        let pending = guard.candidates(std::slice::from_ref(&obs), &drafts, 2_000);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1.reason, NudgeReason::MarathonCeiling);
        let sent = guard.tick(&[obs.clone()], &drafts, 3_000);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].reasons_summary.as_deref(), Some("222k/220k context tokens"));

        obs.turn_id = 31145;
        obs.started_ms = 42_000;
        obs.context_tokens = 224_000;
        assert!(guard.tick(&[obs.clone()], &drafts, 43_000).is_empty());

        obs.launch_key = "fresh-launch".into();
        let next = guard.tick(&[obs], &drafts, 44_000);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].reason, NudgeReason::MarathonCeiling);
    }

    #[test]
    fn large_window_context_ceiling_waits_for_helpers_and_fires_once_per_launch() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let mut obs = base_obs(1_000);
        obs.large_window = true;
        obs.context_tokens = 510_000;
        obs.active_helpers = 1;
        assert!(guard.tick(&[obs.clone()], &drafts, 2_000).is_empty());

        obs.active_helpers = 0;
        obs.active_native_children = true;
        assert!(guard.tick(&[obs.clone()], &drafts, 3_000).is_empty());

        obs.active_native_children = false;
        let first = guard.tick(&[obs.clone()], &drafts, 4_000);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].reason, NudgeReason::MarathonCeiling);
        assert_eq!(first[0].reasons_summary.as_deref(), Some("510k/500k context tokens"));
        assert!(guard.tick(&[obs.clone()], &drafts, 5_000).is_empty());

        obs.working = false;
        assert!(guard.tick(&[obs.clone()], &drafts, 6_000).is_empty());
        obs.working = true;
        obs.turn_id += 1;
        assert!(guard.tick(&[obs.clone()], &drafts, 7_000).is_empty());
        assert!(guard.tick(&[], &drafts, 8_000).is_empty());
        obs.turn_id += 1;
        assert!(guard.tick(&[obs.clone()], &drafts, 9_000).is_empty());

        obs.launch_key = "fresh-launch".into();
        let next = guard.tick(&[obs], &drafts, 10_000);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].reason, NudgeReason::MarathonCeiling);
    }

    #[test]
    fn tool_and_poll_limits_still_steer_after_context_ceiling() {
        let drafts = Drafts::default();
        for (tool_calls, polls, expected) in [
            (7, 5, None),
            (8, 0, Some(NudgeReason::MarathonSoftWarn)),
            (0, 6, Some(NudgeReason::MarathonSoftWarn)),
            (28, 0, Some(NudgeReason::MarathonCeiling)),
            (0, 12, Some(NudgeReason::MarathonCeiling)),
        ] {
            for (large_window, context_tokens) in [(false, 222_000), (true, 390_000), (true, 510_000)] {
                let mut obs = base_obs(1_000);
                obs.large_window = large_window;
                obs.context_tokens = context_tokens;
                obs.turn_tool_calls = tool_calls;
                obs.consecutive_polls = polls;
                let mut guard = TurnGuard::new();
                guard.context_ceiling_launches.insert(obs.bot_id.clone(), obs.launch_key.clone());
                let steers = guard.tick(&[obs], &drafts, 2_000);
                assert_eq!(steers.len(), usize::from(expected.is_some()));
                assert_eq!(steers.first().map(|steer| steer.reason), expected);
            }
        }
    }

    #[test]
    fn undelivered_steers_retry_only_while_a_tool_is_running() {
        let drafts = Drafts::default();
        let mut obs = base_obs(1000);
        obs.large_window = true;
        obs.context_tokens = LARGE_WINDOW_CONTEXT_TOKENS;
        let mut guard = TurnGuard::new();
        let pending = guard.candidates(std::slice::from_ref(&obs), &drafts, 2000);
        let mut fresh = obs.clone();
        fresh.transcript_running = Some(false);
        assert!(!pending[0].1.still_applicable(&fresh, &drafts));
        assert!(guard.tick(&[fresh.clone()], &drafts, 2500).is_empty());
        fresh.transcript_running = Some(true);
        assert!(pending[0].1.still_applicable(&fresh, &drafts));
        fresh.turn_id += 1;
        assert!(!pending[0].1.still_applicable(&fresh, &drafts));
        let retry = guard.tick(&[obs.clone()], &drafts, 3000);
        assert_eq!(retry[0].reason, NudgeReason::MarathonCeiling);
        assert!(guard.tick(&[obs], &drafts, 4000).is_empty());
    }

    #[test]
    fn direct_ceiling_hit_suppresses_redundant_soft_warn() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();

        let mut obs = base_obs(now - 5_000);
        obs.context_tokens = MAIN_CEILING_CONTEXT_TOKENS;
        let first = guard.tick(&[obs.clone()], &drafts, now);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].reason, NudgeReason::MarathonCeiling);

        // Even if context drops to soft range later in the same turn, soft warn does not re-fire.
        obs.context_tokens = MAIN_SOFT_CONTEXT_TOKENS;
        assert!(guard.tick(&[obs], &drafts, now + 2_000).is_empty());
    }

    #[test]
    fn drafts_tool_counter_tracks_non_antigravity_marathon_turns_past_ring_buffer() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();

        // Prior calls are outside the current dispatch window.
        for i in 0..5 {
            drafts.apply_tool_at(tool_frame(MAIN_KEY, "exec_command", &format!("old-{i}")), now - 1);
        }
        // Turn 20 starts strictly after those old calls.
        let turn_start = now;
        let obs = Observation {
            turn_id: 20,
            transcript_running: None,
            started_ms: turn_start,
            is_main_bot: false,
            ..base_obs(turn_start)
        };
        assert!(guard.tick(&[obs.clone()], &drafts, turn_start + 500).is_empty());

        // Emit seven tool calls in turn 20, just below the soft limit.
        for i in 0..7 {
            drafts.apply_tool(tool_frame(MAIN_KEY, "exec_command", &format!("t20-{i}")));
        }
        assert!(guard.tick(&[obs.clone()], &drafts, turn_start + 1_000).is_empty());

        // The eighth tool call triggers the soft warning.
        drafts.apply_tool(tool_frame(MAIN_KEY, "exec_command", "t20-7"));
        let soft = guard.tick(&[obs.clone()], &drafts, turn_start + 2_000);
        assert_eq!(soft.len(), 1);
        assert_eq!(soft[0].reason, NudgeReason::MarathonSoftWarn);

        // Exceed the 32-item recent ring buffer before observing the ceiling.
        for i in 8..50 {
            drafts.apply_tool(tool_frame(MAIN_KEY, "exec_command", &format!("t20-{i}")));
        }
        let ceiling = guard.tick(&[obs], &drafts, turn_start + 3_000);
        assert_eq!(ceiling.len(), 1);
        assert_eq!(ceiling[0].reason, NudgeReason::MarathonCeiling);
        assert!(ceiling[0].message.contains("50/28 tool calls"));
    }

    #[test]
    fn queued_turn_on_warm_launch_counts_only_calls_since_dispatch() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let bot = crate::bots::testing::bot(&history, "Jarvis");
        let db = history.db().unwrap();
        let agents = [serde_json::from_value(json!({
            "address":"t1", "state":"live", "created_ms":100, "name":bot.agent_name,
            "status":{"state":"working","app":"codex"}, "labels":{"swarmhub.launch":MAIN_KEY}
        })).unwrap()];
        let observe = || observe_main_bot(&db, "core", &agents, &HashSet::new()).unwrap().unwrap();
        db.execute_batch(&format!(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(1,'{MAIN_KEY}','core','t1',100,'{}','task','sent','first',1000);
             INSERT INTO warm_launches(launch,started_ms,instructions,hints) VALUES(1,100,'','[]');",
            bot.agent_name
        )).unwrap();
        assert!(!observe().working);
        db.execute("UPDATE warm_launches SET first_task_ms=1000", []).unwrap();
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        for i in 0..24 {
            drafts.apply_tool_at(tool_frame(MAIN_KEY, "Read", &format!("old-{i}")), 2000);
        }
        assert_eq!(guard.tick(&[observe()], &drafts, 2500)[0].reason, NudgeReason::MarathonSoftWarn);
        // Enqueued before those calls, dispatched in the same millisecond as the previous reply.
        db.execute_batch(&format!(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(2,'core','t1',100,'{}','task','sent','next',1500);
             INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES('{MAIN_KEY}','core','t1',100,'{}','reply','received','done',4000);
             INSERT INTO session_active_task VALUES('{MAIN_KEY}',2,1,4000);",
            bot.agent_name, bot.agent_name
        )).unwrap();
        for i in 0..4 {
            drafts.apply_tool_at(tool_frame(MAIN_KEY, "Read", &format!("new-{i}")), 4100);
        }
        let next = observe();
        assert!(next.working);
        assert_eq!(next.started_ms, 4000);
        assert!(guard.tick(&[next.clone()], &drafts, 4200).is_empty());
        for i in 0..4 {
            let frame = serde_json::from_value(json!({"key":MAIN_KEY,"activity":{
                "phase":"finished","tool":"Read","call":format!("new-{i}")
            }})).unwrap();
            drafts.apply_tool_at(frame, 4300);
        }
        assert!(guard.tick(&[next], &drafts, 50_000).is_empty());
        // A linked reply is definitive even at the exact dispatch timestamp.
        db.execute("UPDATE journal SET reply_to_id=2 WHERE kind='reply'", []).unwrap();
        assert!(!observe().working);
    }

    #[test]
    fn wrapup_soft_warn_still_fires_after_delegation_or_with_active_helpers_without_offload_copy() {
        let drafts = Drafts::default();
        for (delegated, active, enabled) in [(true, 0, true), (false, 6, true), (false, 0, false)] {
            let mut obs = base_obs(1000);
            obs.delegated = delegated;
            obs.active_helpers = active;
            obs.helpers_enabled = enabled;
            obs.turn_tool_calls = MAIN_SOFT_TOOL_CALLS;
            let mut guard = TurnGuard::new();
            let soft = guard.tick(&[obs.clone()], &drafts, 50_000);
            assert_eq!(soft.len(), 1, "delegated={delegated}, active={active}, enabled={enabled}");
            assert_eq!(soft[0].reason, NudgeReason::MarathonSoftWarn);
            assert!(soft[0].message.starts_with(MARATHON_STEER_PREFIX));
            assert!(!soft[0].message.contains("helper"), "msg={}", soft[0].message);
            assert!(soft[0].still_applicable(&obs, &drafts));
            // Rate-limited at soft level.
            assert!(guard.tick(&[obs.clone()], &drafts, 55_000).is_empty());
            // Escalates cleanly to ceiling.
            obs.consecutive_polls = MAIN_CEILING_CONSECUTIVE_POLLS;
            let hard = guard.tick(&[obs], &drafts, 56_000);
            assert_eq!(hard[0].reason, NudgeReason::MarathonCeiling);
            assert!(!hard[0].message.contains("helper"));
        }
    }

    #[test]
    fn marathon_soft_warn_after_45s_fires_even_with_active_helpers_but_skips_context_only_nudge() {
        let drafts = Drafts::default();
        // RunStage #49872 regression: active helper present + 3 tools after 45s -> wrap-up steer.
        let mut obs = base_obs(1_000);
        obs.is_main_bot = false;
        obs.active_helpers = 1;
        obs.turn_tool_calls = 3;
        let mut guard = TurnGuard::new();
        assert!(guard.tick(&[obs.clone()], &drafts, 45_999).is_empty());
        let steers = guard.tick(&[obs.clone()], &drafts, 46_000);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::MarathonSoftWarn);
        assert!(steers[0].message.contains("3 tool calls after 45 seconds"));
        assert!(!steers[0].message.contains("helper"));

        // Context-only soft threshold while waiting on an active helper does not fire on tool #1.
        let mut ctx_only = base_obs(1_000);
        ctx_only.active_helpers = 1;
        ctx_only.turn_tool_calls = 1;
        ctx_only.context_tokens = MAIN_SOFT_CONTEXT_TOKENS + 10_000;
        assert!(TurnGuard::new().tick(&[ctx_only], &drafts, 10_000).is_empty());
    }

    #[test]
    fn human_waiting_on_active_human_turn_steers_even_with_helpers_and_during_thinking() {
        let drafts = Drafts::default();
        let mut guard = TurnGuard::new();
        let mut obs = base_obs(1_000);
        obs.bot_id = "runstage".into();
        obs.is_main_bot = false;
        obs.active_helpers = 1;
        obs.delegated = true;
        obs.transcript_running = Some(false); // thinking, no active tool call
        obs.person_queued = true; // e.g. queue_only follow-up like #49874

        // Explicit queue_only follow-up (`person_queued = true, person_waiting = false`):
        // under 5s lets quick turns finish naturally.
        assert!(guard.tick(&[obs.clone()], &drafts, 5_999).is_empty());

        // At 5s (or immediately when queued behind a turn that already ran >= 5s): fires once.
        let steers = guard.tick(&[obs.clone()], &drafts, 6_000);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);
        assert_eq!(steers[0].message, HUMAN_WAITING_ON_HUMAN_TURN_STEER);
        assert!(steers[0].still_applicable(&obs, &drafts));

        // Cancelling or delivering the queued message makes the steer no longer applicable.
        let mut cleared = obs.clone();
        cleared.person_queued = false;
        assert!(!steers[0].still_applicable(&cleared, &drafts));

        // Rate-limited on the same turn.
        assert!(guard.tick(&[obs.clone()], &drafts, 90_000).is_empty());

        // An earlier MarathonSoftWarn at 45s does NOT suppress HumanWaitingOnHumanTurn at 67s (#49872/#49874).
        let mut guard2 = TurnGuard::new();
        let mut turn = base_obs(1_000);
        turn.is_main_bot = false;
        turn.active_helpers = 1;
        turn.turn_tool_calls = 8;
        let soft = guard2.tick(&[turn.clone()], &drafts, 46_000);
        assert_eq!(soft.len(), 1);
        assert_eq!(soft[0].reason, NudgeReason::MarathonSoftWarn);
        turn.person_queued = true;
        turn.transcript_running = Some(false);
        let urgent = guard2.tick(&[turn], &drafts, 68_000);
        assert_eq!(urgent.len(), 1);
        assert_eq!(urgent[0].reason, NudgeReason::HumanWaitingOnHumanTurn);
        assert_eq!(urgent[0].message, HUMAN_WAITING_ON_HUMAN_TURN_STEER);
    }

    #[test]
    fn observe_bot_turns_sets_person_queued_for_queue_only_followup_without_bg_preempt() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "RunStage"]);
        let bot = crate::bots::testing::bot(&history, "RunStage");
        {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
                 VALUES (100,'{MAIN_KEY}','core','t1',100,'{}','task','sent','First human msg',1000,'user');",
                bot.agent_name
            ))
            .unwrap();
        }
        let terminal: Terminal = serde_json::from_value(json!({
            "address": "t1",
            "name": bot.agent_name,
            "state": "live",
            "created_ms": 100,
            "status": { "state": "working", "app": "antigravity" },
            "labels": { "swarmhub.launch": MAIN_KEY },
        }))
        .unwrap();

        // Admit a queue_only follow-up (like UI-queued #49874 -> preempt_after_ms = i64::MAX).
        let queued_task = crate::bot_messages::admit(
            &history,
            &bot.id,
            serde_json::from_value(json!({"text":"Follow up","client_message_id":"q1","queue_only":true}))
                .unwrap(),
            &[],
        )
        .unwrap();
        let obs = {
            let db = history.db().unwrap();
            assert_eq!(
                db.query_row("SELECT preempt_after_ms FROM person_pending WHERE task=?1", [queued_task], |r| r.get::<_, i64>(0)).unwrap(),
                i64::MAX
            );
            // due_people (person_waiting_bots) is empty for queue_only, yet observe_bot_turns sets person_queued = true.
            observe_bot_turns(&db, "core", std::slice::from_ref(&terminal), &HashSet::new(), None)
                .unwrap()
                .pop()
                .unwrap()
        };
        assert!(!obs.person_waiting);
        assert!(obs.person_queued);
        let mut guard = TurnGuard::new();
        let steers = guard.tick(&[obs], &Drafts::default(), 68_000);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);

        // Cancelling the queued message clears person_queued.
        assert!(crate::bot_messages::cancel_pending(&history, &bot.id, queued_task).unwrap());
        let cleared = {
            let db = history.db().unwrap();
            observe_bot_turns(&db, "core", std::slice::from_ref(&terminal), &HashSet::new(), None)
                .unwrap()
                .pop()
                .unwrap()
        };
        assert!(!cleared.person_queued);
    }

    #[test]
    fn nudge_messages_are_valid_prompts_and_tool_classifier_covers_sidebar_labels() {
        let bg_soft_msg = format_background_soft_nudge("20 tool calls in this turn (ceiling 28)");
        let bg_soft_wrapup_msg =
            format_background_soft_wrapup_nudge("20 tool calls in this turn (ceiling 28)");
        let human_soft_msg = format_human_soft_nudge("2 tool calls after 20 seconds on a human turn");
        let soft_wrapup_msg = format_marathon_soft_wrapup_nudge("8 tool calls in this turn (ceiling 28)");
        let ceiling_msg = format_marathon_ceiling_nudge("28/28 tool calls in this turn");
        let bg_ceiling_msg = format_background_ceiling_nudge("28/28 tool calls in this turn");
        let browser_soft_msg = format_browser_soft_nudge("25 tool calls in this turn (ceiling 28)");
        let browser_ceiling_msg = format_browser_ceiling_nudge("28/28 tool calls in this turn");
        for prompt in [
            HEAVY_INLINE_NUDGE,
            PERSON_WAITING_NUDGE,
            HUMAN_WAITING_ON_HUMAN_TURN_STEER,
            bg_soft_msg.as_str(),
            bg_soft_wrapup_msg.as_str(),
            human_soft_msg.as_str(),
            soft_wrapup_msg.as_str(),
            ceiling_msg.as_str(),
            bg_ceiling_msg.as_str(),
            browser_soft_msg.as_str(),
            browser_ceiling_msg.as_str(),
        ] {
            assert!(crate::core::validate_task(prompt).is_ok(), "{prompt}");
            assert!(
                crate::person_profile::validate_prompt(prompt).is_ok(),
                "{prompt}"
            );
        }
        for marathon in [
            bg_soft_msg.as_str(),
            bg_soft_wrapup_msg.as_str(),
            human_soft_msg.as_str(),
            soft_wrapup_msg.as_str(),
            ceiling_msg.as_str(),
            bg_ceiling_msg.as_str(),
            browser_soft_msg.as_str(),
            browser_ceiling_msg.as_str(),
        ] {
            assert!(marathon.starts_with(MARATHON_STEER_PREFIX), "{marathon}");
        }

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
        assert!(obs.is_main_bot);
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
        assert!(obs_no_helper.delegated);
    }

    #[test]
    fn observe_bot_turns_covers_specialist_bots_and_reads_antigravity_turn_metrics() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Infra"]);
        let infra = crate::bots::testing::bot(&history, "Infra");
        let conv = "33333333-3333-3333-3333-333333333333";
        let home = tempfile::tempdir().unwrap();
        let log_dir = home
            .path()
            .join(".gemini/antigravity-cli/brain")
            .join(conv)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let mut lines = vec![json!({
            "step_index": 1,
            "type": "USER_INPUT",
            "source": "USER_EXPLICIT",
            "status": "DONE",
            "created_at": "1970-01-01T00:00:01Z",
            "content": "Ship refactor"
        })];
        let calls: Vec<_> = (0..26)
            .map(|i| json!({"name":"read_file","args":{"Path":format!("src/f{i}.rs")}}))
            .collect();
        lines.push(json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "source": "MODEL",
            "status": "DONE",
            "context_tokens": 182_000,
            "tool_calls": calls
        }));
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(log_dir.join("transcript.jsonl"), body).unwrap();

        let db = history.db().unwrap();
        db.execute_batch(&format!(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,launch_runtime,usage_thread,session_usage) VALUES
                 (10,'{MAIN_KEY}','core','t1',100,'{}','task','sent','Ship refactor',1000,'{{\"harness\":\"Antigravity CLI\"}}','{conv}','{{\"context_tokens\":120000,\"total_tokens\":120000,\"window_tokens\":1000000}}');",
            infra.agent_name
        ))
        .unwrap();

        let infra_terminal: Terminal = serde_json::from_value(json!({
            "address": "t1",
            "name": infra.agent_name,
            "state": "live",
            "created_ms": 100,
            "status": { "state": "working", "app": "antigravity", "msg": "running" },
            "labels": { "swarmhub.launch": MAIN_KEY },
        }))
        .unwrap();

        let agents = [infra_terminal];
        let observe = || observe_bot_turns(&db, "core", &agents, &HashSet::new(), Some(home.path())).unwrap();
        let obs = observe();
        assert_eq!(obs.len(), 1);
        assert_eq!(obs[0].bot_id, infra.id);
        assert!(!obs[0].is_main_bot);
        assert_eq!(obs[0].turn_tool_calls, 26);
        assert_eq!(obs[0].context_tokens, 182_000);
        assert!(obs[0].large_window);
        assert_eq!(obs[0].transcript_running, Some(true));
        let append = |step: serde_json::Value| {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().append(true)
                .open(log_dir.join("transcript.jsonl")).unwrap();
            writeln!(file, "{step}").unwrap();
        };
        append(json!({"type":"TOOL_CALL","step_index":3,"status":"RUNNING","name":"read_file"}));
        assert_eq!(observe()[0].transcript_running, Some(true));

        // A new task has been sent but its USER_INPUT has not reached disk yet.
        db.execute_batch(&format!(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(11,'core','t1',100,'{}','task','sent','follow up',1100);
             INSERT INTO antigravity_dispatches VALUES(11,'{MAIN_KEY}','{conv}',1100,3,'hash');",
            infra.agent_name
        )).unwrap();
        assert_eq!(observe()[0].turn_tool_calls, 0);
        append(json!({"type":"USER_INPUT","step_index":4,
            "content":"Why did I see [From SwarmHub] Main-turn guardrail?"}));
        append(json!({"type":"RUN_COMMAND","step_index":5,"status":"RUNNING","content":"ls"}));
        let current = observe();
        assert_eq!(current[0].turn_tool_calls, 1);
        assert_eq!(current[0].transcript_running, Some(true));
        // After a tool completes DONE, the model is still thinking until a final PLANNER_RESPONSE.
        append(json!({"type":"RUN_COMMAND","step_index":5,"status":"DONE","content":"ls"}));
        assert_eq!(observe()[0].transcript_running, Some(true));
        append(json!({"type":"PLANNER_RESPONSE","step_index":6,"source":"MODEL","status":"DONE","content":"Done."}));
        assert_eq!(observe()[0].transcript_running, Some(false));

        // Without an exact step boundary, a second-precision follow-up still counts.
        db.execute(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(12,'core','t1',100,?1,'task','sent','another follow up',2999)",
            [&infra.agent_name],
        ).unwrap();
        append(json!({"type":"USER_INPUT","step_index":7,"created_at":"1970-01-01T00:00:02Z",
            "content":"another follow up"}));
        append(json!({"type":"RUN_COMMAND","step_index":8,"status":"RUNNING","content":"pwd"}));
        assert_eq!(observe()[0].transcript_running, Some(true));
        db.execute("UPDATE journal SET at_ms=3000 WHERE id=12", []).unwrap();
        assert_eq!(observe()[0].turn_tool_calls, 0);
    }

    #[test]
    fn active_turn_kind_distinguishes_human_helper_wakeup_checkin_and_other_background() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let bot = crate::bots::testing::bot(&history, "Jarvis");
        let db = history.db().unwrap();

        // 1. Human-initiated turn (`task_origin='user'`).
        db.execute_batch(&format!(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
             VALUES (1,'{MAIN_KEY}','core','t1',100,'{}','task','sent','Hi Jarvis',1000,'user');",
            bot.agent_name
        ))
        .unwrap();
        let (id, _, kind) = active_turn_kind(&db, "core", "t1", 100, Some(MAIN_KEY)).unwrap();
        assert_eq!((id, kind), (1, ActiveTurnKind::Human));
        assert!(!kind.is_background_housekeeping());
        assert!(!kind.is_background_outbox());

        // 2. Background helper wakeup (`bot_outbox.cause='outcome'` with `message IS NULL`).
        db.execute_batch(&format!(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES (2,'core','t1',100,'{}','task','sent','Helper finished',2000);
             INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
             VALUES ('{}','outcome','Helper finished','typed',2,2000,9999999);",
            bot.agent_name, bot.id
        ))
        .unwrap();
        let (id, _, kind) = active_turn_kind(&db, "core", "t1", 100, Some(MAIN_KEY)).unwrap();
        assert_eq!((id, kind), (2, ActiveTurnKind::HelperWakeup));
        assert!(kind.is_background_housekeeping());

        // 3. Background planned check-in (`bot_outbox.cause='checkin'`).
        db.execute_batch(&format!(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES (3,'core','t1',100,'{}','task','sent','Daily check-in',3000);
             INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
             VALUES ('{}','checkin','Daily check-in','typed',3,3000,9999999);",
            bot.agent_name, bot.id
        ))
        .unwrap();
        let (id, _, kind) = active_turn_kind(&db, "core", "t1", 100, Some(MAIN_KEY)).unwrap();
        assert_eq!((id, kind), (3, ActiveTurnKind::Checkin));
        assert!(kind.is_background_housekeeping());

        // 4. Other background outbox delivery (e.g. peer message).
        db.execute_batch(&format!(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES (4,'core','t1',100,'{}','task','sent','Peer ask',4000);
             INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
             VALUES ('{}','message','Peer ask','typed',4,4000,9999999);",
            bot.agent_name, bot.id
        ))
        .unwrap();
        let (id, _, kind) = active_turn_kind(&db, "core", "t1", 100, Some(MAIN_KEY)).unwrap();
        assert_eq!((id, kind), (4, ActiveTurnKind::OtherBackground));
        assert!(!kind.is_background_housekeeping());
        assert!(kind.is_background_outbox());

        // 5. Subsequent human turn is NOT falsely marked background.
        db.execute_batch(&format!(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
             VALUES (5,'core','t1',100,'{}','task','sent','Follow-up question',5000,'user');",
            bot.agent_name
        ))
        .unwrap();
        let (id, _, kind) = active_turn_kind(&db, "core", "t1", 100, Some(MAIN_KEY)).unwrap();
        assert_eq!((id, kind), (5, ActiveTurnKind::Human));
        assert!(!kind.is_background_housekeeping());
        assert!(!kind.is_background_outbox());
    }

    #[test]
    fn human_arrival_immediately_preempts_helper_wakeup_and_checkin_but_not_human_turn() {
        let mut guard = TurnGuard::new();
        let drafts = Drafts::default();
        let now = crate::history::now();

        // Helper wakeup turn on a specialist (non-main) bot: preempts IMMEDIATELY (0ms elapsed).
        let mut helper_turn = base_obs(now);
        helper_turn.bot_id = "infra-bot".into();
        helper_turn.is_main_bot = false;
        helper_turn.background_outbox = true;
        helper_turn.turn_kind = ActiveTurnKind::HelperWakeup;
        helper_turn.person_waiting = true;
        let steers = guard.tick(&[helper_turn.clone()], &drafts, now);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanPreemptBackground);
        assert_eq!(steers[0].message, HUMAN_PREEMPT_HELPER_STEER);
        assert!(steers[0].message.contains("helper read"));

        // Rate-limited: does not fire twice on the same turn.
        assert!(guard.tick(&[helper_turn], &drafts, now + 20_000).is_empty());

        // Planned check-in turn: preempts IMMEDIATELY (0ms elapsed).
        let mut checkin_turn = base_obs(now);
        checkin_turn.turn_id = 20;
        checkin_turn.background_outbox = true;
        checkin_turn.turn_kind = ActiveTurnKind::Checkin;
        checkin_turn.person_waiting = true;
        let steers = guard.tick(&[checkin_turn], &drafts, now);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanPreemptBackground);
        assert_eq!(steers[0].message, HUMAN_PREEMPT_CHECKIN_STEER);

        // Human-initiated turn with a normal (non-queue_only) human message waiting:
        // NEVER triggers background preemption, but immediately nudges with HumanWaitingOnHumanTurn (0s).
        let mut young_human = base_obs(now - 500);
        young_human.turn_id = 30;
        young_human.background_outbox = false;
        young_human.turn_kind = ActiveTurnKind::Human;
        young_human.person_waiting = true;
        let steers = guard.tick(&[young_human.clone()], &drafts, now);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);
        assert_eq!(steers[0].message, HUMAN_WAITING_ON_HUMAN_TURN_STEER);
        // Rate-limited on the same turn.
        assert!(guard.tick(&[young_human], &drafts, now + 5_000).is_empty());

        // Explicit queue_only follow-up (`person_waiting = false, person_queued = true`) waits 5s.
        let mut queued_young = base_obs(now - 2_000);
        queued_young.turn_id = 32;
        queued_young.background_outbox = false;
        queued_young.turn_kind = ActiveTurnKind::Human;
        queued_young.person_waiting = false;
        queued_young.person_queued = true;
        assert!(guard.tick(&[queued_young], &drafts, now).is_empty());

        let mut human_turn = base_obs(now - 30_000);
        human_turn.turn_id = 31;
        human_turn.background_outbox = false;
        human_turn.turn_kind = ActiveTurnKind::Human;
        human_turn.person_waiting = false;
        human_turn.person_queued = true;
        let steers = guard.tick(&[human_turn], &drafts, now);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);
    }

    #[test]
    fn agy_interrupt_claim_requires_pending_human_and_background_turn() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let bot = crate::bots::testing::bot(&history, "Jarvis");
        let db = history.db().unwrap();
        let working = json!({
            "address": "t1", "state": "live", "created_ms": 100,
            "status": {"state": "working", "app": "antigravity"},
            "labels": {"swarmhub.launch": MAIN_KEY}
        });
        let agent: Terminal = serde_json::from_value(working.clone()).unwrap();

        // The pending row has a smaller ID so this fixture also runs before the queued-turn
        // classification fix is integrated.
        db.execute_batch(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
             VALUES (1,'core','t1',100,'{}','task','pending','Queued human',1000,'user'),
                    (2,'core','t1',100,'{}','task','sent','Background',2000,NULL);",
        ).unwrap();
        db.execute(
            "INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
             VALUES (?1,'outcome','Background','typed',2,2000,9999999)",
            [&bot.id],
        ).unwrap();
        assert_eq!(
            interruptible_agy_turn(&db, "core", &bot.id, &agent).unwrap(),
            None,
        );
        drop(db);
        let pending = history
            .enqueue_person_pending(Some(&bot.id), "core", &agent, 1, "Queued human")
            .unwrap();
        let db = history.db().unwrap();
        let active = |agent: &Terminal| interruptible_agy_turn(&db, "core", &bot.id, agent).unwrap();

        for (cause, kind) in [("outcome", ActiveTurnKind::HelperWakeup),
                              ("checkin", ActiveTurnKind::Checkin),
                              ("note", ActiveTurnKind::OtherBackground)] {
            db.execute("UPDATE bot_outbox SET cause=?1 WHERE task=2", [cause]).unwrap();
            assert_eq!(active(&agent), Some((2, kind)));
        }
        assert!(claim_agy_preemption(&db, 2).unwrap());
        assert!(!claim_agy_preemption(&db, 2).unwrap());
        assert!(claim_agy_preemption(&db, 3).unwrap());
        for (app, state) in [("codex", "working"), ("antigravity", "idle"), ("antigravity", "blocked")] {
            let mut other = working.clone();
            other["status"] = json!({"app": app, "state": state});
            assert_eq!(active(&serde_json::from_value(other).unwrap()), None);
        }
        db.execute("INSERT INTO bot_state(key,value) VALUES ('person_steered:2','1')", []).unwrap();
        assert_eq!(active(&agent), None);
        db.execute("DELETE FROM bot_state WHERE key='person_steered:2'", []).unwrap();
        db.execute("UPDATE journal SET task_origin='user' WHERE id=2", []).unwrap();
        assert_eq!(active(&agent), None);
        db.execute("UPDATE journal SET task_origin=NULL WHERE id=2", []).unwrap();
        db.execute("UPDATE person_pending SET state='delivered' WHERE id=?1", [pending]).unwrap();
        assert_eq!(active(&agent), None);
    }

    fn mock_workspace(
        root: &Path,
        history: &History,
        terminal: serde_json::Value,
    ) -> (
        Workspace,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::{Arc, Mutex};
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };

        let send_calls: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let socket = root.join("turn-guard.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let sends_srv = send_calls.clone();
        let (escape_tx, escape_rx) = tokio::sync::mpsc::unbounded_channel();
        let terminal_srv = terminal;
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let sends = sends_srv.clone();
                let terminal = terminal_srv.clone();
                let escape_tx = escape_tx.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let result = match method {
                            "hello" => json!({"generation":1, "version":"test", "core":{"id":"core"},
                                "methods":["templates.list","terminal.get","terminal.list","terminal.run","terminal.read",
                                    "terminal.send","terminal.interrupt","terminal.kill","terminal.keys"]}),
                            "terminal.get" => terminal.clone(),
                            "terminal.list" => json!({"terminals":[terminal]}),
                            "terminal.read" => json!({"text":">\n","complete":true}),
                            "terminal.keys" => {
                                escape_tx.send(req["params"].clone()).unwrap();
                                json!({})
                            }
                            "terminal.wait" => json!({}),
                            "terminal.send" => {
                                sends.lock().unwrap().push(req["params"].clone());
                                serde_json::json!({"status": "working", "started": true, "turn": 1})
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                        let _ = writer.write_all(resp.as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        });

        let w = Workspace {
            core: crate::core::Core(socket),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: crate::approvals::Desk::default(),
            drafts: Drafts::default(),
            connected_files: None,
            drive_access: crate::drive_access::Desk::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        };
        (w, send_calls, escape_rx, server)
    }

    #[tokio::test]
    async fn ceiling_only_steers_core_and_reply_cancels_even_if_core_stays_working() {
        let (scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let bot = crate::bots::testing::bot(&history, "Jarvis");
        let terminal = json!({
            "address":"t1", "state":"live", "created_ms":100, "turn":1, "name":bot.agent_name,
            "template":"codex", "status":{"state":"working","app":"codex"},
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":MAIN_KEY}
        });
        let (w, sends, _escapes, server) = mock_workspace(scratch.path(), &history, terminal.clone());
        let agents = [serde_json::from_value(terminal.clone()).unwrap()];
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(1,?1,'core','t1',100,?2,'task','sent','work',1000)",
            params![MAIN_KEY, bot.agent_name],
        ).unwrap();
        for i in 0..MAIN_CEILING_TOOL_CALLS {
            w.drafts.apply_tool(tool_frame(MAIN_KEY, "bash", &format!("call-{i}")));
        }
        drop(db);
        let count = || history.db().unwrap()
            .query_row("SELECT count(*) FROM bot_history", [], |r| r.get::<_, i64>(0)).unwrap();
        let before = count();
        let mut guard = TurnGuard::new();
        // A stale Core snapshot skips delivery without consuming this turn's ceiling.
        let mut stale = terminal;
        stale["turn"] = json!(0);
        let stale_agents = [serde_json::from_value(stale).unwrap()];
        assert!(tick_and_steer(&w, &mut guard, "core", &stale_agents, &HashSet::new()).await.is_empty());
        assert!(sends.lock().unwrap().is_empty());
        let steers = tick_and_steer(&w, &mut guard, "core", &agents, &HashSet::new()).await;
        assert_eq!(steers[0].reason, NudgeReason::MarathonCeiling);
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(count(), before);

        let db = history.db().unwrap();
        crate::history::publish_reply_on(&db, MAIN_KEY, "codex", "done", None).unwrap();
        let fresh = observe_main_bot(&db, "core", &agents, &HashSet::new()).unwrap().unwrap();
        drop(db);
        assert!(!steers[0].still_applicable(&fresh, &w.drafts));
        assert!(tick_and_steer(&w, &mut guard, "core", &agents, &HashSet::new()).await.is_empty());
        assert_eq!(guard.tracked_count(), 0);
        // Even a delayed tick without any delivery history must respect the reply.
        let mut delayed = TurnGuard::new();
        assert!(tick_and_steer(&w, &mut delayed, "core", &agents, &HashSet::new()).await.is_empty());
        assert_eq!(count(), before);
        assert_eq!(sends.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn a_browser_turn_runs_on_until_a_person_writes_through_the_real_tick() {
        let (scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let bot = crate::bots::testing::bot(&history, "Jarvis");
        let terminal = json!({
            "address":"t1", "state":"live", "created_ms":100, "turn":1, "name":bot.agent_name,
            "template":"codex", "status":{"state":"working","app":"codex"},
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":MAIN_KEY}
        });
        let (w, sends, _escapes, server) = mock_workspace(scratch.path(), &history, terminal.clone());
        let agents = [serde_json::from_value(terminal).unwrap()];
        let started = crate::history::now() - 30_000;
        history.db().unwrap().execute(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES(1,?1,'core','t1',100,?2,'task','sent','Order the tickets',?3)",
            params![MAIN_KEY, bot.agent_name, started],
        ).unwrap();
        for i in 0..3 {
            w.drafts.apply_tool(tool_frame(MAIN_KEY, "mcp__swarmhub_browser__browser_click", &format!("call-{i}")));
        }
        let nobody = HashSet::new();

        // 30s and 3 calls in, without a browser call: the 20s guardrail goes out.
        let steers = tick_and_steer(&w, &mut TurnGuard::new(), "core", &agents, &nobody).await;
        assert_eq!(steers.len(), 1);
        assert!(steers[0].message.contains("3 tool calls after 20 seconds on a human turn"));
        assert_eq!(sends.lock().unwrap().len(), 1);

        // The same turn once the relay let a browser call through: nothing is sent.
        w.browser_boxes.mark_browser_call(MAIN_KEY, started + 5_000);
        let mut guard = TurnGuard::new();
        assert!(tick_and_steer(&w, &mut guard, "core", &agents, &nobody).await.is_empty());
        assert_eq!(sends.lock().unwrap().len(), 1);

        // The person writes: the urgent steer goes out on the next tick.
        let waiting = HashSet::from([bot.id.clone()]);
        let steers = tick_and_steer(&w, &mut guard, "core", &agents, &waiting).await;
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].reason, NudgeReason::HumanWaitingOnHumanTurn);
        let sent = sends.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1]["text"], HUMAN_WAITING_ON_HUMAN_TURN_STEER);
        server.abort();
    }

    #[tokio::test]
    async fn preempt_background_turn_if_working_steers_via_core_only_for_background_housekeeping() {
        let (scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let bot = crate::bots::testing::bot(&history, "Jarvis");
        let agy = json!({
            "address": "t1", "state": "live", "created_ms": 100, "turn": 1,
            "template": "antigravity", "status": {"state": "working", "app": "antigravity"},
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": MAIN_KEY}
        });
        let (w, send_calls, mut escape_rx, server) = mock_workspace(scratch.path(), &history, agy.clone());
        let working_agent: Terminal = serde_json::from_value(json!({
            "address": "t1",
            "name": bot.agent_name,
            "state": "live",
            "created_ms": 100, "turn": 1,
            "status": { "state": "working" },
            "labels": { "swarmhub.launch": MAIN_KEY }
        }))
        .unwrap();

        let queue = |task| {
            history.enqueue_person_pending(Some(&bot.id), "core", &working_agent, task, "Follow-up").unwrap();
        };
        let queue_followup = || async {
            let crate::history::MessageAdmission::New(task, _) = history.start_message("core", &working_agent, "Follow-up", None, false, &[], None)
                .await.unwrap().unwrap()
            else {
                panic!("expected new message");
            };
            queue(task);
            task
        };

        // 1. Human-initiated active turn: must NOT preempt or call Core.
        {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
                 VALUES (1,'{MAIN_KEY}','core','t1',100,'{}','task','sent','Human msg',1000,'user');",
                bot.agent_name
            ))
            .unwrap();
        }
        queue_followup().await;
        assert!(!preempt_background_turn_if_working(&w, "core", &working_agent).await);
        assert!(send_calls.lock().unwrap().is_empty());

        // 2. Helper-wakeup active turn: immediately calls `core.send_if_working` (`if: "working"`).
        {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES (10,'core','t1',100,'{}','task','sent',
                    'Standing instructions for this whole conversation:\nBe brief.\n\nMy first message:\n[From SwarmHub] Your helper finished.',2000);",
                bot.agent_name
            ))
            .unwrap();
        }
        let queued = queue_followup().await;
        assert!(preempt_background_turn_if_working(&w, "core", &working_agent).await);
        {
            let db = history.db().unwrap();
            assert!(is_turn_already_preempted(&db, 10));
            assert!(!is_turn_already_preempted(&db, queued));
        }
        queue_followup().await;
        // Second arrival during the same helper-wakeup turn is deduped via `bg_preempted:{turn_id}`.
        assert!(!preempt_background_turn_if_working(&w, "core", &working_agent).await);
        {
            let calls = send_calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["if"], "working");
            assert_eq!(calls[0]["text"], HUMAN_PREEMPT_HELPER_STEER);
        }

        // 3. Check-in active turn: immediately calls `core.send_if_working` with check-in preemption steer.
        {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES (20,'core','t1',100,'{}','task','sent','Check-in',3000);
                 INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
                 VALUES ('{}','checkin','Check-in','typed',20,3000,9999999);",
                bot.agent_name, bot.id
            ))
            .unwrap();
        }
        let queued = queue_followup().await;
        assert_eq!(active_turn_kind(&history.db().unwrap(), "core", "t1", 100, Some(MAIN_KEY)).unwrap().0, 20);
        assert!(preempt_background_turn_if_working(&w, "core", &working_agent).await);
        {
            let calls = send_calls.lock().unwrap();
            let db = history.db().unwrap();
            assert!(is_turn_already_preempted(&db, 20));
            assert!(!is_turn_already_preempted(&db, queued));
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1]["if"], "working");
            assert_eq!(calls[1]["text"], HUMAN_PREEMPT_CHECKIN_STEER);
        }

        // The rotated first task has neither an outbox link nor an origin. Antigravity
        // still steers it and sends Escape if that same turn stays busy through grace.
        history.db().unwrap().execute(
            "UPDATE journal SET text=?1, task_origin=NULL WHERE id=20",
            ["Standing instructions…\nChoice cards…\nSwarmHub handoff…\nMy first message: [From SwarmHub] Your helper finished."],
        ).unwrap();
        history.db().unwrap().execute("DELETE FROM bot_outbox WHERE task=20", []).unwrap();
        history.db().unwrap().execute("DELETE FROM bot_state WHERE key='bg_preempted:20'", []).unwrap();
        let agy: Terminal = serde_json::from_value(agy).unwrap();
        assert_eq!(
            active_turn_kind(&history.db().unwrap(), "core", "t1", 100, Some(MAIN_KEY)).unwrap().2,
            ActiveTurnKind::HelperWakeup,
        );
        tokio::time::pause();
        preempt_antigravity_background_turn(&w, "core", &bot.id, &agy).await;
        assert_eq!(send_calls.lock().unwrap().last().unwrap()["text"], AGY_PREEMPT_STEER);
        assert!(escape_rx.try_recv().is_err());
        tokio::time::advance(AGY_PREEMPT_GRACE + std::time::Duration::from_millis(1)).await;
        tokio::time::resume();
        let keys = tokio::time::timeout(std::time::Duration::from_secs(2), escape_rx.recv())
            .await.unwrap().unwrap();
        assert_eq!(keys["keys"], json!(["esc"]));
        server.abort();
    }

    #[tokio::test]
    async fn agy_preemption_skips_steer_and_escape_when_replied_or_not_effectively_working() {
        use std::sync::{Arc, Mutex};
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };

        let (scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let bot = crate::bots::testing::bot(&history, "Jarvis");
        let agy_val = json!({
            "address": "t1", "state": "live", "created_ms": 100, "turn": 1,
            "name": bot.agent_name, "template": "antigravity",
            "status": {"state": "working", "app": "antigravity"},
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": MAIN_KEY}
        });
        let agy: Terminal = serde_json::from_value(agy_val.clone()).unwrap();

        let idle_bg_screen = "\
Done — finished background report.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [06:01:12] npm run dev ... running\n\
  press esc again to rewind\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n";
        let screen = Arc::new(Mutex::new(idle_bg_screen.to_owned()));
        let send_calls: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let key_calls: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let socket = scratch.path().join("agy-no-wedge.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let screen_srv = screen.clone();
        let sends_srv = send_calls.clone();
        let keys_srv = key_calls.clone();
        let term_srv = agy_val.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let screen = screen_srv.clone();
                let sends = sends_srv.clone();
                let keys = keys_srv.clone();
                let terminal = term_srv.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let result = match req["method"].as_str().unwrap_or("") {
                            "hello" => json!({"generation":1, "version":"test", "core":{"id":"core"},
                                "methods":["templates.list","terminal.get","terminal.list",
                                    "terminal.run","terminal.read","terminal.send",
                                    "terminal.interrupt","terminal.kill","terminal.keys"]}),
                            "terminal.get" => terminal.clone(),
                            "terminal.list" => json!({"terminals":[terminal]}),
                            "terminal.read" => {
                                json!({"text": screen.lock().unwrap().clone(), "complete": true})
                            }
                            "terminal.keys" => {
                                keys.lock().unwrap().push(req["params"].clone());
                                json!({})
                            }
                            "terminal.wait" => json!({}),
                            "terminal.send" => {
                                sends.lock().unwrap().push(req["params"].clone());
                                json!({"status": "working", "started": true, "turn": 1})
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp =
                            json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                        let _ = writer.write_all(resp.as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        });

        let w = Workspace {
            core: crate::core::Core(socket),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: crate::approvals::Desk::default(),
            drafts: Drafts::default(),
            connected_files: None,
            drive_access: crate::drive_access::Desk::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        };

        // Launch row + background outbox turn 10 + pending durable human waiter.
        {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
                 VALUES (1,'{MAIN_KEY}','core','t1',100,'{}','task','sent','launch',1000,'user'),
                        (10,NULL,'core','t1',100,'{}','task','sent','Check-in',2000,NULL);
                 INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
                 VALUES ('{}','checkin','Check-in','typed',10,2000,9999999);",
                bot.agent_name, bot.agent_name, bot.id
            ))
            .unwrap();
        }
        let _human = crate::bot_messages::admit(
            &history,
            &bot.id,
            serde_json::from_value(json!({"text":"Hi Jarvis","client_message_id":"msg-1"}))
                .unwrap(),
            &[],
        )
        .unwrap();

        // 1. Not effectively working (idle composer with hanging background task + rewind hint):
        //    must NOT send AGY_PREEMPT_STEER or claim preemption or send Escape.
        assert_eq!(
            interruptible_agy_turn(&history.db().unwrap(), "core", &bot.id, &agy).unwrap(),
            Some((10, ActiveTurnKind::Checkin)),
        );
        preempt_antigravity_background_turn(&w, "core", &bot.id, &agy).await;
        assert!(send_calls.lock().unwrap().is_empty());
        assert!(key_calls.lock().unwrap().is_empty());

        // 2. Switch screen to actively working, publish reply for turn 10 ->
        //    interruptible_agy_turn returns None and preemption does NOT fire steer or Escape.
        *screen.lock().unwrap() = "⠋ Thinking...\n────────────────\n>\n────────────────\n● [06:01:12] npm run dev ... running\n  esc to cancel · 1 task(s) · /tasks\n".into();
        crate::history::publish_reply_on(&history.db().unwrap(), MAIN_KEY, "antigravity", "Done.", None).unwrap();
        assert_eq!(
            interruptible_agy_turn(&history.db().unwrap(), "core", &bot.id, &agy).unwrap(),
            None,
        );
        preempt_antigravity_background_turn(&w, "core", &bot.id, &agy).await;
        assert!(send_calls.lock().unwrap().is_empty());
        assert!(key_calls.lock().unwrap().is_empty());

        // 3. New active background turn 20: genuinely working when initial steer fires, then
        //    finishes to idle-with-bg-task before finish_agy_preemption runs -> NO Escape!
        {
            let db = history.db().unwrap();
            db.execute_batch(&format!(
                "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms,task_origin)
                 VALUES (20,'core','t1',100,'{}','task','sent','Check-in 2',3000,NULL);
                 INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
                 VALUES ('{}','checkin','Check-in 2','typed',20,3000,9999999);",
                bot.agent_name, bot.id
            ))
            .unwrap();
        }
        assert_eq!(
            interruptible_agy_turn(&history.db().unwrap(), "core", &bot.id, &agy).unwrap(),
            Some((20, ActiveTurnKind::Checkin)),
        );
        *screen.lock().unwrap() = idle_bg_screen.to_owned();
        let kicks_before = crate::bots::desk::kick_count();
        finish_agy_preemption(&w, "core", &bot.id, &agy, 20, Some(AGY_PREEMPT_STEER)).await;
        assert!(key_calls.lock().unwrap().is_empty(), "finish_agy_preemption must not send Escape when idle with hanging bg task");
        assert!(crate::bots::desk::kick_count() > kicks_before, "finish_agy_preemption must kick desk when no longer effectively working");

        // 4. Even if screen still appears working, if turn 20 published its reply during grace ->
        //    finish_agy_preemption must NOT send Escape!
        *screen.lock().unwrap() = "⠋ Thinking...\n────────────────\n>\n────────────────\n".into();
        crate::history::publish_reply_on(&history.db().unwrap(), MAIN_KEY, "antigravity", "All done.", None).unwrap();
        finish_agy_preemption(&w, "core", &bot.id, &agy, 20, Some(AGY_PREEMPT_STEER)).await;
        assert!(key_calls.lock().unwrap().is_empty(), "finish_agy_preemption must not send Escape after reply published");

        server.abort();
    }

    #[test]
    fn due_human_waiter_allows_active_human_turn_and_tracks_nudge_state() {
        let (_dir, history) = crate::bots::testing::journal(&["Assistant"]);
        let bot = crate::bots::testing::bot(&history, "Assistant");
        let key = crate::bots::testing::session(&history, "Assistant", "t1");
        crate::bots::noted(&history, &bot.id, &key).unwrap();
        let agent: Terminal = serde_json::from_value(json!({
            "address": "t1",
            "created_ms": 42,
            "name": bot.agent_name,
            "state": "live",
            "template": "antigravity",
            "status": {"state": "working"},
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        }))
        .unwrap();

        let active_task: i64 = {
            let db = history.db().unwrap();
            let task_id: i64 = db
                .query_row("SELECT id FROM journal WHERE launch_key=?1 LIMIT 1", [&key], |r| r.get(0))
                .unwrap();
            db.execute(
                "INSERT OR REPLACE INTO session_active_task(launch_key,task_id,is_user,dispatched_ms) VALUES (?1, ?2, 1, 1000)",
                params![&key, task_id],
            )
            .unwrap();
            task_id
        };
        let queued = crate::bot_messages::admit(
            &history,
            &bot.id,
            serde_json::from_value(json!({"text": "Quick status?", "client_message_id": "m-fast-1"}))
                .unwrap(),
            &[],
        )
        .unwrap();

        let db = history.db().unwrap();
        // Background preemption helper refuses active human turns, while due_human_waiter admits them.
        assert!(due_waiter(&db, "core", &bot.id, &agent).unwrap().is_none());
        assert_eq!(
            due_human_waiter(&db, "core", &bot.id, &agent).unwrap().map(|(id, _)| id),
            Some(queued),
        );

        // Once nudged, due_human_waiter returns None so subsequent desk ticks don't churn.
        assert!(!is_human_turn_already_nudged(&db, active_task));
        mark_human_turn_nudged(&db, active_task);
        assert!(is_human_turn_already_nudged(&db, active_task));
        assert!(due_human_waiter(&db, "core", &bot.id, &agent).unwrap().is_none());

        // Background outbox active turns are also rejected by due_human_waiter.
        let bg_task = queued + 10;
        db.execute(
            "INSERT INTO journal(id,core_id,address,created_ms,agent,kind,state,text,at_ms)
             VALUES (?1,'core','t1',42,?2,'task','sent','Check-in',3000)",
            params![bg_task, &bot.agent_name],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_outbox(bot,cause,text,state,task,created_ms,give_up_ms)
             VALUES (?1,'checkin','Check-in','typed',?2,3000,9999999)",
            params![&bot.id, bg_task],
        )
        .unwrap();
        assert_eq!(
            active_turn_kind(&db, "core", "t1", 42, Some(&key)).unwrap().2,
            ActiveTurnKind::Checkin,
        );
        assert!(due_human_waiter(&db, "core", &bot.id, &agent).unwrap().is_none());
        db.execute(
            "INSERT OR REPLACE INTO session_active_task(launch_key,task_id,is_user,dispatched_ms) VALUES (?1, ?2, 0, 3000)",
            params![&key, bg_task],
        )
        .unwrap();
        assert!(due_human_waiter(&db, "core", &bot.id, &agent).unwrap().is_none());
        assert_eq!(
            due_waiter(&db, "core", &bot.id, &agent).unwrap().map(|(id, _)| id),
            Some(queued),
        );
    }

    #[tokio::test]
    async fn nudge_human_turn_if_working_marks_state_only_after_delivered_send() {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };

        let (scratch, history) = crate::bots::testing::journal(&["Assistant"]);
        let bot = crate::bots::testing::bot(&history, "Assistant");
        let key = crate::bots::testing::session(&history, "Assistant", "t1");
        crate::bots::noted(&history, &bot.id, &key).unwrap();
        let terminal_val = json!({
            "address": "t1",
            "created_ms": 42,
            "turn": 1,
            "name": bot.agent_name,
            "state": "live",
            "template": "codex",
            "status": {"state": "working", "app": "codex"},
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let agent: Terminal = serde_json::from_value(terminal_val.clone()).unwrap();

        let active_task: i64 = {
            let db = history.db().unwrap();
            let task_id: i64 = db
                .query_row("SELECT id FROM journal WHERE launch_key=?1 LIMIT 1", [&key], |r| r.get(0))
                .unwrap();
            db.execute(
                "INSERT OR REPLACE INTO session_active_task(launch_key,task_id,is_user,dispatched_ms) VALUES (?1, ?2, 1, 1000)",
                params![&key, task_id],
            )
            .unwrap();
            task_id
        };
        let _queued = crate::bot_messages::admit(
            &history,
            &bot.id,
            serde_json::from_value(json!({"text": "Quick status?", "client_message_id": "m-nudge-1"}))
                .unwrap(),
            &[],
        )
        .unwrap();

        let send_responses: Arc<Mutex<VecDeque<serde_json::Value>>> =
            Arc::new(Mutex::new(VecDeque::from([
                json!({"result": {"status": "idle", "started": false, "turn": 1}}),
                json!({"error": {"code": -32000, "message": "transient failure"}}),
                json!({"result": {"status": "working", "started": true, "turn": 1}}),
            ])));
        let send_calls: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let socket = scratch.path().join("human-nudge.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let responses_srv = send_responses.clone();
        let sends_srv = send_calls.clone();
        let term_srv = terminal_val.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let responses = responses_srv.clone();
                let sends = sends_srv.clone();
                let terminal = term_srv.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let resp = match req["method"].as_str().unwrap_or("") {
                            "hello" => json!({"jsonrpc": "2.0", "id": id, "result": {
                                "generation": 1, "version": "test", "core": {"id": "core"},
                                "methods": ["templates.list", "terminal.get", "terminal.list",
                                    "terminal.run", "terminal.read", "terminal.send",
                                    "terminal.interrupt", "terminal.kill", "terminal.keys"]
                            }}),
                            "terminal.get" => json!({"jsonrpc": "2.0", "id": id, "result": terminal.clone()}),
                            "terminal.read" => json!({"jsonrpc": "2.0", "id": id, "result": {"text": ">\n", "complete": true}}),
                            "terminal.send" => {
                                sends.lock().unwrap().push(req["params"].clone());
                                let mut body = responses
                                    .lock()
                                    .unwrap()
                                    .pop_front()
                                    .expect("unexpected extra terminal.send call");
                                body["jsonrpc"] = json!("2.0");
                                body["id"] = id;
                                body
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let _ = writer.write_all(resp.to_string().as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        });

        let w = Workspace {
            core: crate::core::Core(socket),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: crate::approvals::Desk::default(),
            drafts: Drafts::default(),
            connected_files: None,
            drive_access: crate::drive_access::Desk::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        };

        // 1. started == Some(false): returns false and leaves bot_state unmarked.
        assert!(!nudge_human_turn_if_working(&w, "core", &bot.id, &agent).await);
        assert!(!is_human_turn_already_nudged(&history.db().unwrap(), active_task));

        // 2. RPC error: returns false and leaves bot_state unmarked.
        assert!(!nudge_human_turn_if_working(&w, "core", &bot.id, &agent).await);
        assert!(!is_human_turn_already_nudged(&history.db().unwrap(), active_task));

        // 3. Successful delivery: returns true, marks bot_state, and blocks repeat nudges.
        assert!(nudge_human_turn_if_working(&w, "core", &bot.id, &agent).await);
        assert!(is_human_turn_already_nudged(&history.db().unwrap(), active_task));
        assert!(!nudge_human_turn_if_working(&w, "core", &bot.id, &agent).await);
        assert_eq!(send_calls.lock().unwrap().len(), 3);
        assert_eq!(send_calls.lock().unwrap()[2]["text"], HUMAN_WAITING_ON_HUMAN_TURN_STEER);

        server.abort();
    }
}
