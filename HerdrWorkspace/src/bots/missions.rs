//! A mission: a standing direction the workspace keeps a bot working on.
//!
//! A goal ends when it is met and stops at a step limit. A mission does neither: "make the app known",
//! "bring in revenue". The workspace brings the bot back to it in cycles, every few hours, around the clock.
//! A cycle is typed into the bot's agent the way a goal step is; the last line of the reply says what the
//! cycle did, what comes next, what was learned and what the mission's numbers are now.
//!
//! - **Memory.** Sessions restart and forget. The mission keeps a journal (what each cycle did, what was
//!   learned or decided, open questions) and its metrics over time, and every cycle reads them again.
//! - **No progress does not pause it.** After two cycles without a new result the next cycle starts with a
//!   review of the approach. After five the person and the chief of staff are told; the mission goes on.
//! - **A question does not stop it.** The bot asks once and works on something else meanwhile.
//! - **A daily budget** instead of a step limit: when the bot's spend of the day reaches it, cycles wait
//!   for the next day (UTC).
//! - **The chief of staff** is the main bot. Its cycles are about the team: it reads every bot's mission on
//!   a board, takes their questions first, and its weekly report is the one the person is alerted to.
//! - **Who sets it.** The person; the bot itself when the person's interest calls for another direction
//!   (once a day, with a reason, and the person is told); the chief of staff for another bot.
//!
//! Like `goals`, everything here is rows in one transaction; `desk` runs the clock and does the typing.

use super::{
    Bot, Ctx, notes, plans,
    rules::{About, Post, clean, entry, post},
};
use crate::triggers::NOT_PAUSED;
use chrono::{Datelike, TimeZone, Timelike};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

const OBJECTIVE_CHARS: usize = 2_000;
const TEXT_CHARS: usize = 800;
/// The direction of a mission that only the Heartbeat switch started (#todo-6729).
pub(crate) const DEFAULT_OBJECTIVE: &str = "Continue your open Todos and ongoing responsibilities cleanly.";
const MAIN_KEEPS_TIMER: &str = "The main bot's mission stays on `self_timer`: no other bot can wake it.";
/// A cycle every four hours when nobody chose a rhythm.
pub(crate) const DEFAULT_INTERVAL: i64 = 4 * 3_600;
const MIN_INTERVAL: i64 = 900;
const MAX_INTERVAL: i64 = 7 * 86_400;
const RHYTHM_RANGE: &str = "Set a rhythm between 15 minutes and 7 days.";
const MAX_BUDGET_USD: f64 = 10_000.0;
/// The most Todos `mission_set` accepts as the count of a cleanup cycle.
const MAX_WAKE_TODOS: i64 = 10_000;
/// A cycle that was typed and has no reply after this long is missed; its late report still counts.
const CYCLE_MS: i64 = 2 * 3_600_000;
/// Missed cycles in a row after which the chief of staff (or person) is alerted; the mission stays active.
const MISSED_TELL: i64 = 3;
/// Cycles without a new result after which the next one starts with a review of the approach.
const STALL_REVIEW: i64 = 2;
/// Cycles without a new result after which the person and the chief of staff are told.
const STALL_TELL: i64 = 5;
const REPORT_MS: i64 = 7 * 86_400_000;
/// The bot itself changes its mission at most once in this long.
const BOT_CHANGE_MS: i64 = 86_400_000;
const METRICS_PER_CYCLE: usize = 8;
const METRIC_NAMES: usize = 12;
const JOURNAL_KEPT: i64 = 20;
const JOURNAL_RECENT: i64 = 10;
const JOURNAL_CHARS: usize = 6_000;
const BOARD_CHARS: usize = 4_000;
/// Deterministic auto-backoff progression on consecutive low-value (`blocked` / `no_op`) cycles: 12h -> 24h -> 72h.
/// For `main_directed` missions; a `self_timer` mission backs off by its own rhythm (`timer_backoff_ms`).
pub(crate) const BACKOFF_1_MS: i64 = 12 * 3_600_000;
pub(crate) const BACKOFF_2_MS: i64 = 24 * 3_600_000;
pub(crate) const BACKOFF_3_MS: i64 = 72 * 3_600_000;
/// A `self_timer` mission waits at most this many of its intervals after low-value cycles in a row...
const TIMER_BACKOFF_INTERVALS: i64 = 4;
/// ...and never longer than a day, or than one interval when the person chose a longer one.
const TIMER_BACKOFF_MAX_SECONDS: i64 = 86_400;
/// Stalling-Todo cleanup thresholds (#45429):
/// queued/in_progress untouched >24h, or in_progress untouched >6h with no active helper/handoff.
pub(crate) const STALE_TODO_MS: i64 = 24 * 3_600_000;
pub(crate) const STALE_IN_PROGRESS_MS: i64 = 6 * 3_600_000;
/// Orphaned non-helper `in_review` Todo threshold: untouched >48h with 0 open person cards triggers `cleanup_due`.
pub(crate) const STALE_IN_REVIEW_MS: i64 = 48 * 3_600_000;
/// Fallback window (24h) for `new:` digest deltas when a bot has never completed a mission cycle.
pub(crate) const NEW_DELTA_FALLBACK_MS: i64 = 24 * 3_600_000;
/// Per-bot cooldown between cleanup nudges so Jarvis never spams stalling-todo wakes.
pub(crate) const CLEANUP_NUDGE_COOLDOWN_MS: i64 = 24 * 3_600_000;
/// Directive injected when Jarvis wakes a bot with `mission_wake --cleanup` (#45199/#45429).
const CLEANUP_FOCUS_INSTRUCTION: &str = "Todo cleanup audit (#45199/#45429/#65575): review stalling and orphaned `in_review` Todos with `todo_list` (never wait for person approval). Verify and close completed items with `todo_done`, drop obsolete/superseded items with `todo_dismiss`, reopen with `todo_start`, or escalate real blockers cleanly.";
/// Single main-bot heartbeat waking hours in the person's local timezone (07:00–23:00; quiet overnight unless urgent P0/P1).
const WAKING_START_HOUR: u32 = 7;
const WAKING_END_HOUR: u32 = 23;
/// Pre-computed SQLite Fleet Mission Digest budget: strictly < 3 KB (3,072 bytes) so all awake bots render.
pub(crate) const FLEET_DIGEST_MAX_BYTES: usize = 3_000;
/// The chief of staff's "Waiting on bots" block, beside the digest and never at its expense (#todo-6729).
const WAITING_MAX_BYTES: usize = 1_200;
/// At least this much for one bot's line, so that a line names something even with many bots waiting.
const WAITING_LINE_BYTES: usize = 120;
/// Room for "(+NN more bots)".
const WAITING_MORE_BYTES: usize = 24;
const WAITING_HEADER: &str = "Waiting on bots (ids only; to wake a bot for one, give its id in `about` of `mission_wake`, once in 24 h):";
/// A plain message that never reached its bot (it slept) is no news after a week.
const WAITING_TELL_MS: i64 = 7 * 86_400_000;
/// The same bot is not woken for the same thing twice within this time.
const ABOUT_COOLDOWN_MS: i64 = 24 * 3_600_000;
const MAX_ABOUT: usize = 8;
/// Marks what the person kept in a mission's journal. The bot's own notes cannot start with it.
const PERSON_NOTE: &str = "From the person: ";
/// Per-bot digest line character cap so every awake worker bot renders compactly without truncation.
pub(crate) const FLEET_DIGEST_LINE_MAX_CHARS: usize = 160;
/// A cycle is typed as one task: Core takes at most 16 KB.
pub(super) const REQUEST_BYTES: usize = crate::core::MAX_TASK_BYTES - 1;
/// Enough for the short cycle that fetches its context via MCP.
pub(super) const MIN_REQUEST_BYTES: usize = 512;
/// Minimum room reserved for journal + Mission board when choosing full vs compact fixed guidance
/// for the chief of staff (and when deciding whether to inline the Fleet Mission Digest).
const CHIEF_CONTEXT_RESERVE_BYTES: usize = 1_800;
/// Minimum room reserved for the mission journal when a non-main bot has journal entries.
const WORKER_CONTEXT_RESERVE_BYTES: usize = 900;

/// How a bot's mission wakes for cycles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WakeMode {
    /// Woken on demand by the chief of staff (`mission_wake`) or event-driven wakes; no blind self-timer.
    MainDirected,
    /// Standalone periodic heartbeat timer (default for the main bot; optional per-bot override).
    SelfTimer,
}

impl WakeMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::MainDirected => "main_directed",
            Self::SelfTimer => "self_timer",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "main_directed" => Some(Self::MainDirected),
            "self_timer" => Some(Self::SelfTimer),
            _ => None,
        }
    }
}

/// Structured cycle value reported by a bot for deterministic auto-backoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CycleValue {
    Productive,
    Blocked,
    NoOp,
}

impl CycleValue {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Productive => "productive",
            Self::Blocked => "blocked",
            Self::NoOp => "no_op",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "productive" => Some(Self::Productive),
            "blocked" => Some(Self::Blocked),
            "no_op" => Some(Self::NoOp),
            _ => None,
        }
    }
}

pub(crate) fn backoff_duration_ms(consecutive_low_value: i64) -> i64 {
    match consecutive_low_value {
        ..=0 => 0,
        1 => BACKOFF_1_MS,
        2 => BACKOFF_2_MS,
        _ => BACKOFF_3_MS,
    }
}

/// The person chose the rhythm of a `self_timer` mission, so its backoff stretches that: 2x, 3x, then 4x the interval.
pub(crate) fn timer_backoff_ms(interval_seconds: i64, consecutive_low_value: i64) -> i64 {
    if consecutive_low_value <= 0 {
        return 0;
    }
    let intervals = consecutive_low_value.saturating_add(1).min(TIMER_BACKOFF_INTERVALS);
    let longest = interval_seconds.max(TIMER_BACKOFF_MAX_SECONDS);
    interval_seconds.saturating_mul(intervals).min(longest).saturating_mul(1_000)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    // A bot used to goals may write their words; a mission has no "complete".
    #[serde(alias = "complete")]
    Progress,
    NoProgress,
    Failed,
    Blocked,
}

/// One number the mission is judged by, as a cycle reports it.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(crate) struct Reading {
    name: String,
    value: f64,
    #[serde(default)]
    unit: String,
}

impl Reading {
    fn cleaned(&self) -> Option<Self> {
        let name = clean(&self.name, 60)?.replace('\n', " ");
        let unit = clean(&self.unit, 24).unwrap_or_default().replace('\n', " ");
        self.value.is_finite().then_some(Self { name, value: self.value, unit })
    }
}

/// The last line of a cycle's reply.
#[derive(Clone, Debug, Deserialize)]
struct Report {
    cycle: String,
    outcome: Outcome,
    did: String,
    #[serde(default)]
    value: Option<CycleValue>,
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    learned: Option<String>,
    #[serde(default)]
    question: Option<String>,
    #[serde(default)]
    metrics: Vec<Reading>,
}

impl Report {
    /// The report and what the bot wrote before it (plain trailing JSON line or trailing ```json fence).
    fn read(reply: &str) -> Option<(Self, String)> {
        let text = reply.trim();
        let start = text.rfind('\n').map_or(0, |at| at + 1);
        let last = text[start..].trim();
        if let Ok(report) = serde_json::from_str::<Self>(last) {
            return (!report.did.trim().is_empty()).then(|| (report, text[..start].trim().to_owned()));
        }
        if last.len() >= 3 && last.chars().all(|c| c == '`') {
            let ticks = last.len();
            let before_close = text[..start].trim_end_matches(['\r', '\n']);
            let mut cursor = before_close.len();
            while cursor > 0 {
                let line_start = before_close[..cursor].rfind('\n').map_or(0, |at| at + 1);
                let line = before_close[line_start..cursor].trim();
                let open_ticks = line.chars().take_while(|&c| c == '`').count();
                if open_ticks >= ticks {
                    let lang = line[open_ticks..].trim();
                    if lang.is_empty() || lang.eq_ignore_ascii_case("json") {
                        let body = before_close[cursor..].trim();
                        if let Ok(report) = serde_json::from_str::<Self>(body) {
                            return (!report.did.trim().is_empty())
                                .then(|| (report, before_close[..line_start].trim().to_owned()));
                        }
                    }
                    break;
                }
                if line_start == 0 {
                    break;
                }
                cursor = line_start - 1;
            }
        }
        None
    }
}

/// A metric over the mission's life, for the app and for the cycle's prompt.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Metric {
    pub name: String,
    pub unit: String,
    pub first: f64,
    pub latest: f64,
    /// The newest reading that is at least a week old.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub week_ago: Option<f64>,
    pub readings: i64,
    pub latest_ms: i64,
}

/// A line of the mission's journal.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Entry {
    pub id: i64,
    pub cycle: i64,
    /// `did`, `learned`, `note`, `question`, `missed`, `signal`, `changed`, `skipped_all_quiet`, `skipped_quiet_hours`, or `rate`.
    pub kind: String,
    pub text: String,
    pub at_ms: i64,
}

/// A mission as the app shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Mission {
    pub id: i64,
    pub bot: String,
    pub objective: String,
    /// `active` or `stopped` (legacy rows before v158 could be `paused`).
    pub state: String,
    /// Legacy pause reason; always `None` after v158 (missions cannot be paused).
    pub pause: Option<String>,
    pub interval_seconds: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_budget_usd: Option<f64>,
    pub spent_today_usd: f64,
    pub cycle: i64,
    /// When the next cycle is due.
    pub next_ms: i64,
    /// A cycle is with the bot's agent now.
    pub running: bool,
    /// Cycles in a row without a new result.
    pub stalls: i64,
    pub missed: i64,
    /// What the last cycle did.
    pub detail: String,
    /// What the bot planned for the next cycle.
    pub next_step: String,
    pub report_due_ms: i64,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// `main_directed` (woken by chief of staff) or `self_timer` (standalone heartbeat).
    pub wake_mode: WakeMode,
    /// Value reported by the most recent cycle: `productive`, `blocked` or `no_op`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_cycle_value: Option<CycleValue>,
    /// Consecutive `blocked` / `no_op` cycles driving deterministic auto-backoff (`Mission::low_value_backoff_ms`).
    pub consecutive_low_value: i64,
    /// Backoff expiry timestamp (ms since epoch), cleared instantly on human/card/trigger/todo events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backoff_until_ms: Option<i64>,
    /// Last time the chief of staff nudged this bot via `mission_wake --cleanup` (24h anti-spam cooldown).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_cleanup_nudge_ms: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<Metric>,
    #[serde(skip)]
    attempt: Option<String>,
    #[serde(skip)]
    late_attempt: Option<String>,
    #[serde(skip)]
    outbox: Option<i64>,
    #[serde(skip)]
    tries: i64,
    #[serde(skip)]
    format_retried: bool,
    #[serde(skip)]
    reporting: bool,
    #[serde(skip)]
    spend_day: Option<String>,
    #[serde(skip)]
    last_spend_usd: Option<f64>,
    #[serde(skip)]
    changed_ms: Option<i64>,
    #[serde(skip)]
    wake_pending: bool,
    #[serde(skip)]
    wake_focus: Option<String>,
    #[serde(skip)]
    pub(crate) wake_at_ms: Option<i64>,
    #[serde(skip)]
    pub(crate) wake_open_todos: Option<i64>,
    #[serde(skip)]
    pub(crate) wake_stale_todos: Option<i64>,
}

const MISSION: &str = "id,bot,objective,state,pause,interval_seconds,daily_budget_usd,cycle,next_ms,attempt,late_attempt,outbox,tries,reporting,stalls,missed,detail,next_step,spend_day,spent_today_usd,last_spend_usd,report_due_ms,changed_ms,created_ms,updated_ms,format_retried,wake_mode,last_cycle_value,consecutive_low_value,backoff_until_ms,wake_pending,wake_focus,last_cleanup_nudge_ms,wake_at_ms,wake_open_todos,wake_stale_todos";

fn read_mission(row: &Row<'_>) -> rusqlite::Result<Mission> {
    let attempt: Option<String> = row.get(9)?;
    let reporting: i64 = row.get(13)?;
    let wake_mode_raw: String = row.get(26)?;
    let last_value_raw: Option<String> = row.get(27)?;
    let wake_pending: i64 = row.get(30)?;
    Ok(Mission {
        id: row.get(0)?,
        bot: row.get(1)?,
        objective: row.get(2)?,
        state: row.get(3)?,
        pause: row.get(4)?,
        interval_seconds: row.get(5)?,
        daily_budget_usd: row.get(6)?,
        cycle: row.get(7)?,
        next_ms: row.get(8)?,
        running: attempt.is_some(),
        attempt,
        late_attempt: row.get(10)?,
        outbox: row.get(11)?,
        format_retried: row.get(25)?,
        tries: row.get(12)?,
        reporting: reporting != 0,
        stalls: row.get(14)?,
        missed: row.get(15)?,
        detail: row.get(16)?,
        next_step: row.get(17)?,
        spend_day: row.get(18)?,
        spent_today_usd: row.get(19)?,
        last_spend_usd: row.get(20)?,
        report_due_ms: row.get(21)?,
        changed_ms: row.get(22)?,
        created_ms: row.get(23)?,
        updated_ms: row.get(24)?,
        wake_mode: WakeMode::parse(&wake_mode_raw).unwrap_or(WakeMode::MainDirected),
        last_cycle_value: last_value_raw.as_deref().and_then(CycleValue::parse),
        consecutive_low_value: row.get(28)?,
        backoff_until_ms: row.get(29)?,
        last_cleanup_nudge_ms: row.get(32)?,
        wake_pending: wake_pending != 0,
        wake_focus: row.get(31)?,
        wake_at_ms: row.get(33)?,
        wake_open_todos: row.get(34)?,
        wake_stale_todos: row.get(35)?,
        metrics: Vec::new(),
    })
}

fn save(ctx: &Ctx<'_>, mission: &Mission) -> rusqlite::Result<()> {
    ctx.db.execute(
        "UPDATE bot_missions SET objective=?2,state=?3,pause=?4,interval_seconds=?5,daily_budget_usd=?6,cycle=?7,
                next_ms=?8,attempt=?9,late_attempt=?10,outbox=?11,tries=?12,reporting=?13,stalls=?14,missed=?15,
                detail=?16,next_step=?17,spend_day=?18,spent_today_usd=?19,last_spend_usd=?20,report_due_ms=?21,
                changed_ms=?22,updated_ms=?23,format_retried=?24,wake_mode=?25,last_cycle_value=?26,
                consecutive_low_value=?27,backoff_until_ms=?28,wake_pending=?29,wake_focus=?30,
                last_cleanup_nudge_ms=?31,wake_at_ms=?32,wake_open_todos=?33,wake_stale_todos=?34 WHERE id=?1",
        params![
            mission.id,
            mission.objective,
            mission.state,
            mission.pause,
            mission.interval_seconds,
            mission.daily_budget_usd,
            mission.cycle,
            mission.next_ms,
            mission.attempt,
            mission.late_attempt,
            mission.outbox,
            mission.tries,
            i64::from(mission.reporting),
            mission.stalls,
            mission.missed,
            mission.detail,
            mission.next_step,
            mission.spend_day,
            mission.spent_today_usd,
            mission.last_spend_usd,
            mission.report_due_ms,
            mission.changed_ms,
            ctx.now,
            mission.format_retried,
            mission.wake_mode.as_str(),
            mission.last_cycle_value.map(CycleValue::as_str),
            mission.consecutive_low_value,
            mission.backoff_until_ms,
            i64::from(mission.wake_pending),
            mission.wake_focus,
            mission.last_cleanup_nudge_ms,
            mission.wake_at_ms,
            mission.wake_open_todos,
            mission.wake_stale_todos
        ],
    )?;
    Ok(())
}

fn one(db: &rusqlite::Connection, id: i64) -> rusqlite::Result<Option<Mission>> {
    db.query_row(&format!("SELECT {MISSION} FROM bot_missions WHERE id=?1"), [id], read_mission)
        .optional()
}

/// The bot's mission that is active or paused.
fn live(db: &rusqlite::Connection, bot: &str) -> rusqlite::Result<Option<Mission>> {
    db.query_row(
        &format!("SELECT {MISSION} FROM bot_missions WHERE bot=?1 AND state IN ('active','paused')"),
        [bot],
        read_mission,
    )
    .optional()
}

/// The bot's newest mission, also one that was stopped, with its metrics.
pub(crate) fn latest(db: &rusqlite::Connection, bot: &str, now: i64) -> rusqlite::Result<Option<Mission>> {
    let Some(mut mission) = db
        .query_row(
            &format!("SELECT {MISSION} FROM bot_missions WHERE bot=?1 ORDER BY id DESC LIMIT 1"),
            [bot],
            read_mission,
        )
        .optional()?
    else {
        return Ok(None);
    };
    mission.metrics = metrics(db, mission.id, now)?;
    Ok(Some(mission))
}

/// Every bot's newest mission, for the app's feed.
pub(crate) fn latest_all(db: &rusqlite::Connection, now: i64) -> rusqlite::Result<Vec<Mission>> {
    let mut missions: Vec<Mission> = db
        .prepare_cached(&format!(
            "SELECT {MISSION} FROM bot_missions WHERE id IN (SELECT max(id) FROM bot_missions GROUP BY bot) ORDER BY id"
        ))?
        .query_map([], read_mission)?
        .collect::<Result<_, _>>()?;
    for mission in &mut missions {
        mission.metrics = metrics(db, mission.id, now)?;
    }
    Ok(missions)
}

/// Read for every bot's mission each time the app asks for its feed.
pub(super) const METRICS: &str = "SELECT name,unit,value,at_ms FROM bot_mission_metrics WHERE mission=?1 ORDER BY id";

fn metrics(db: &rusqlite::Connection, mission: i64, now: i64) -> rusqlite::Result<Vec<Metric>> {
    let rows: Vec<(String, String, f64, i64)> = db
        .prepare_cached(METRICS)?
        .query_map([mission], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut found: Vec<Metric> = Vec::new();
    for (name, unit, value, at_ms) in rows {
        let at = match found.iter().position(|metric| metric.name.eq_ignore_ascii_case(&name)) {
            Some(at) => at,
            None if found.len() < METRIC_NAMES => {
                found.push(Metric { name, unit: unit.clone(), first: value, latest: value, week_ago: None, readings: 0, latest_ms: at_ms });
                found.len() - 1
            }
            None => continue,
        };
        let metric = &mut found[at];
        metric.latest = value;
        metric.latest_ms = at_ms;
        metric.readings += 1;
        if !unit.is_empty() {
            metric.unit = unit;
        }
        if at_ms <= now - REPORT_MS {
            metric.week_ago = Some(value);
        }
    }
    Ok(found)
}

/// The mission's journal, newest last.
pub(crate) fn journal(db: &rusqlite::Connection, mission: i64, limit: i64) -> rusqlite::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = db
        .prepare_cached("SELECT id,cycle,kind,text,at_ms FROM bot_mission_log WHERE mission=?1 ORDER BY id DESC LIMIT ?2")?
        .query_map(params![mission, limit], read_entry)?
        .collect::<Result<_, _>>()?;
    entries.reverse();
    Ok(entries)
}

fn read_entry(row: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry { id: row.get(0)?, cycle: row.get(1)?, kind: row.get(2)?, text: row.get(3)?, at_ms: row.get(4)? })
}

fn log(ctx: &Ctx<'_>, mission: &Mission, kind: &str, text: &str) -> rusqlite::Result<()> {
    let Some(text) = clean(text, TEXT_CHARS) else {
        return Ok(());
    };
    log_whole(ctx, mission, kind, &text)
}

/// Journals `text` as it is; the caller has cleaned and measured it.
fn log_whole(ctx: &Ctx<'_>, mission: &Mission, kind: &str, text: &str) -> rusqlite::Result<()> {
    ctx.db.execute(
        "INSERT INTO bot_mission_log (mission,cycle,kind,text,at_ms) VALUES (?1,?2,?3,?4,?5)",
        params![mission.id, mission.cycle, kind, text, ctx.now],
    )?;
    Ok(())
}

fn told(ctx: &Ctx<'_>, mission: &Mission, line: &str, notify: bool) -> rusqlite::Result<()> {
    let about = About { code: Some("mission"), ..About::default() };
    entry(ctx, &mission.bot, "notice", line, about, true, notify)?;
    Ok(())
}

/// The main bot, when it is another bot than this one: the chief of staff hears of it first.
fn chief(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<Option<Bot>> {
    Ok(super::main_bot(ctx.db)?.filter(|main| main.id != bot && !main.sleeping))
}

fn tell_chief(ctx: &Ctx<'_>, bot: &str, key: &str, text: &str) -> rusqlite::Result<bool> {
    if chief(ctx, bot)?.is_none() {
        return Ok(false);
    }
    plans::flag(ctx, "mission", key, text)?;
    Ok(true)
}

fn day(at_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms)
        .map(|at| at.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn next_utc_midnight_ms(now_ms: i64) -> i64 {
    const DAY_MS: i64 = 86_400_000;
    (now_ms.div_euclid(DAY_MS) + 1) * DAY_MS
}

fn every(seconds: i64) -> String {
    let seconds = u64::try_from(seconds).unwrap_or(0);
    if seconds >= 86_400 && seconds.is_multiple_of(86_400) {
        let days = seconds / 86_400;
        return format!("{days} day{}", if days == 1 { "" } else { "s" });
    }
    notes::span(seconds)
}

fn number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 { format!("{value:.0}") } else { format!("{value:.2}") }
}

fn token() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 16];
    // The token only tells this cycle's report from another's; a clock stands in if the system has no randomness.
    if SystemRandom::new().fill(&mut bytes).is_err() {
        bytes.copy_from_slice(&crate::history::now().to_le_bytes().repeat(2));
    }
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// What the person may set besides the objective.
#[derive(Clone, Debug, Default)]
pub(crate) struct Options {
    pub interval_seconds: Option<i64>,
    pub daily_budget_usd: Option<f64>,
    /// Take the daily budget away.
    pub no_budget: bool,
    pub wake_mode: Option<WakeMode>,
}

impl Options {
    fn is_empty(&self) -> bool {
        self.interval_seconds.is_none() && self.daily_budget_usd.is_none() && !self.no_budget && self.wake_mode.is_none()
    }
}

/// What the chief of staff sets on a mission besides its direction (`mission_set`, `bot mission set`).
/// The daily budget is not among them: money stays with the person.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct WakeSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_mode: Option<WakeMode>,
    /// The open Todos the running cleanup cycle is measured against (`Mission::wake_open_todos`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_open_todos: Option<i64>,
    /// The stalling Todos the running cleanup cycle is measured against (`Mission::wake_stale_todos`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_stale_todos: Option<i64>,
}

impl WakeSettings {
    pub(crate) fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Whether `mission` (none: it is about to be set) takes these. `own` is the chief of staff's own mission.
    fn checked(&self, mission: Option<&Mission>, own: bool) -> Result<(), String> {
        if self.interval_seconds.is_some_and(|interval| !(MIN_INTERVAL..=MAX_INTERVAL).contains(&interval)) {
            return Err(RHYTHM_RANGE.into());
        }
        if own && self.wake_mode == Some(WakeMode::MainDirected) {
            return Err("Your own mission stays on `self_timer`: no other bot can wake it.".into());
        }
        let counts = [self.wake_open_todos, self.wake_stale_todos];
        if counts.iter().flatten().any(|count| !(0..=MAX_WAKE_TODOS).contains(count)) {
            return Err(format!("Give `wake_open_todos` and `wake_stale_todos` as whole numbers from 0 to {MAX_WAKE_TODOS}."));
        }
        // The next wake counts the Todos itself, so a count saved between cycles would change nothing.
        if counts.iter().any(Option::is_some)
            && !mission.is_some_and(|mission| mission.attempt.is_some() && mission.in_cleanup_cycle())
        {
            return Err("`wake_open_todos` and `wake_stale_todos` correct what a running cleanup cycle is measured against, and none is running. `mission_wake` with `cleanup` counts them itself.".into());
        }
        Ok(())
    }

    /// Puts the settings on the mission and says what changed.
    fn apply(&self, mission: &mut Mission, now: i64) -> Vec<String> {
        let mut changed = Vec::new();
        if let Some(interval) = self.interval_seconds.filter(|interval| *interval != mission.interval_seconds) {
            changed.push(format!("a cycle every {} (was {})", every(interval), every(mission.interval_seconds)));
            mission.set_interval(interval, now);
        }
        if let Some(wake_mode) = self.wake_mode.filter(|wake_mode| *wake_mode != mission.wake_mode) {
            changed.push(format!("wake mode {} (was {})", wake_mode.as_str(), mission.wake_mode.as_str()));
            mission.set_wake_mode(wake_mode, now);
        }
        for (what, wanted, count) in [
            ("open", self.wake_open_todos, &mut mission.wake_open_todos),
            ("stalling", self.wake_stale_todos, &mut mission.wake_stale_todos),
        ] {
            if wanted.is_some() && wanted != *count {
                let number = |count: Option<i64>| count.map_or_else(|| "not counted".to_owned(), |count| count.to_string());
                changed.push(format!("{what} Todos at the wake {} (was {})", number(wanted), number(*count)));
                *count = wanted;
            }
        }
        changed
    }
}

/// Instant 0-token backoff reset: clears backoff_until_ms and consecutive_low_value
/// for any live mission on `bot`.
pub(crate) fn reset_backoff(db: &rusqlite::Connection, bot: &str, now: i64) -> rusqlite::Result<usize> {
    db.execute(
        "UPDATE bot_missions
         SET backoff_until_ms = NULL, consecutive_low_value = 0, updated_ms = ?2
         WHERE bot = ?1 AND state IN ('active', 'paused')
           AND (backoff_until_ms IS NOT NULL OR consecutive_low_value != 0)",
        params![bot, now],
    )
}

/// Whether `now_ms` falls within waking hours (`07:00..23:00`) in the person's local timezone.
pub(crate) fn in_waking_hours(now_ms: i64, zone: chrono_tz::Tz) -> bool {
    let Some(dt) = chrono::DateTime::from_timestamp_millis(now_ms) else {
        return true;
    };
    let hour = dt.with_timezone(&zone).hour();
    (WAKING_START_HOUR..WAKING_END_HOUR).contains(&hour)
}

/// The next 07:00 local time in `zone` at or after `now_ms`.
fn next_waking_ms(now_ms: i64, zone: chrono_tz::Tz) -> i64 {
    let Some(dt) = chrono::DateTime::from_timestamp_millis(now_ms) else {
        return now_ms + 3_600_000;
    };
    let local = dt.with_timezone(&zone);
    let target_date = if local.hour() < WAKING_START_HOUR {
        local.date_naive()
    } else {
        match local.date_naive().succ_opt() {
            Some(next) => next,
            None => return now_ms + 3_600_000,
        }
    };
    let local_wake = zone
        .with_ymd_and_hms(
            target_date.year(),
            target_date.month(),
            target_date.day(),
            WAKING_START_HOUR,
            0,
            0,
        )
        .earliest()
        .or_else(|| {
            zone.with_ymd_and_hms(
                target_date.year(),
                target_date.month(),
                target_date.day(),
                WAKING_START_HOUR + 1,
                0,
                0,
            )
            .earliest()
        });
    local_wake
        .map(|at| at.timestamp_millis().max(now_ms + 60_000))
        .unwrap_or(now_ms + 3_600_000)
}

/// Returns true when any word-boundary token (delimited by non-alphanumeric, non-underscore chars)
/// in `text` matches one of `tokens` case-insensitively.
fn has_delimited_token(text: &str, tokens: &[&str]) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|word| tokens.iter().any(|tok| word.eq_ignore_ascii_case(tok)))
}

/// Zero-token check for urgent P0/P1 work that overrides overnight quiet hours / all-quiet skip.
fn has_urgent_work(db: &rusqlite::Connection) -> rusqlite::Result<bool> {
    has_urgent_work_since(db, None)
}

/// Zero-token check for urgent conditions. When `since_ms` is `Some(ts)` (overnight quiet-hours gate),
/// `trigger_events` and P1/URGENT todos must be newer than `ts` (while active P0 incidents and
/// `missed >= 2` urgent missions always override quiet hours).
fn has_urgent_work_since(db: &rusqlite::Connection, since_ms: Option<i64>) -> rusqlite::Result<bool> {
    let urgent_trigger: bool = db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM trigger_events e
               JOIN triggers t ON t.id = e.trigger_id
               JOIN bots b ON b.id = t.owner_bot
              WHERE lower(e.severity) IN ('urgent', 'critical', 'high', 'p0', 'p1')
                AND e.state IN ('pending', 'dispatched') AND {NOT_PAUSED}
                AND (?1 IS NULL OR e.created_ms > ?1)
                AND b.removed_ms IS NULL AND NOT b.sleeping)"
        ),
        [since_ms],
        |r| r.get(0),
    )?;
    if urgent_trigger {
        return Ok(true);
    }
    // Any awake active bot with missed >= 2 on an urgent / P0 mission overrides quiet hours.
    let mut missed_stmt = db.prepare_cached(
        "SELECT m.bot, m.objective FROM bot_missions m
           JOIN bots b ON b.id = m.bot
          WHERE m.state = 'active' AND m.missed >= 2
            AND b.removed_ms IS NULL AND NOT b.sleeping",
    )?;
    let mut missed_rows = missed_stmt.query([])?;
    while let Some(row) = missed_rows.next()? {
        let bot_id: String = row.get(0)?;
        let objective: String = row.get(1)?;
        if has_delimited_token(&objective, &["p0", "p1", "urgent", "critical", "incident"])
            || bot_has_urgent_todo(db, &bot_id)?
        {
            return Ok(true);
        }
    }
    let mut stmt = db.prepare_cached(
        "SELECT t.title, coalesce(t.detail, ''), t.created_ms FROM bot_todos t
           JOIN bots b ON b.id = t.bot
          WHERE b.removed_ms IS NULL AND NOT b.sleeping
            AND t.source IN ('user', 'bot')
            AND t.status IN ('queued', 'in_progress')
            AND NOT EXISTS (
                SELECT 1 FROM bot_todo_cleanup_added a
                WHERE a.todo_id = t.id AND t.status = 'queued' AND t.updated_ms = a.created_ms
            )
            AND NOT (t.status = 'queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = t.id))
            AND NOT EXISTS (
                SELECT 1 FROM bot_todo_deps d
                JOIN bot_todos dep ON dep.id = d.depends_on_id
                WHERE d.todo_id = t.id AND dep.status NOT IN ('done', 'dismissed')
            )
            AND (upper(t.title) LIKE '%P0%' OR upper(t.title) LIKE '%P1%'
                 OR upper(coalesce(t.detail, '')) LIKE '%P0%' OR upper(coalesce(t.detail, '')) LIKE '%P1%'
                 OR upper(t.title) LIKE '%URGENT%')",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let title: String = row.get(0)?;
        let detail: String = row.get(1)?;
        let created_ms: i64 = row.get(2)?;
        if has_delimited_token(&title, &["p0"]) || has_delimited_token(&detail, &["p0"]) {
            return Ok(true);
        }
        let is_new = since_ms.is_none_or(|since| created_ms > since);
        if is_new
            && (has_delimited_token(&title, &["p1", "urgent"])
                || has_delimited_token(&detail, &["p1"]))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn bot_has_urgent_todo(db: &rusqlite::Connection, bot_id: &str) -> rusqlite::Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT t.title, coalesce(t.detail, '') FROM bot_todos t
          WHERE t.bot = ?1
            AND t.source IN ('user', 'bot')
            AND t.status IN ('queued', 'in_progress')
            AND NOT EXISTS (
                SELECT 1 FROM bot_todo_cleanup_added a
                WHERE a.todo_id = t.id AND t.status = 'queued' AND t.updated_ms = a.created_ms
            )
            AND NOT (t.status = 'queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = t.id))
            AND (upper(t.title) LIKE '%P0%' OR upper(t.title) LIKE '%P1%'
                 OR upper(coalesce(t.detail, '')) LIKE '%P0%' OR upper(coalesce(t.detail, '')) LIKE '%P1%'
                 OR upper(t.title) LIKE '%URGENT%')",
    )?;
    let mut rows = stmt.query([bot_id])?;
    while let Some(row) = rows.next()? {
        let title: String = row.get(0)?;
        let detail: String = row.get(1)?;
        if has_delimited_token(&title, &["p0", "p1", "urgent"])
            || has_delimited_token(&detail, &["p0", "p1"])
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Zero-token per-bot "new since last wake" delta counts (Gap 1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct NewDelta {
    pub person: usize,
    pub msgs: usize,
    pub open_in: usize,
    pub cards_ans: usize,
    pub trig: usize,
    pub todos_new: usize,
}

impl NewDelta {
    pub(crate) fn total(self) -> usize {
        self.person + self.msgs + self.cards_ans + self.trig + self.todos_new
    }

    pub(crate) fn has_any(self) -> bool {
        self.total() > 0 || self.open_in > 0
    }

    /// Actionable arrivals that immediately reset backoff (Gap 1.2).
    pub(crate) fn is_actionable(self) -> bool {
        self.person > 0
            || self.cards_ans > 0
            || self.trig > 0
            || self.todos_new > 0
            || self.open_in > 0
    }

    fn format_compact(self) -> Option<String> {
        let mut parts = Vec::new();
        if self.person > 0 {
            parts.push(format!("person={}", self.person));
        }
        if self.msgs > 0 || self.open_in > 0 {
            if self.open_in > 0 {
                parts.push(format!("msgs={}({}open)", self.msgs, self.open_in));
            } else {
                parts.push(format!("msgs={}", self.msgs));
            }
        }
        if self.cards_ans > 0 {
            parts.push(format!("cards_ans={}", self.cards_ans));
        }
        if self.trig > 0 {
            parts.push(format!("trig={}", self.trig));
        }
        if self.todos_new > 0 {
            parts.push(format!("todos={}", self.todos_new));
        }
        (!parts.is_empty()).then(|| format!("new:{}", parts.join(",")))
    }
}

/// One bot's row in the pre-computed 0-token Fleet Mission Digest.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct FleetDigestEntry {
    pub bot: String,
    pub sleeping: bool,
    #[serde(skip)]
    expanded_sleeping: bool,
    pub ready_todos: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_todo: Option<String>,
    /// Genuine non-helper `in_review` Todos (`status = 'in_review' AND source != 'helper'`).
    pub in_review_todos: usize,
    /// Age in hours of oldest orphaned >48h non-helper `in_review` Todo when `open_person_cards == 0`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orphaned_in_review_hours: Option<f64>,
    /// Stalling `queued`/`in_progress` Todos (>24h untouched, or >6h `in_progress` with no active helper/handoff).
    pub stale_todos: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_oldest_hours: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_stale_todo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_cleanup_nudge_ms: Option<i64>,
    /// True when an awake active bot has stalling or orphaned >48h `in_review` Todos and no active 24h cooldown.
    pub cleanup_due: bool,
    pub open_person_cards: usize,
    pub new_delta: NewDelta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_cycle_value: Option<CycleValue>,
    pub consecutive_low_value: i64,
    pub missed: i64,
    pub over_budget: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backoff_remaining_hours: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hours_since_last_wake: Option<f64>,
    pub eligible: bool,
    pub skip_recommended: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub next_step: String,
}

/// Pre-computed SQLite Fleet Mission Digest (<3 KB, 0 LLM tokens).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FleetDigest {
    pub entries: Vec<FleetDigestEntry>,
    pub eligible_count: usize,
    pub cleanup_due_count: usize,
    pub main_ready_todos: usize,
    pub main_stale_todos: usize,
    pub worker_count: usize,
    pub text: String,
}

struct StaleTodos {
    count: usize,
    oldest_age_hours: Option<f64>,
    top_title: Option<String>,
}

struct InReviewTodos {
    count: usize,
    oldest_stale_hours: Option<f64>,
}

fn compact_hours(h: f64) -> String {
    let rounded = (h.max(0.0) * 10.0).round() / 10.0;
    if rounded.fract() == 0.0 {
        format!("{rounded:.0}h")
    } else {
        format!("{rounded:.1}h")
    }
}

fn last_cycle_ms(db: &rusqlite::Connection, mission_id: i64) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached(
        "SELECT max(at_ms) FROM bot_mission_log WHERE mission=?1 AND kind IN ('did','signal')",
    )?
    .query_row([mission_id], |r| r.get(0))
    .optional()
    .map(Option::flatten)
}

/// When the mission's newest cycle was started: its prompt shows everything until then, so what came later is new,
/// also while that cycle still ran.
fn last_cycle_start_ms(db: &rusqlite::Connection, mission: &Mission) -> rusqlite::Result<Option<i64>> {
    let started: Option<i64> = db
        .prepare_cached(
            "SELECT max(created_ms) FROM bot_outbox WHERE mission=?1 AND state IN ('typed','typing','pending')",
        )?
        .query_row([mission.id], |r| r.get(0))?;
    match started {
        Some(at) => Ok(Some(at)),
        None => last_wake_ms(db, mission),
    }
}

fn last_rate_ms(db: &rusqlite::Connection, mission_id: i64) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached(
        "SELECT max(at_ms) FROM bot_mission_log WHERE mission=?1 AND kind='rate'",
    )?
    .query_row([mission_id], |r| r.get(0))
    .optional()
    .map(Option::flatten)
}

/// Delta watermark for a mission. When backoff is active, also include `last_rate_ms` and
/// `mission.updated_ms` so a `did`-less `no_op`/`blocked` report or chief rating advances the
/// watermark and pre-existing arrivals before that report/rating cannot wipe the newly-set backoff.
fn delta_since_ms(db: &rusqlite::Connection, mission: &Mission, now: i64) -> rusqlite::Result<i64> {
    let mut watermark = last_cycle_ms(db, mission.id)?;
    if mission.backoff_until_ms.is_some() || mission.consecutive_low_value != 0 {
        if let Some(rated_at) = last_rate_ms(db, mission.id)? {
            watermark = Some(watermark.map_or(rated_at, |w| w.max(rated_at)));
        }
        watermark = Some(watermark.map_or(mission.updated_ms, |w| w.max(mission.updated_ms)));
    }
    Ok(watermark.unwrap_or_else(|| now.saturating_sub(NEW_DELTA_FALLBACK_MS)))
}

fn new_delta_for_bot(
    db: &rusqlite::Connection,
    bot_id: &str,
    since_ms: i64,
) -> rusqlite::Result<NewDelta> {
    let person: i64 = db
        .prepare_cached(
            "SELECT count(*) FROM person_pending WHERE bot = ?1 AND created_at_ms > ?2",
        )?
        .query_row(params![bot_id, since_ms], |r| r.get(0))?;
    let msgs: i64 = db
        .prepare_cached(
            "SELECT count(*) FROM bot_messages
             WHERE receiver = ?1 AND kind IN ('handoff','ask','tell') AND sent_ms > ?2",
        )?
        .query_row(params![bot_id, since_ms], |r| r.get(0))?;
    let open_in: i64 = db
        .prepare_cached(
            "SELECT count(*) FROM bot_messages
             WHERE receiver = ?1
               AND kind IN ('handoff','ask')
               AND state IN ('open','sent','delivered','accepted')
               AND sent_ms > ?2",
        )?
        .query_row(params![bot_id, since_ms], |r| r.get(0))?;
    let cards_ans: i64 = db
        .prepare_cached(
            "SELECT count(*) FROM bot_cards
             WHERE bot = ?1 AND state IN ('answered','answered_in_chat')
               AND closed_ms IS NOT NULL AND closed_ms > ?2",
        )?
        .query_row(params![bot_id, since_ms], |r| r.get(0))?;
    let trig: i64 = db
        .prepare_cached(&format!(
            "SELECT count(*) FROM trigger_events e
             JOIN triggers t ON t.id = e.trigger_id
             WHERE t.owner_bot = ?1
               AND e.state NOT IN ('suppressed','ignored','dropped') AND {NOT_PAUSED}
               AND e.created_ms > ?2"
        ))?
        .query_row(params![bot_id, since_ms], |r| r.get(0))?;
    let todos_new: i64 = db
        .prepare_cached(
            "SELECT count(*) FROM bot_todos t
             WHERE t.bot = ?1
               AND coalesce(t.source, 'bot') != 'helper'
               AND t.status IN ('queued','in_progress')
               AND t.created_ms > ?2
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todo_cleanup_added a
                   WHERE a.todo_id = t.id AND t.status = 'queued' AND t.updated_ms = a.created_ms
               )
               AND NOT (t.status = 'queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = t.id))
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todo_deps d
                   JOIN bot_todos dep ON dep.id = d.depends_on_id
                   WHERE d.todo_id = t.id AND dep.status NOT IN ('done', 'dismissed')
               )",
        )?
        .query_row(params![bot_id, since_ms], |r| r.get(0))?;
    Ok(NewDelta {
        person: person.max(0) as usize,
        msgs: msgs.max(0) as usize,
        open_in: open_in.max(0) as usize,
        cards_ans: cards_ans.max(0) as usize,
        trig: trig.max(0) as usize,
        todos_new: todos_new.max(0) as usize,
    })
}

fn has_critical_trigger_since(
    db: &rusqlite::Connection,
    bot_id: &str,
    since_ms: i64,
) -> rusqlite::Result<bool> {
    db.prepare_cached(&format!(
        "SELECT EXISTS(
             SELECT 1 FROM trigger_events e
             JOIN triggers t ON t.id = e.trigger_id
             WHERE t.owner_bot = ?1
               AND lower(e.severity) IN ('urgent','critical','high','p0','p1')
               AND e.state IN ('pending','dispatched') AND {NOT_PAUSED}
               AND e.created_ms > ?2
         )"
    ))?
    .query_row(params![bot_id, since_ms], |r| r.get(0))
}

fn in_review_todos_for_bot(
    db: &rusqlite::Connection,
    bot_id: &str,
    now: i64,
) -> rusqlite::Result<InReviewTodos> {
    let (count, min_updated): (i64, Option<i64>) = db
        .prepare_cached(
            "SELECT count(*), min(updated_ms)
             FROM bot_todos
             WHERE bot = ?1
               AND status = 'in_review'
               AND coalesce(source, 'bot') != 'helper'",
        )?
        .query_row([bot_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let cutoff = now.saturating_sub(STALE_IN_REVIEW_MS);
    let oldest_stale_hours = min_updated
        .filter(|&updated_ms| count > 0 && updated_ms < cutoff)
        .map(|updated_ms| ((now - updated_ms).max(0) as f64 / 3_600_000.0 * 10.0).round() / 10.0);
    Ok(InReviewTodos {
        count: count.max(0) as usize,
        oldest_stale_hours,
    })
}

fn open_non_helper_todos_count(db: &rusqlite::Connection, bot_id: &str) -> rusqlite::Result<i64> {
    db.prepare_cached(
        "SELECT count(*) FROM bot_todos t
         WHERE bot = ?1
           AND coalesce(source, 'bot') != 'helper'
           AND status IN ('queued','in_progress')
           AND NOT (t.status = 'queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = t.id))",
    )?
    .query_row([bot_id], |r| r.get(0))
}

fn transitioned_non_helper_todos_since(
    db: &rusqlite::Connection,
    bot_id: &str,
    since_ms: i64,
) -> rusqlite::Result<i64> {
    db.prepare_cached(
        "SELECT count(*) FROM bot_todos
         WHERE bot = ?1
           AND coalesce(source, 'bot') != 'helper'
           AND updated_ms >= ?2
           AND (
               status IN ('done','dismissed','in_review','failed')
               OR (status IN ('in_progress','queued') AND created_ms < ?2)
           )",
    )?
    .query_row(params![bot_id, since_ms], |r| r.get(0))
}

const UNANSWERED_HELPERS_SQL: &str = "WITH candidates AS (
             SELECT h.launch AS id
             FROM journal p
             JOIN helpers h ON h.parent_key = p.launch_key
             WHERE p.agent = ?2
               AND p.launch_key IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todos m
                   WHERE m.helper_launch = h.launch
                     AND m.status IN ('done', 'dismissed', 'failed', 'in_review')
               )
             UNION
             SELECT j.id AS id
             FROM journal j
             JOIN helpers h ON h.launch = j.id
             WHERE j.parent_bot_id = ?1
               AND EXISTS (SELECT 1 FROM journal p WHERE p.launch_key = h.parent_key)
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todos m
                   WHERE m.helper_launch = j.id
                     AND m.status IN ('done', 'dismissed', 'failed', 'in_review')
               )
         )
         SELECT j.launch_key, j.state = 'pending'
         FROM candidates c
         JOIN journal j ON j.id = c.id
         WHERE j.state != 'not_sent'
           AND NOT EXISTS (
               SELECT 1 FROM helper_replies r
               WHERE r.reply_for = j.launch_key
                 AND r.id > j.id
                 AND r.boundary >= coalesce((
                     SELECT max(s.id) FROM journal s
                     WHERE s.core_id = j.core_id
                       AND s.address = j.address
                       AND s.created_ms = j.created_ms
                       AND s.kind = 'task'
                       AND s.state != 'not_sent'
                 ), j.id)
           )";

/// The bot's helpers that were started and have not brought their result: launch key, and whether the launch is still
/// being made. One whose terminal ended without a reply is among them.
fn unanswered_helpers(
    db: &rusqlite::Connection,
    bot_id: &str,
    agent_name: &str,
) -> rusqlite::Result<Vec<(Option<String>, bool)>> {
    // Keep both ownership predicates in separate indexed UNION branches (never a cross-table OR
    // that forces SQLite into a full `SCAN journal` across the multi-GiB journal table).
    db.prepare_cached(UNANSWERED_HELPERS_SQL)?
        .query_map(params![bot_id, agent_name], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

fn has_active_helper_or_handoff(
    db: &rusqlite::Connection,
    bot_id: &str,
    agent_name: &str,
) -> rusqlite::Result<bool> {
    let active_handoff: bool = db
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM bot_messages
                 WHERE (sender = ?1 OR receiver = ?1)
                   AND kind = 'handoff'
                   AND state IN ('open', 'accepted')
             )",
        )?
        .query_row([bot_id], |r| r.get(0))?;
    Ok(active_handoff || !unanswered_helpers(db, bot_id, agent_name)?.is_empty())
}

/// Whether a worker's own heartbeat has nothing to add now, checked without waking it: a message of the person is on
/// its way, it waits for the person's answer with nothing else to do, or it or one of its helpers is at work.
/// `agents` is this look's sample of the terminals; without one only the saved state counts.
fn heartbeat_can_wait(
    db: &rusqlite::Connection,
    bot: &Bot,
    agents: Option<&[crate::core::Terminal]>,
) -> rusqlite::Result<bool> {
    if crate::history::History::has_person_pending_for_bot(db, &bot.id)? {
        return Ok(true);
    }
    let asks_person: bool = db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM bot_cards WHERE bot = ?1 AND state = 'open')")?
        .query_row([&bot.id], |r| r.get(0))?;
    if asks_person && ready_todos_for_bot(db, &bot.id)?.0 == 0 {
        return Ok(true);
    }
    let live: Vec<&crate::core::Terminal> =
        agents.unwrap_or_default().iter().filter(|agent| agent.state == "live").collect();
    let working = live.iter().any(|agent| {
        agent.name.as_deref().is_some_and(|name| super::turn_guard::matches_bot_agent(bot, name))
            && agent.status.as_ref().is_some_and(|status| matches!(status.state.as_str(), "working" | "running"))
            // A command that a finished turn left behind also keeps Core at `working` (#todo-6682).
            && !agent.launch_key().is_some_and(|key| super::desk::latest_turn_replied(db, key))
    });
    if working {
        return Ok(true);
    }
    // A helper whose terminal ended without a reply must not hold the heartbeat for good.
    let helpers = unanswered_helpers(db, &bot.id, &bot.agent_name)?;
    Ok(helpers.iter().any(|(key, starting)| {
        *starting || key.as_deref().is_some_and(|key| live.iter().any(|agent| agent.launch_key() == Some(key)))
    }))
}

fn stale_todos_for_bot(
    db: &rusqlite::Connection,
    bot_id: &str,
    agent_name: &str,
    now: i64,
) -> rusqlite::Result<StaleTodos> {
    let cutoff_24h = now.saturating_sub(STALE_TODO_MS);
    let cutoff_6h = now.saturating_sub(STALE_IN_PROGRESS_MS);
    let mut rows: Vec<(String, String, i64)> = db
        .prepare_cached(
            "SELECT t.title, t.status, t.updated_ms
             FROM bot_todos t
             WHERE t.bot = ?1
               AND t.source IN ('user', 'bot')
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todo_cleanup_added a
                   WHERE a.todo_id = t.id AND t.status = 'queued' AND t.updated_ms = a.created_ms
               )
               AND NOT (t.status = 'queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = t.id))
               AND (
                   (t.status = 'queued' AND t.updated_ms < ?2)
                   OR (t.status = 'in_progress' AND t.updated_ms < ?3)
               )
             ORDER BY t.updated_ms ASC, t.id ASC",
        )?
        .query_map(params![bot_id, cutoff_24h, cutoff_6h], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    // Only check active helpers/handoffs when an `in_progress` todo sits in the 6h..24h window
    // where active work suppresses staleness.
    if rows
        .iter()
        .any(|(_, status, updated_ms)| status == "in_progress" && *updated_ms >= cutoff_24h)
        && has_active_helper_or_handoff(db, bot_id, agent_name)?
    {
        rows.retain(|(_, status, updated_ms)| status != "in_progress" || *updated_ms < cutoff_24h);
    }
    let oldest_age_hours = rows.first().map(|(_, _, updated_ms)| {
        ((now - *updated_ms).max(0) as f64 / 3_600_000.0 * 10.0).round() / 10.0
    });
    let top_title = rows.first().map(|(title, _, _)| plans::one_line(title, 60));
    Ok(StaleTodos {
        count: rows.len(),
        oldest_age_hours,
        top_title,
    })
}

fn ready_todos_for_bot(db: &rusqlite::Connection, bot_id: &str) -> rusqlite::Result<(usize, Option<String>)> {
    let titles: Vec<String> = db
        .prepare_cached(
            "SELECT t.title
             FROM bot_todos t
             WHERE t.bot = ?1
               AND t.source IN ('user', 'bot')
               AND t.status IN ('queued', 'in_progress')
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todo_cleanup_added a
                   WHERE a.todo_id = t.id AND t.status = 'queued' AND t.updated_ms = a.created_ms
               )
               AND NOT (t.status = 'queued' AND EXISTS (SELECT 1 FROM bot_todo_waits w WHERE w.todo_id = t.id))
               AND NOT EXISTS (
                   SELECT 1 FROM bot_todo_deps d
                   JOIN bot_todos dep ON dep.id = d.depends_on_id
                   WHERE d.todo_id = t.id AND dep.status NOT IN ('done', 'dismissed')
               )
             ORDER BY
               CASE t.status WHEN 'in_progress' THEN 0 ELSE 1 END,
               t.sort_order,
               t.created_ms,
               t.id",
        )?
        .query_map([bot_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let top = titles.first().map(|title| plans::one_line(title, 60));
    Ok((titles.len(), top))
}

fn last_wake_ms(db: &rusqlite::Connection, mission: &Mission) -> rusqlite::Result<Option<i64>> {
    let from_log: Option<i64> = db
        .prepare_cached(
            "SELECT max(at_ms) FROM bot_mission_log WHERE mission=?1 AND kind IN ('did','missed')",
        )?
        .query_row([mission.id], |r| r.get(0))
        .optional()?
        .flatten();
    let from_outbox: Option<i64> = db
        .prepare_cached(
            "SELECT max(coalesce(typed_ms, created_ms)) FROM bot_outbox WHERE mission=?1 AND state IN ('typed','typing','pending')",
        )?
        .query_row([mission.id], |r| r.get(0))
        .optional()?
        .flatten();
    Ok(match (from_log, from_outbox) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => (mission.cycle > 0).then_some(mission.updated_ms),
    })
}

fn format_digest_entry(
    entry: &FleetDigestEntry,
    top_chars: usize,
    stale_chars: usize,
    next_chars: usize,
    now: i64,
) -> String {
    let tag = if entry.cleanup_due {
        "eligible,cleanup_due".to_owned()
    } else if let Some(reason) = entry.skip_reason.as_deref() {
        format!("skip_recommended({reason})")
    } else if entry.skip_recommended {
        "skip_recommended".to_owned()
    } else {
        "eligible".to_owned()
    };
    let todos = match (&entry.top_todo, top_chars > 0) {
        (Some(top), true) if entry.ready_todos > 0 => {
            format!("{} ({})", entry.ready_todos, plans::one_line(top, top_chars))
        }
        _ => entry.ready_todos.to_string(),
    };
    let val = entry.last_cycle_value.map_or("none", CycleValue::as_str);
    let wake = entry
        .hours_since_last_wake
        .map_or_else(|| "never".to_owned(), |h| format!("{h:.1}h"));
    let mut line = format!(
        "- {} | {} | todos:{} | cards:{} | val:{}({}) | ago:{}",
        entry.bot, tag, todos, entry.open_person_cards, val, entry.consecutive_low_value, wake
    );
    if entry.in_review_todos > 0 {
        if let Some(stale_h) = entry.orphaned_in_review_hours {
            line.push_str(&format!(
                " | rev:{}(stale:{})",
                entry.in_review_todos,
                compact_hours(stale_h)
            ));
        } else {
            line.push_str(&format!(" | rev:{}", entry.in_review_todos));
        }
    }
    if let Some(new_part) = entry.new_delta.format_compact() {
        line.push_str(&format!(" | {new_part}"));
    }
    if entry.missed > 0 {
        line.push_str(&format!(" | missed:{}", entry.missed));
    }
    if entry.stale_todos > 0 {
        let age = entry
            .stale_oldest_hours
            .map_or_else(String::new, |h| format!("{h:.1}h"));
        let stale_part = match (&entry.top_stale_todo, stale_chars > 0) {
            (Some(top), true) => format!("{}({}: {})", entry.stale_todos, age, plans::one_line(top, stale_chars)),
            _ if !age.is_empty() => format!("{}({age})", entry.stale_todos),
            _ => entry.stale_todos.to_string(),
        };
        line.push_str(&format!(" | stale:{stale_part}"));
        if let Some(nudged_at) = entry.last_cleanup_nudge_ms {
            let nudged_h = ((now - nudged_at).max(0) as f64 / 3_600_000.0 * 10.0).round() / 10.0;
            line.push_str(&format!(" | nudged:{nudged_h:.1}h"));
        }
    }
    if !entry.next_step.is_empty() && next_chars > 0 {
        line.push_str(&format!(" | next:{}", plans::one_line(&entry.next_step, next_chars)));
    }
    line
}

/// Reset backoff for any awake active non-main mission that received genuinely new actionable
/// arrivals since its latest cycle/rating/backoff watermark. Keeps `fleet_digest` strictly read-only.
fn reset_backoff_for_new_deltas(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let candidates: Vec<Mission> = ctx
        .db
        .prepare_cached(&format!(
            "SELECT {} FROM bot_missions m
             JOIN bots b ON b.id = m.bot
             WHERE b.removed_ms IS NULL AND NOT b.sleeping AND NOT b.main
               AND m.state = 'active'
               AND (m.backoff_until_ms IS NOT NULL OR m.consecutive_low_value != 0)
             ORDER BY m.id",
            MISSION
                .split(',')
                .map(|c| format!("m.{c}"))
                .collect::<Vec<_>>()
                .join(",")
        ))?
        .query_map([], read_mission)?
        .collect::<Result<_, _>>()?;
    let mut cleared = 0;
    for mission in candidates {
        let since_ms = delta_since_ms(ctx.db, &mission, ctx.now)?;
        let delta = new_delta_for_bot(ctx.db, &mission.bot, since_ms)?;
        if delta.is_actionable() {
            cleared += reset_backoff(ctx.db, &mission.bot, ctx.now)?;
        }
    }
    Ok(cleared)
}

/// Build the compact (<3 KB) 0-token Fleet Mission Digest from SQLite across all non-main active missions.
pub(crate) fn fleet_digest(
    db: &rusqlite::Connection,
    main_bot_id: &str,
    now: i64,
) -> rusqlite::Result<FleetDigest> {
    let worker_count: usize = db.query_row(
        "SELECT count(*) FROM bots WHERE id != ?1 AND removed_ms IS NULL",
        [main_bot_id],
        |r| r.get::<_, i64>(0),
    )? as usize;
    let main_agent_name: String = db
        .query_row("SELECT agent_name FROM bots WHERE id = ?1", [main_bot_id], |r| r.get(0))
        .optional()?
        .unwrap_or_default();
    let (main_ready_todos, _) = ready_todos_for_bot(db, main_bot_id)?;
    let main_stale_todos = stale_todos_for_bot(db, main_bot_id, &main_agent_name, now)?.count;
    let rows: Vec<(Mission, String, String, bool, bool)> = db
        .prepare_cached(&format!(
            "SELECT {}, b.name, b.agent_name, b.sleeping, b.takes_initiative
             FROM bot_missions m
             JOIN bots b ON b.id = m.bot
             WHERE b.id != ?1 AND b.removed_ms IS NULL AND m.state = 'active'
             ORDER BY m.id",
            MISSION
                .split(',')
                .map(|c| format!("m.{c}"))
                .collect::<Vec<_>>()
                .join(",")
        ))?
        .query_map([main_bot_id], |row| {
            let mission = read_mission(row)?;
            let name: String = row.get(36)?;
            let agent_name: String = row.get(37)?;
            let sleeping: bool = row.get(38)?;
            let takes_initiative: bool = row.get(39)?;
            Ok((mission, name, agent_name, sleeping, takes_initiative))
        })?
        .collect::<Result<_, _>>()?;

    let today = day(now);
    let mut entries = Vec::with_capacity(rows.len());
    for (mission, name, agent_name, sleeping, takes_initiative) in rows {
        let (ready_todos, top_todo) = ready_todos_for_bot(db, &mission.bot)?;
        let stale = stale_todos_for_bot(db, &mission.bot, &agent_name, now)?;
        let in_review = in_review_todos_for_bot(db, &mission.bot, now)?;
        let open_person_cards: usize = db.query_row(
            "SELECT count(*) FROM bot_cards WHERE bot=?1 AND state='open'",
            [&mission.bot],
            |r| r.get::<_, i64>(0),
        )? as usize;
        let since_ms = delta_since_ms(db, &mission, now)?;
        let new_delta = new_delta_for_bot(db, &mission.bot, since_ms)?;
        let expanded_sleeping = sleeping
            && (new_delta.person > 0 || has_critical_trigger_since(db, &mission.bot, since_ms)?);
        let hours_since_last_wake = last_wake_ms(db, &mission)?
            .map(|at| ((now - at).max(0) as f64 / 3_600_000.0 * 10.0).round() / 10.0);
        let over_budget = mission.is_over_budget(&today);
        let cleanup_cooldown_active = mission
            .last_cleanup_nudge_ms
            .is_some_and(|at| now.saturating_sub(at) < CLEANUP_NUDGE_COOLDOWN_MS);
        let orphaned_in_review_hours = (open_person_cards == 0)
            .then_some(in_review.oldest_stale_hours)
            .flatten();
        let cleanup_due = !sleeping
            && takes_initiative
            && !mission.running
            && !over_budget
            && (stale.count > 0 || orphaned_in_review_hours.is_some())
            && !cleanup_cooldown_active;
        let backoff_remaining_hours = mission
            .backoff_until_ms
            .filter(|&until| until > now)
            .map(|until| ((until - now) as f64 / 3_600_000.0 * 10.0).round() / 10.0);
        let in_backoff = backoff_remaining_hours.is_some();
        let skip_reason = if cleanup_due {
            None
        } else if sleeping {
            Some("sleeping".to_owned())
        } else if !takes_initiative {
            Some("no_initiative".to_owned())
        } else if mission.running {
            Some("running".to_owned())
        } else if over_budget {
            Some("over_budget".to_owned())
        } else if let Some(rem_h) = backoff_remaining_hours {
            Some(format!("backoff:{}", compact_hours(rem_h)))
        } else if open_person_cards > 0 && ready_todos == 0 {
            Some("waiting_card".to_owned())
        } else {
            None
        };
        let skip_recommended = skip_reason.is_some()
            || (in_backoff && !cleanup_due);
        let eligible = !skip_recommended;
        entries.push(FleetDigestEntry {
            bot: notes::line(&name),
            sleeping,
            expanded_sleeping,
            ready_todos,
            top_todo,
            in_review_todos: in_review.count,
            orphaned_in_review_hours,
            stale_todos: stale.count,
            stale_oldest_hours: stale.oldest_age_hours,
            top_stale_todo: stale.top_title,
            last_cleanup_nudge_ms: mission.last_cleanup_nudge_ms,
            cleanup_due,
            open_person_cards,
            new_delta,
            last_cycle_value: mission.last_cycle_value,
            consecutive_low_value: mission.consecutive_low_value,
            missed: mission.missed,
            over_budget,
            backoff_remaining_hours,
            skip_reason,
            hours_since_last_wake,
            eligible,
            skip_recommended,
            next_step: plans::one_line(&mission.next_step, 120),
        });
    }

    // Gap 3.1 deterministic priority sort: awake first, then cleanup_due -> has_new -> eligible ->
    // ready_todos -> stale_todos -> hours_since_last_wake -> bot name.
    entries.sort_by(|a, b| {
        a.sleeping
            .cmp(&b.sleeping)
            .then_with(|| b.cleanup_due.cmp(&a.cleanup_due))
            .then_with(|| b.new_delta.has_any().cmp(&a.new_delta.has_any()))
            .then_with(|| b.eligible.cmp(&a.eligible))
            .then_with(|| b.ready_todos.cmp(&a.ready_todos))
            .then_with(|| b.stale_todos.cmp(&a.stale_todos))
            .then_with(|| {
                b.hours_since_last_wake
                    .unwrap_or(f64::INFINITY)
                    .total_cmp(&a.hours_since_last_wake.unwrap_or(f64::INFINITY))
            })
            .then_with(|| a.bot.cmp(&b.bot))
    });

    let eligible_count = entries.iter().filter(|e| e.eligible).count();
    let cleanup_due_count = entries.iter().filter(|e| e.cleanup_due).count();
    let awake_count = entries.iter().filter(|e| !e.sleeping).count();
    let sleeping_count = entries.iter().filter(|e| e.sleeping).count();
    let expanded_sleeping_count = entries.iter().filter(|e| e.expanded_sleeping).count();
    let mut collapsed_sleeping: Vec<&str> = entries
        .iter()
        .filter(|e| e.sleeping && !e.expanded_sleeping)
        .map(|e| e.bot.as_str())
        .collect();
    collapsed_sleeping.sort_unstable();
    let sleeping_footer = if collapsed_sleeping.is_empty() {
        None
    } else {
        let raw = format!(
            "Sleeping ({}): {}",
            collapsed_sleeping.len(),
            collapsed_sleeping.join(", ")
        );
        Some(if raw.chars().count() > 220 {
            plans::one_line(&raw, 220)
        } else {
            raw
        })
    };
    let displayed: Vec<&FleetDigestEntry> = entries
        .iter()
        .filter(|e| !e.sleeping || e.expanded_sleeping)
        .collect();

    let header = if sleeping_count == 0 {
        format!(
            "Fleet Mission Digest (eligible: {eligible_count}/{} active; cleanup_due: {cleanup_due_count}; main todos: {main_ready_todos} ready, {main_stale_todos} stale):",
            entries.len()
        )
    } else if expanded_sleeping_count > 0 {
        format!(
            "Fleet Mission Digest (eligible: {eligible_count}/{awake_count} awake, {sleeping_count} sleeping ({expanded_sleeping_count} expanded); cleanup_due: {cleanup_due_count}; main todos: {main_ready_todos} ready, {main_stale_todos} stale):"
        )
    } else {
        format!(
            "Fleet Mission Digest (eligible: {eligible_count}/{awake_count} awake, {sleeping_count} sleeping; cleanup_due: {cleanup_due_count}; main todos: {main_ready_todos} ready, {main_stale_todos} stale):"
        )
    };
    let mut lines = vec![header];
    let mut used = lines[0].len();
    let sleeping_reserve = sleeping_footer.as_ref().map_or(0, |f| f.len() + 1);
    const OMIT_FOOTER_RESERVE: usize = 56;
    let max_without_sleeping = FLEET_DIGEST_MAX_BYTES.saturating_sub(sleeping_reserve);

    for (idx, entry) in displayed.iter().enumerate() {
        let remaining_bots = displayed.len() - idx;
        let body_budget = if remaining_bots > 1 {
            max_without_sleeping.saturating_sub(OMIT_FOOTER_RESERVE)
        } else {
            max_without_sleeping
        };
        let remaining_bytes = body_budget.saturating_sub(used);
        let fair_line_bytes = (remaining_bytes / remaining_bots).saturating_sub(1);
        let max_line_bytes = fair_line_bytes.min(FLEET_DIGEST_LINE_MAX_CHARS);
        let candidate = [(24, 24, 32), (16, 18, 16), (0, 14, 0), (0, 0, 0)]
            .into_iter()
            .map(|(top_c, stale_c, next_c)| format_digest_entry(entry, top_c, stale_c, next_c, now))
            .find(|line| {
                line.chars().count() <= FLEET_DIGEST_LINE_MAX_CHARS
                    && line.len() <= max_line_bytes
                    && used + 1 + line.len() <= body_budget
            })
            .or_else(|| {
                let raw_compact = format_digest_entry(entry, 0, 0, 0, now);
                let compact = if raw_compact.chars().count() > FLEET_DIGEST_LINE_MAX_CHARS {
                    plans::one_line(&raw_compact, FLEET_DIGEST_LINE_MAX_CHARS)
                } else {
                    raw_compact
                };
                (used + 1 + compact.len() <= body_budget).then_some(compact)
            });
        if let Some(line) = candidate {
            used += 1 + line.len();
            lines.push(line);
        } else {
            let remaining = displayed.len() - idx;
            let footer = format!("(+{remaining} more omitted; call `mission_board` for all)");
            if used + 1 + footer.len() <= max_without_sleeping {
                used += 1 + footer.len();
                lines.push(footer);
            }
            break;
        }
    }
    if let Some(footer) = sleeping_footer
        && used + 1 + footer.len() <= FLEET_DIGEST_MAX_BYTES
    {
        lines.push(footer);
    }

    let text = lines.join("\n");
    debug_assert!(text.len() <= FLEET_DIGEST_MAX_BYTES);
    Ok(FleetDigest {
        entries,
        eligible_count,
        cleanup_due_count,
        main_ready_todos,
        main_stale_todos,
        worker_count,
        text,
    })
}

/// Something that waits for one bot. The chief of staff gets its id and where it came from, never what it says.
struct WaitingItem {
    /// `msg:812`, `board:41` or `note:77`, as `mission_wake` takes it in `about`.
    reference: String,
    what: String,
    at_ms: i64,
    /// Its bot had a cycle since it came.
    raised: bool,
    /// Its arrival alone is a reason for the chief of staff's next heartbeat.
    news: bool,
}

/// What waits for each awake bot, and how much is on the message board.
struct WaitingOnBots {
    bots: Vec<(String, Vec<WaitingItem>)>,
    board: super::board::Totals,
}

fn short_age(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    match minutes {
        0..=59 => format!("{minutes}m"),
        60..=2_879 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1_440),
    }
}

/// Read apart from `NewDelta`, so what is old stays in sight and yet never ends a backoff.
fn waiting_on_bots(db: &rusqlite::Connection, main: &Bot, now: i64) -> rusqlite::Result<WaitingOnBots> {
    let awake: Vec<Bot> =
        super::all(db)?.into_iter().filter(|bot| !bot.main && bot.id != main.id && !bot.sleeping).collect();
    let mut found: Vec<Vec<WaitingItem>> = awake.iter().map(|_| Vec::new()).collect();
    let mut missions = Vec::with_capacity(awake.len());
    for bot in &awake {
        missions.push(match live(db, &bot.id)? {
            Some(mission) => Some((mission.id, last_cycle_start_ms(db, &mission)?)),
            None => None,
        });
    }
    let raised = |index: usize, at_ms: i64| {
        missions[index].as_ref().and_then(|(_, started)| *started).is_some_and(|started| at_ms <= started)
    };

    let messages: Vec<(i64, String, String, String, i64, bool)> = db
        .prepare_cached(
            // An informational message is `deferred` on purpose: it goes along with the bot's next turn.
            "SELECT m.id,m.kind,m.sender,m.receiver,m.sent_ms,m.delivered_ms IS NULL FROM bot_messages m
             WHERE (m.state IN ('open','accepted') AND m.kind IN ('ask','handoff'))
                OR (m.state='sent' AND m.kind='tell' AND m.delivered_ms IS NULL AND m.sent_ms>?1
                    AND NOT EXISTS(SELECT 1 FROM bot_outbox o WHERE o.message=m.id AND o.state='deferred'))",
        )?
        .query_map([now - WAITING_TELL_MS], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<Result<_, _>>()?;
    for (id, kind, sender, receiver, at_ms, undelivered) in messages {
        let Some(index) = awake.iter().position(|bot| bot.id == receiver) else { continue };
        let from = plans::one_line(&notes::line(&super::name_of(db, &sender)), 40);
        found[index].push(WaitingItem {
            reference: format!("msg:{id}"),
            what: format!("{kind} from {from}{}", if undelivered { ", undelivered" } else { "" }),
            at_ms,
            raised: raised(index, at_ms),
            news: sender != main.id,
        });
    }

    // A note of the person is in the prompt of its bot's next cycle, so only one that no cycle has read waits.
    for (index, mission) in missions.iter().enumerate() {
        let Some((mission, started)) = mission else { continue };
        let kept: Vec<(i64, i64)> = db
            .prepare_cached(
                "SELECT id,at_ms FROM bot_mission_log
                 WHERE mission=?1 AND kind='note' AND at_ms>?2 AND substr(text,1,length(?3))=?3",
            )?
            .query_map(params![mission, started.unwrap_or(0), PERSON_NOTE], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        found[index].extend(kept.into_iter().map(|(id, at_ms)| WaitingItem {
            reference: format!("note:{id}"),
            what: "note from the person".into(),
            at_ms,
            raised: false,
            news: true,
        }));
    }

    for entry in super::board::nameable(db, &main.id)? {
        let claimed = entry.state == "claimed";
        for (index, bot) in awake.iter().enumerate() {
            let owner = if claimed { &entry.claimed_by } else { &entry.reserved_by };
            let (how, at_ms) = match owner {
                Some(owner) if *owner != bot.id => continue,
                Some(_) if claimed => ("claimed", entry.claimed_ms),
                Some(_) => ("reserved", entry.reserved_ms),
                None if !claimed && entry.suggested_bots.iter().any(|name| name.eq_ignore_ascii_case(&bot.name)) => ("suggested", None),
                None => continue,
            };
            let at_ms = at_ms.unwrap_or(entry.created_ms);
            found[index].push(WaitingItem {
                reference: format!("board:{}", entry.id),
                what: format!("{how}{}", if entry.urgency == "urgent" { ", urgent" } else { "" }),
                at_ms,
                raised: raised(index, at_ms),
                news: !claimed && entry.posted_by != main.id,
            });
        }
    }

    let mut bots: Vec<(String, Vec<WaitingItem>)> = awake
        .iter()
        .zip(found)
        .filter(|(_, items)| !items.is_empty())
        .map(|(bot, mut items)| {
            items.sort_by_key(|item| (item.raised, std::cmp::Reverse(item.at_ms)));
            (plans::one_line(&notes::line(&bot.name), 40), items)
        })
        .collect();
    bots.sort_by_key(|(_, items)| (items[0].raised, std::cmp::Reverse(items[0].at_ms)));
    Ok(WaitingOnBots { bots, board: super::board::totals(db)? })
}

impl WaitingOnBots {
    fn has_news_since(&self, since_ms: i64) -> bool {
        self.bots.iter().flat_map(|(_, items)| items).any(|item| item.news && item.at_ms > since_ms)
    }

    /// At most `limit` bytes; `None` when nothing waits or not even the totals fit.
    fn text(&self, now: i64, limit: usize) -> Option<String> {
        let board = self.board;
        if self.bots.is_empty() && board.open == 0 && board.claimed == 0 {
            return None;
        }
        let totals = format!(
            "Message board: open {} ({} urgent, {} private), claimed {}",
            board.open, board.urgent, board.private, board.claimed
        );
        if totals.len() > limit {
            return None;
        }
        let kept = WAITING_HEADER.len() + WAITING_MORE_BYTES + 1 + totals.len();
        let mut room = limit.saturating_sub(kept);
        let mut text = String::new();
        let mut omitted = 0;
        for (index, (name, items)) in self.bots.iter().enumerate() {
            let share = (room / (self.bots.len() - index)).max(WAITING_LINE_BYTES).min(room);
            match waiting_line(name, items, now, share) {
                Some(line) => {
                    room -= line.len();
                    text.push_str(&line);
                }
                None => omitted += 1,
            }
        }
        if text.is_empty() {
            return Some(totals);
        }
        if omitted > 0 {
            text.push_str(&format!("\n(+{omitted} more bots)"));
        }
        Some(format!("{WAITING_HEADER}{text}\n{totals}"))
    }
}

/// One bot's line of at most `room` bytes, its line break included; `None` when not even one item fits.
fn waiting_line(name: &str, items: &[WaitingItem], now: i64, room: usize) -> Option<String> {
    let mut line = format!("\n- {name}:");
    let mut shown = 0;
    for item in items {
        let part = format!(
            "{} {} {}, {}{}",
            if shown == 0 { "" } else { ";" },
            item.reference,
            item.what,
            short_age(now - item.at_ms),
            if item.raised { ", already raised" } else { "" }
        );
        let left = items.len() - shown - 1;
        let rest = if left == 0 { 0 } else { format!("; +{left}").len() };
        if line.len() + part.len() + rest > room {
            break;
        }
        line.push_str(&part);
        shown += 1;
    }
    if shown == 0 {
        return None;
    }
    if shown < items.len() {
        line.push_str(&format!("; +{}", items.len() - shown));
    }
    Some(line)
}

/// Who sets or changes a mission.
pub(crate) enum Author<'a> {
    Person,
    /// The bot itself, and why.
    Bot(&'a str),
    /// The chief of staff (its name), and why.
    Chief(&'a Bot, &'a str),
}

impl Mission {
    /// Whether this mission has reached today's daily USD budget, accounting for UTC day rollover.
    fn is_over_budget(&self, today: &str) -> bool {
        let spent_today = if self.spend_day.as_deref() == Some(today) {
            self.spent_today_usd
        } else {
            0.0
        };
        self.daily_budget_usd.is_some_and(|budget| spent_today >= budget)
    }

    /// How long the mission rests after its low-value cycles in a row.
    fn low_value_backoff_ms(&self) -> i64 {
        match self.wake_mode {
            WakeMode::MainDirected => backoff_duration_ms(self.consecutive_low_value),
            WakeMode::SelfTimer => timer_backoff_ms(self.interval_seconds, self.consecutive_low_value),
        }
    }

    fn set_interval(&mut self, interval: i64, now: i64) {
        // A shorter rhythm brings the next cycle forward.
        self.next_ms = self.next_ms.min(now + interval * 1_000);
        self.interval_seconds = interval;
        if self.wake_mode == WakeMode::SelfTimer {
            let rest = now + self.low_value_backoff_ms();
            self.backoff_until_ms = self.backoff_until_ms.map(|until| until.min(rest));
        }
    }

    /// Turned on, the timer counts from now: neither an old due time nor the longer backoff of a `main_directed`
    /// mission decides when the first cycle comes.
    fn set_wake_mode(&mut self, wake_mode: WakeMode, now: i64) {
        if wake_mode == WakeMode::SelfTimer && self.wake_mode != wake_mode {
            self.next_ms = now + self.interval_seconds * 1_000;
            self.consecutive_low_value = 0;
            self.backoff_until_ms = None;
        }
        self.wake_mode = wake_mode;
    }

    /// Takes the person's rhythm, wake mode and budget.
    fn take_options(&mut self, options: &Options, now: i64) {
        let today = day(now);
        let was_over_budget = self.is_over_budget(&today);
        if let Some(interval) = options.interval_seconds {
            self.set_interval(interval, now);
        }
        if let Some(wake_mode) = options.wake_mode {
            self.set_wake_mode(wake_mode, now);
        }
        if options.no_budget {
            self.daily_budget_usd = None;
        } else if options.daily_budget_usd.is_some() {
            self.daily_budget_usd = options.daily_budget_usd;
        }
        if self.state == "paused" {
            self.state = "active".into();
            self.pause = None;
        }
        if was_over_budget && !self.is_over_budget(&today) {
            self.next_ms = self.next_ms.min(now);
        }
    }

    /// Whether the newest wake was for a Todo cleanup: its report is measured against the Todos counted then.
    fn in_cleanup_cycle(&self) -> bool {
        self.wake_at_ms.is_some() && self.wake_at_ms == self.last_cleanup_nudge_ms
    }

    fn format_request(token: &str) -> String {
        format!(r#"Reply with ONLY the one-line JSON report for this cycle ({{"cycle":"{token}","outcome":"…","did":"…"}}). Report the work already done."#)
    }

    /// Fixed mission preamble, standing rules, reporting schema, budget, metrics and planned next step.
    /// `compact` keeps every rule's meaning, the exact cycle token and the JSON report shape in fewer
    /// bytes so the objective, journal and Mission board still fit on tight first-turn budgets.
    fn fixed_request(&self, bot: &Bot, token: &str, metrics: &[Metric], compact: bool) -> String {
        let cadence_note = match (self.wake_mode, compact) {
            (WakeMode::SelfTimer, false) => format!(
                "(The person did not write this now. A mission is a lasting direction, not a task that ends: SwarmHub brings you back to it every {}, around the clock. This is one cycle.)",
                every(self.interval_seconds)
            ),
            (WakeMode::SelfTimer, true) => format!(
                "(Not from the person now; lasting around-the-clock mission, cycle every {}.)",
                every(self.interval_seconds)
            ),
            (WakeMode::MainDirected, false) => {
                "(The person did not write this now. A mission is a lasting direction; the chief of staff woke you for this targeted cycle.)".to_owned()
            }
            (WakeMode::MainDirected, true) => {
                "(Not from the person now; lasting mission, chief-woken targeted cycle.)".to_owned()
            }
        };
        let mut text = format!(
            "[Mission cycle {}, from SwarmHub] Your standing mission: {}\n{cadence_note}\n",
            self.cycle,
            self.objective,
        );
        if let Some(focus) = self.wake_focus.as_deref().filter(|f| !f.trim().is_empty()) {
            text.push_str(&format!("Targeted focus from the chief of staff for this cycle: {focus}\n"));
        }
        match (bot.main, compact) {
            (true, false) => text.push_str(
                "You are the person's chief of staff. Your cycle is about the whole team, not specialist work: do not do what a specialist bot owns.\n\
                 This cycle: 1) review the 0-token Fleet Mission Digest below (no polling calls needed). \
                 Wake ONLY bots with `cleanup_due`, actionable `new:` arrivals, genuine unblocked todos, or high-ROI mission progress via MCP `mission_wake` (pass `cleanup: true` / `--cleanup` for `cleanup_due` bots to audit/close via `todo_done`/`todo_dismiss` per #45199/#45429). \
                 Waking 0 bots when the fleet is quiet or backed off is expected and preferred over waking 3 bots out of habit. \
                 NEVER wake `skip_recommended` bots without explicit priority override. \
                 If a bot's previous wake produced low value despite self-reporting `productive`, call `mission_rate(bot, 'no_op', reason)` to back it off instead of waking it again; \
                 2) answer mission questions that are yours to decide and batch only person-only decisions for them; \
                 3) unblock stalled/backed-off/over-budget missions, settle overlap (`mission_set` with `bot`), and route new arrivals.\n",
            ),
            (true, true) => text.push_str(
                "Chief of staff: team-level only; never do specialist work.\n\
                 1) Use the Fleet Mission Digest if shown below, otherwise the Mission board (no polling). `mission_wake` ONLY for `cleanup_due` (`cleanup: true` to close via `todo_done`/`todo_dismiss`), actionable `new:`, unblocked todos, or high-ROI progress; waking 0 bots when quiet/backed off is preferred. \
                 NEVER wake `skip_recommended` bots without explicit priority override. \
                 For low-value prior wakes (even self-reported `productive`), call `mission_rate(bot, 'no_op', reason)` to back off instead of re-waking.\n\
                 2) Answer mission questions that are yours to decide; batch only person-only decisions for the person.\n\
                 3) Unblock stalled/backed-off/over-budget missions, settle overlap (`mission_set` with `bot`), route arrivals.\n",
            ),
            (false, false) => text.push_str(
                "This cycle: 1) read what changed since the last one: your mission journal below, new messages and what arrived for you (mail, WhatsApp, events, numbers you can read); \
                 2) choose the most valuable authorized action toward the mission and do it now, the largest useful one; \
                 3) record what you learned.\n",
            ),
            (false, true) => text.push_str(
                "1) Check changes (journal below, messages, mail/WhatsApp/events/numbers); \
                 2) do the largest high-value authorized action now; \
                 3) record what you learned.\n",
            ),
        }
        if compact {
            text.push_str(&format!(
                "Your standing rules say what needs the person's yes. An approval applies only to its stated action. Never retry or substitute a denied action. Never wait idle; do other mission work meanwhile.\n\
                 End with one JSON line (or MCP `mission_report`):\n\
                 {{\"cycle\":\"{token}\",\"outcome\":\"progress|no_progress|blocked\",\"value\":\"productive|blocked|no_op\",\"did\":\"result\",\"next\":\"next\",\"learned\":\"opt\",\"question\":\"if blocked\",\"metrics\":[{{\"name\":\"n\",\"value\":1,\"unit\":\"u\"}}]}}\n\
                 `progress`=concrete new result (requests/handoffs/checks=`no_progress`); `blocked`=ask once in `question`, keep working. Honest `value` for auto-backoff (`productive`=real progress, `blocked`=waiting on decision/dep, `no_op`=no actionable change). Report mission numbers in `metrics` under consistent names. Save durable facts/decisions/rulings via MCP `mission_note` (later sessions only see journal).\n{}",
                super::notes::STILL_WAITING
            ));
        } else {
            text.push_str(&format!(
                "Your standing rules say what needs the person's yes. An approval applies only to its stated action. Never retry or substitute a denied action. Do not wait idle for an answer: work on something else for the mission meanwhile.\n\
                 End your reply with one JSON line for this cycle (or call the `mission_report` MCP tool):\n\
                 {{\"cycle\":\"{token}\",\"outcome\":\"progress|no_progress|blocked\",\"value\":\"productive|blocked|no_op\",\"did\":\"what you did and its concrete result\",\"next\":\"what the next cycle should start with\",\"learned\":\"optional: a fact or decision worth keeping\",\"question\":\"only when blocked: the one decision you need\",\"metrics\":[{{\"name\":\"GitHub stars\",\"value\":14,\"unit\":\"stars\"}}]}}\n\
                 progress needs a concrete new result; requests, handoffs and status checks alone are no_progress. blocked means a decision is needed: ask once in `question` and still do other work. Tag `value` honestly for auto-backoff: `productive` for real progress, `blocked` when waiting on a decision/external dependency, or `no_op` when nothing actionable changed. Report the numbers the mission is judged by in `metrics`, under the same names every cycle.\n\
                 Keep durable facts, decisions and rulings with MCP `mission_note`: a later session of yours remembers only what the journal holds.\n{}",
                super::notes::STILL_WAITING
            ));
        }
        if self.stalls >= STALL_REVIEW {
            if compact {
                text.push_str(&format!(
                    "\n{} stalled cycles: name what failed, pick a new approach, put it in `learned`.",
                    self.stalls
                ));
            } else {
                text.push_str(&format!(
                    "\nThe last {} cycles brought nothing new. Before acting, review the approach: name what has not worked, choose a different one, and put that decision in `learned`.",
                    self.stalls
                ));
            }
        }
        if self.reporting {
            text.push_str(match (bot.main, compact) {
                (true, false) => "\nThe weekly report is due. Before the JSON line, write the person one report for the whole team: per mission what moved (its numbers now and a week ago), what is stuck, and the decisions you need from them.",
                (true, true) => "\nWeekly report due (before JSON): team report - per mission what moved (numbers now vs 1w ago), stuck items, decisions needed.",
                (false, false) => "\nThe weekly report is due. Before the JSON line, write a short report: what moved, the numbers now and a week ago, what you will try next, and anything you need.",
                (false, true) => "\nWeekly report due (before JSON): what moved (numbers now vs 1w ago), next try, what you need.",
            });
        }
        if let Some(budget) = self.daily_budget_usd {
            text.push_str(&format!("\nDaily budget: ${:.2} of ${budget:.2} spent today.", self.spent_today_usd));
        }
        if !metrics.is_empty() {
            text.push_str("\nMetrics so far:");
            for metric in metrics {
                let unit = if metric.unit.is_empty() { String::new() } else { format!(" {}", metric.unit) };
                let week = metric.week_ago.map_or(String::new(), |value| format!("; {} a week ago", number(value)));
                text.push_str(&format!(
                    "\n- {}: {}{unit} now{week}; {} at the start, {} readings",
                    metric.name,
                    number(metric.latest),
                    number(metric.first),
                    metric.readings
                ));
            }
        }
        if !self.next_step.is_empty() {
            text.push_str("\nYou planned to start this cycle with: ");
            text.push_str(&self.next_step);
        }
        text
    }

    fn stub_request(&self, bot: &Bot, token: &str) -> String {
        format!(
            "[Mission cycle {}, from SwarmHub] Read `mission_status` for your direction, journal and numbers{}. Follow your standing rules, do the next authorized action and call `mission_report` with cycle \"{token}\", outcome, value and did.{}{} {}",
            self.cycle, if bot.main { " and `mission_board` for the team" } else { "" },
            if self.reporting { " Write the weekly report for the person." } else { "" },
            if self.stalls >= STALL_REVIEW { " Review the stalled approach first." } else { "" },
            super::notes::STILL_WAITING_SHORT
        )
    }

    /// What is typed into the bot's agent for the cycle with this token.
    fn request(&self, ctx: &Ctx<'_>, bot: &Bot, token: &str, budget: usize) -> rusqlite::Result<String> {
        let db = ctx.db;
        let metrics = metrics(db, self.id, ctx.now)?;
        let kept: Vec<Entry> = db
            .prepare_cached(
                "SELECT id,cycle,kind,text,at_ms FROM bot_mission_log
                 WHERE mission=?1 AND kind IN ('learned','note','changed','signal') ORDER BY id DESC LIMIT ?2",
            )?
            .query_map(params![self.id, JOURNAL_KEPT], read_entry)?
            .collect::<Result<_, _>>()?;
        let recent: Vec<Entry> = db
            .prepare_cached(
                "SELECT id,cycle,kind,text,at_ms FROM bot_mission_log
                 WHERE mission=?1 AND kind IN ('did','question','missed') ORDER BY id DESC LIMIT ?2",
            )?
            .query_map(params![self.id, JOURNAL_RECENT], read_entry)?
            .collect::<Result<_, _>>()?;
        let full = self.fixed_request(bot, token, &metrics, false);
        let reserve = if bot.main {
            CHIEF_CONTEXT_RESERVE_BYTES
        } else if !kept.is_empty() || !recent.is_empty() {
            WORKER_CONTEXT_RESERVE_BYTES
        } else {
            0
        };
        let mut text = if full.len().saturating_add(reserve) <= budget {
            full
        } else {
            let compact = self.fixed_request(bot, token, &metrics, true);
            if compact.len() <= budget {
                compact
            } else {
                // Even compact guidance + objective or metrics exceeds the budget: last resort stub.
                return Ok(self.stub_request(bot, token));
            }
        };
        if bot.main {
            let digest = fleet_digest(db, &bot.id, ctx.now)?;
            let digest_block = format!("\n{}\n", digest.text);
            if text.len() + digest_block.len() + CHIEF_CONTEXT_RESERVE_BYTES <= budget {
                text.push_str(&digest_block);
            }
            // Measured by itself, after the digest: when little room is left, this block shrinks or goes.
            let room = budget.saturating_sub(text.len() + CHIEF_CONTEXT_RESERVE_BYTES + 2).min(WAITING_MAX_BYTES);
            if let Some(waiting) = waiting_on_bots(db, bot, ctx.now)?.text(ctx.now, room) {
                text.push_str(&format!("\n{waiting}\n"));
            }
        }
        // The journal and the board share what the fixed part leaves of one task.
        let room = budget - text.len();
        let board_room = if bot.main { BOARD_CHARS.min(room / 2) } else { 0 };
        let mut left = JOURNAL_CHARS.min(room - board_room);
        let mut section = |text: &mut String, title: &str, entries: Vec<Entry>| {
            if left <= title.len() { return; }
            let mut avail = left - title.len();
            let mut lines = Vec::new();
            // Newest first while the room lasts, then shown oldest first.
            for entry in entries {
                let line = format!("\n- [cycle {}, {}] {}: {}", entry.cycle, notes::clock(entry.at_ms, ctx.zone), entry.kind, entry.text);
                if line.len() > avail {
                    break;
                }
                avail -= line.len();
                lines.push(line);
            }
            if !lines.is_empty() {
                left = avail;
                text.push_str(title);
                lines.iter().rev().for_each(|line| text.push_str(line));
            }
        };
        section(&mut text, "\nWhat you learned and decided (keep using it):", kept);
        section(&mut text, "\nRecent cycles:", recent);
        let heading = "\nMission board (every other bot's mission):\n";
        if board_room >= heading.len() + 60 {
            text.push_str(heading);
            text.push_str(&board(db, Some(&bot.id), ctx.now, ctx.zone, board_room - heading.len() - 60)?);
        }
        Ok(text)
    }

    /// A cycle brought no report. Keep counting misses so the chief of staff can unblock the bot,
    /// without ever pausing the mission.
    fn miss(&mut self, ctx: &Ctx<'_>, why: &str) -> rusqlite::Result<()> {
        self.missed += 1;
        self.attempt = None;
        self.wake_focus = None;
        self.wake_pending = false;
        self.wake_at_ms = None;
        self.wake_open_todos = None;
        self.wake_stale_todos = None;
        self.detail = why.chars().take(TEXT_CHARS).collect();
        self.next_ms = ctx.now + self.interval_seconds * 1_000;
        log(ctx, self, "missed", why)?;
        if self.missed > 0 && self.missed % MISSED_TELL == 0 && self.state == "active" {
            let name = notes::line(&super::name_of(ctx.db, &self.bot));
            let heard = tell_chief(
                ctx,
                &self.bot,
                &format!("mission:{}:missed:{}", self.id, self.cycle),
                &format!(
                    "The mission of the bot {name} missed {} cycles in a row without a result. Read {name}'s terminal for what its agent is doing or waiting on.",
                    self.missed
                ),
            )?;
            told(
                ctx,
                self,
                &format!(
                    "Mission: {} cycles in a row brought no result. {why} {name}'s mission stays active.",
                    self.missed
                ),
                !heard,
            )?;
        }
        Ok(())
    }

    /// Takes a cycle's report into the mission. Returns a line for the person and whether it alerts them.
    fn finish(&mut self, ctx: &Ctx<'_>, bot: &Bot, report: &Report) -> rusqlite::Result<Option<(String, bool)>> {
        let name = notes::line(&bot.name);
        let did: String = clean(&report.did, TEXT_CHARS).unwrap_or_default();
        log(ctx, self, "did", &did)?;
        if let Some(learned) = report.learned.as_deref() {
            log(ctx, self, "learned", learned)?;
        }
        let mut measured = false;
        for reading in report.metrics.iter().filter_map(Reading::cleaned).take(METRICS_PER_CYCLE) {
            measured = true;
            ctx.db.execute(
                "INSERT INTO bot_mission_metrics (mission,name,unit,value,cycle,at_ms) VALUES (?1,?2,?3,?4,?5,?6)",
                params![self.id, reading.name, reading.unit, reading.value, self.cycle, ctx.now],
            )?;
        }
        self.attempt = None;
        self.late_attempt = None;
        self.missed = 0;
        self.wake_pending = false;
        self.wake_focus = None;
        self.detail = did;
        self.next_step = report.next.as_deref().and_then(|next| clean(next, TEXT_CHARS)).unwrap_or_default();
        self.next_ms = ctx.now + self.interval_seconds * 1_000;
        if self.reporting {
            self.report_due_ms = ctx.now + REPORT_MS;
        }
        let mut cycle_value = report.value.unwrap_or(CycleValue::Productive);
        // Gap 2.1: Server-side objective value guard.
        match report.outcome {
            Outcome::NoProgress if cycle_value == CycleValue::Productive => {
                cycle_value = CycleValue::NoOp;
            }
            Outcome::Blocked if cycle_value == CycleValue::Productive => {
                cycle_value = CycleValue::Blocked;
            }
            _ => {}
        }
        if self.in_cleanup_cycle() && cycle_value == CycleValue::Productive {
            let wake_at = self.wake_at_ms.unwrap();
            let now_open = open_non_helper_todos_count(ctx.db, &bot.id)?;
            let now_stale =
                stale_todos_for_bot(ctx.db, &bot.id, &bot.agent_name, ctx.now)?.count as i64;
            let transitioned = transitioned_non_helper_todos_since(ctx.db, &bot.id, wake_at)?;
            let open_decreased = self.wake_open_todos.is_some_and(|before| now_open < before);
            let stale_decreased = self.wake_stale_todos.is_some_and(|before| now_stale < before);
            if !open_decreased && !stale_decreased && transitioned == 0 {
                cycle_value = CycleValue::NoOp;
            }
        }
        self.wake_at_ms = None;
        self.wake_open_todos = None;
        self.wake_stale_todos = None;
        self.last_cycle_value = Some(cycle_value);
        if !bot.main {
            match cycle_value {
                CycleValue::Productive => {
                    self.consecutive_low_value = 0;
                    self.backoff_until_ms = None;
                }
                CycleValue::Blocked | CycleValue::NoOp => {
                    self.consecutive_low_value += 1;
                    self.backoff_until_ms = Some(ctx.now + self.low_value_backoff_ms());
                }
            }
        }
        let mut news = None;
        match report.outcome {
            Outcome::Progress => self.stalls = 0,
            Outcome::NoProgress if measured => self.stalls = 0,
            Outcome::NoProgress | Outcome::Failed => self.stalls += 1,
            Outcome::Blocked => {
                let question = report
                    .question
                    .as_deref()
                    .and_then(|question| clean(question, TEXT_CHARS))
                    .unwrap_or_else(|| self.detail.clone());
                log(ctx, self, "question", &question)?;
                // The chief of staff takes it first; without one the person is alerted.
                let heard = tell_chief(
                    ctx,
                    &bot.id,
                    &format!("mission:{}:question:{}", self.id, self.cycle),
                    &format!("Mission question from the bot {name}: {question} Answer it with a tell to {name} if it is yours to decide; otherwise bring it to the person."),
                )?;
                news = Some((format!("{name} needs a decision for its mission: {question}"), !heard));
            }
        }
        if self.stalls > 0 && self.stalls % STALL_TELL == 0 && matches!(report.outcome, Outcome::NoProgress | Outcome::Failed) {
            let heard = tell_chief(
                ctx,
                &bot.id,
                &format!("mission:{}:stalled:{}", self.id, self.cycle),
                &format!("The mission of the bot {name} brought nothing new for {} cycles. Find out why and redirect or unblock it.", self.stalls),
            )?;
            news = Some((
                format!("Mission: {} cycles in a row brought nothing new. {name} keeps going and was told to change its approach.", self.stalls),
                !heard,
            ));
        }
        Ok(news)
    }
}

/// Resize the same queued cycle after the desk has measured the actual first-task prefix.
pub(super) fn resize_request(ctx: &Ctx<'_>, bot: &Bot, id: i64, outbox: i64, budget: usize) -> rusqlite::Result<Option<String>> {
    let Some(mission) = one(ctx.db, id)?.filter(|m| m.outbox == Some(outbox)) else { return Ok(None) };
    let Some(token) = mission.attempt.as_deref() else { return Ok(None) };
    if mission.format_retried {
        return Ok(Some(Mission::format_request(token)));
    }
    mission.request(ctx, bot, token, budget).map(Some)
}

fn settle_legacy_spend(db: &rusqlite::Connection, mission: &Mission, bot: &Bot, today: &str) -> rusqlite::Result<()> {
    let Some(last) = mission.last_spend_usd else { return Ok(()) };
    let current = super::goals::current_session_spend_usd(db, bot).unwrap_or(last);
    let delta = if current >= last { current - last } else { current };
    db.execute(
        "UPDATE bot_missions SET last_spend_usd=NULL,
         spent_today_usd=CASE WHEN spend_day=?2 THEN spent_today_usd+?3 ELSE 0 END,spend_day=?2 WHERE id=?1",
        params![mission.id, today, delta],
    )?;
    Ok(())
}

/// Called in the same transaction that replaces the provider's cumulative usage snapshot.
pub(crate) fn record_spend(db: &rusqlite::Connection, launch: &str, session: &str, current: f64, now: i64) -> rusqlite::Result<()> {
    let super::Who::Bot(bot) = super::of_launch(db, launch)? else { return Ok(()) };
    let Some(mission) = live(db, &bot.id)? else { return Ok(()) };
    let today = day(now);
    settle_legacy_spend(db, &mission, &bot, &today)?;
    let previous: Option<f64> = db.query_row(
        "SELECT coalesce(json_extract(session_usage,'$.opencode_cost_usd'),json_extract(session_usage,'$.cost_usd'))
         FROM journal WHERE usage_thread=?1 AND session_usage IS NOT NULL AND agent=(SELECT agent FROM journal WHERE launch_key=?2)
         ORDER BY id DESC LIMIT 1", params![session, launch], |row| row.get(0),
    ).optional()?.flatten();
    let delta = match previous {
        Some(last) if current >= last => current - last,
        _ => current,
    };
    db.execute(
        "UPDATE bot_missions SET spent_today_usd=(CASE WHEN spend_day=?2 THEN spent_today_usd ELSE 0 END)+?3,
                spend_day=?2,last_spend_usd=NULL WHERE id=?1", params![mission.id, today, delta],
    )?;
    Ok(())
}

fn checked(objective: &str, options: &Options) -> Result<String, String> {
    let objective = objective.trim();
    if objective.is_empty() || objective.chars().count() > OBJECTIVE_CHARS || objective.chars().any(|c| c.is_control() && c != '\n') {
        return Err(format!("Give the mission in plain text of at most {OBJECTIVE_CHARS} characters."));
    }
    checked_options(options)?;
    Ok(objective.to_owned())
}

fn checked_options(options: &Options) -> Result<(), String> {
    if let Some(interval) = options.interval_seconds
        && !(MIN_INTERVAL..=MAX_INTERVAL).contains(&interval)
    {
        return Err(RHYTHM_RANGE.into());
    }
    if let Some(budget) = options.daily_budget_usd
        && (!budget.is_finite() || budget <= 0.0 || budget > MAX_BUDGET_USD)
    {
        return Err(format!("Set a daily budget above $0 and at most ${MAX_BUDGET_USD:.0}."));
    }
    Ok(())
}

/// Why this author may not change the bot's mission now. The person always may.
fn barred(bot: &Bot, author: &Author<'_>) -> Option<&'static str> {
    if matches!(author, Author::Person) {
        return None;
    }
    if bot.sleeping {
        return Some("This bot is sleeping until woken.");
    }
    if !bot.takes_initiative || matches!(author, Author::Chief(chief, _) if !chief.takes_initiative) {
        return Some("Takes initiative is off. Only the person can set this mission.");
    }
    None
}

/// Sets the bot's mission, or changes the one it has: the journal and the metrics stay. The person sets the
/// rhythm and the budget; a bot changes only the direction, says why, and the person is told. The chief of
/// staff sets the rhythm with `change_by_bot`.
pub(crate) fn set(
    ctx: &Ctx<'_>,
    bot: &Bot,
    objective: &str,
    options: &Options,
    author: Author<'_>,
) -> rusqlite::Result<Result<Mission, String>> {
    let objective = match checked(objective, options) {
        Ok(objective) => objective,
        Err(why) => return Ok(Err(why)),
    };
    if bot.main && options.wake_mode == Some(WakeMode::MainDirected) {
        return Ok(Err(MAIN_KEEPS_TIMER.into()));
    }
    let name = notes::line(&bot.name);
    if let Some(why) = barred(bot, &author) {
        return Ok(Err(why.into()));
    }
    let (by, reason) = match &author {
        Author::Person => (None, ""),
        Author::Bot(reason) => (Some(name.clone()), reason.trim()),
        Author::Chief(chief, reason) => (Some(format!("{} (chief of staff)", notes::line(&chief.name))), reason.trim()),
    };
    if by.is_some() && clean(reason, TEXT_CHARS).is_none() {
        return Ok(Err("Say why in `reason`: the person reads it.".into()));
    }
    let reason = clean(reason, TEXT_CHARS).unwrap_or_default();
    let id = match live(ctx.db, &bot.id)? {
        Some(mut mission) => {
            if matches!(author, Author::Bot(_))
                && mission.changed_ms.is_some_and(|changed| changed > ctx.now - BOT_CHANGE_MS)
            {
                return Ok(Err("You changed your mission within the last day. Keep the idea with `mission_note` and decide again tomorrow.".into()));
            }
            let was = mission.objective.clone();
            if was != objective {
                mission.objective = objective.clone();
                mission.stalls = 0;
                let who = by.clone().unwrap_or_else(|| "the person".into());
                let why = if reason.is_empty() { String::new() } else { format!(" Reason: {reason}") };
                log(ctx, &mission, "changed", &format!("Mission changed by {who}. It was: {}.{why}", plans::one_line(&was, 300)))?;
                if by.is_some() {
                    mission.changed_ms = Some(ctx.now);
                }
            }
            if matches!(author, Author::Person) {
                mission.take_options(options, ctx.now);
            }
            save(ctx, &mission)?;
            if let Some(who) = &by
                && was != objective
            {
                told(
                    ctx,
                    &mission,
                    &format!("{who} changed {name}'s mission to: {} Reason: {reason} (It was: {}.) Change it back in the mission panel if you disagree.", plans::one_line(&objective, 400), plans::one_line(&was, 200)),
                    true,
                )?;
            }
            mission.id
        }
        None => {
            let interval = options.interval_seconds.unwrap_or(DEFAULT_INTERVAL);
            let wake_mode = options.wake_mode.unwrap_or(if bot.main {
                WakeMode::SelfTimer
            } else {
                WakeMode::MainDirected
            });
            let id: i64 = ctx.db.query_row(
                "INSERT INTO bot_missions (bot,objective,interval_seconds,daily_budget_usd,next_ms,report_due_ms,changed_ms,created_ms,updated_ms,wake_mode)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?5,?5,?8) RETURNING id",
                params![
                    bot.id,
                    objective,
                    interval,
                    if options.no_budget { None } else { options.daily_budget_usd },
                    ctx.now,
                    ctx.now + REPORT_MS,
                    by.as_ref().map(|_| ctx.now),
                    wake_mode.as_str()
                ],
                |row| row.get(0),
            )?;
            let mission = one(ctx.db, id)?.expect("the mission was just saved");
            if let Some(who) = &by {
                log(ctx, &mission, "changed", &format!("Mission set by {who}. Reason: {reason}"))?;
                let cadence_summary = match wake_mode {
                    WakeMode::SelfTimer => format!("{name} works on it every {}.", every(interval)),
                    WakeMode::MainDirected => format!("The chief of staff wakes {name} for mission cycles when ready."),
                };
                told(
                    ctx,
                    &mission,
                    &format!("{who} set {name}'s mission: {} Reason: {reason} {cadence_summary} Change or stop it in the mission panel.", plans::one_line(&objective, 400)),
                    true,
                )?;
            }
            id
        }
    };
    Ok(Ok(one(ctx.db, id)?.expect("the mission exists")))
}

/// Sets or updates the bot's mission, or clears/stops the active mission when `objective` is empty.
pub(crate) fn save_or_clear(
    ctx: &Ctx<'_>,
    bot: &Bot,
    objective: &str,
    options: &Options,
    author: Author<'_>,
) -> rusqlite::Result<Result<Option<Mission>, String>> {
    if !objective.trim().is_empty() {
        return Ok(set(ctx, bot, objective, options, author)?.map(Some));
    }
    let name = notes::line(&bot.name);
    if let Some(why) = barred(bot, &author) {
        return Ok(Err(why.into()));
    }
    let (by, reason) = match &author {
        Author::Person => (None, ""),
        Author::Bot(reason) => (Some(name.clone()), reason.trim()),
        Author::Chief(chief, reason) => (
            Some(format!("{} (chief of staff)", notes::line(&chief.name))),
            reason.trim(),
        ),
    };
    if by.is_some() && clean(reason, TEXT_CHARS).is_none() {
        return Ok(Err("Say why in `reason`: the person reads it.".into()));
    }
    let reason = clean(reason, TEXT_CHARS).unwrap_or_default();
    let Some(existing) = live(ctx.db, &bot.id)? else {
        return Ok(Ok(None));
    };
    if matches!(author, Author::Bot(_))
        && existing.changed_ms.is_some_and(|changed| changed > ctx.now - BOT_CHANGE_MS)
    {
        return Ok(Err("You changed your mission within the last day. Keep the idea with `mission_note` and decide again tomorrow.".into()));
    }
    if let Some(who) = &by {
        let why = if reason.is_empty() { String::new() } else { format!(" Reason: {reason}") };
        log(
            ctx,
            &existing,
            "changed",
            &format!("Mission cleared by {who}. It was: {}.{why}", plans::one_line(&existing.objective, 300)),
        )?;
    }
    let stopped = stop(ctx, &bot.id)?;
    if let (Some(who), Some(mission)) = (&by, &stopped) {
        told(
            ctx,
            mission,
            &format!(
                "{who} cleared {name}'s mission. Reason: {reason} (It was: {}.) Set it again in the mission panel if you disagree.",
                plans::one_line(&existing.objective, 200)
            ),
            true,
        )?;
    }
    Ok(Ok(stopped))
}

/// The person changes only when the mission wakes its bot (the Heartbeat switch) or its budget: the direction, the
/// journal and the numbers stay. A bot without a live mission gets one when its timer is turned on.
pub(crate) fn save_settings(ctx: &Ctx<'_>, bot: &Bot, options: &Options) -> rusqlite::Result<Result<Option<Mission>, String>> {
    if options.is_empty() {
        return Ok(Err("Give the mission in `objective` (empty clears it), or a setting to change.".into()));
    }
    if let Err(why) = checked_options(options) {
        return Ok(Err(why));
    }
    if bot.main && options.wake_mode == Some(WakeMode::MainDirected) {
        return Ok(Err(MAIN_KEEPS_TIMER.into()));
    }
    if let Some(mut mission) = live(ctx.db, &bot.id)? {
        mission.take_options(options, ctx.now);
        save(ctx, &mission)?;
        return Ok(Ok(one(ctx.db, mission.id)?));
    }
    match options.wake_mode {
        Some(WakeMode::SelfTimer) => {}
        // Its heartbeat is off already.
        Some(WakeMode::MainDirected) => return Ok(Ok(None)),
        None => return Ok(Err("This bot has no mission. Turn on its heartbeat, or give the mission in `objective`.".into())),
    }
    let mut mission = match set(ctx, bot, DEFAULT_OBJECTIVE, options, Author::Person)? {
        Ok(mission) => mission,
        Err(why) => return Ok(Err(why)),
    };
    // A switch is not a task: the first cycle comes one interval from now.
    mission.next_ms = ctx.now + mission.interval_seconds * 1_000;
    save(ctx, &mission)?;
    Ok(Ok(one(ctx.db, mission.id)?))
}

/// The app registers the new bot before delivering its main bot's creation decision.
pub(super) fn plant(ctx: &Ctx<'_>, bot: &Bot, chief_id: &str, objective: &str, reason: &str) -> rusqlite::Result<Result<Mission, String>> {
    let Some(chief) = super::main_bot(ctx.db)?.filter(|c| c.id == chief_id && c.id != bot.id) else {
        return Ok(Err("The creator must be this workspace's main bot.".into()));
    };
    // A retry or a racing person edit keeps the mission, even if it has since been stopped.
    if let Some(existing) = latest(ctx.db, &bot.id, ctx.now)? { return Ok(Ok(existing)); }
    set(ctx, bot, objective, &Options::default(), Author::Chief(&chief, reason))
}

fn drop_pending(ctx: &Ctx<'_>, mission: i64) -> rusqlite::Result<()> {
    ctx.db.execute(
        "UPDATE bot_outbox SET state='dropped',outcome='stopped' WHERE mission=?1 AND state='pending'",
        [mission],
    )?;
    Ok(())
}

/// A queued cycle cannot fire or retry across the person's initiative switch. A typed cycle may finish.
pub(super) fn hold_untyped(db: &rusqlite::Connection, bot: &str) -> rusqlite::Result<()> {
    db.execute("UPDATE bot_missions SET attempt=NULL,outbox=NULL,tries=0,reporting=0 WHERE bot=?1 AND outbox IN
        (SELECT id FROM bot_outbox WHERE bot=?1 AND state IN ('pending','failed','dropped'))", [bot])?;
    db.execute("UPDATE bot_outbox SET state='dropped',outcome='stopped' WHERE bot=?1 AND mission IS NOT NULL AND state='pending'", [bot])?;
    Ok(())
}

/// Mission pausing is disabled (#46185): a mission stays active as long as its direction is set.
pub(crate) fn pause(_ctx: &Ctx<'_>, _bot: &str) -> Result<Mission, String> {
    Err("Missions cannot be paused. Clear the mission direction or stop the mission instead.".into())
}

/// Harmlessly unpauses any legacy paused row if an older client calls `/resume`.
pub(crate) fn resume(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<Option<Mission>> {
    let Some(mut mission) = live(ctx.db, bot)? else {
        return Ok(None);
    };
    if mission.state != "paused" {
        return Ok(Some(mission));
    }
    mission.missed = 0;
    mission.consecutive_low_value = 0;
    mission.backoff_until_ms = None;
    if mission.spend_day.as_deref() != Some(&day(ctx.now)) {
        mission.spend_day = Some(day(ctx.now));
        mission.spent_today_usd = 0.0;
    }
    mission.state = "active".into();
    mission.pause = None;
    mission.next_ms = ctx.now;
    save(ctx, &mission)?;
    one(ctx.db, mission.id)
}

/// The next cycle of an active mission is due now (also works for `main_directed` missions).
pub(crate) fn run_now(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<Option<Mission>> {
    let Some(mut mission) = live(ctx.db, bot)?.filter(|mission| mission.state == "active" && mission.attempt.is_none()) else {
        return Ok(None);
    };
    mission.next_ms = ctx.now;
    mission.backoff_until_ms = None;
    mission.wake_pending = true;
    save(ctx, &mission)?;
    one(ctx.db, mission.id)
}

/// The person ends the mission. Its journal and metrics stay readable.
pub(crate) fn stop(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<Option<Mission>> {
    let Some(mut mission) = live(ctx.db, bot)? else {
        return Ok(None);
    };
    drop_pending(ctx, mission.id)?;
    mission.state = "stopped".into();
    mission.pause = None;
    mission.attempt = None;
    mission.late_attempt = None;
    mission.outbox = None;
    mission.wake_pending = false;
    mission.wake_focus = None;
    mission.wake_at_ms = None;
    mission.wake_open_todos = None;
    mission.wake_stale_todos = None;
    mission.detail = "Stopped by you.".into();
    save(ctx, &mission)?;
    one(ctx.db, mission.id)
}

/// The ids in `about`, each once and in one spelling.
fn checked_about(about: &[String]) -> Result<Vec<String>, String> {
    let mut refs: Vec<String> = Vec::new();
    for raw in about {
        let wanted = raw.trim().to_ascii_lowercase();
        let reference = wanted
            .split_once(':')
            .filter(|(kind, _)| matches!(*kind, "msg" | "board" | "note"))
            .and_then(|(kind, id)| id.parse::<i64>().ok().filter(|id| *id > 0).map(|id| format!("{kind}:{id}")));
        let Some(reference) = reference else {
            return Err("Give `about` as ids from \"Waiting on bots\", such as msg:812, board:41 or note:77.".into());
        };
        if !refs.contains(&reference) {
            refs.push(reference);
        }
    }
    if refs.len() > MAX_ABOUT {
        return Err(format!("Give at most {MAX_ABOUT} ids in `about`."));
    }
    Ok(refs)
}

/// How a wake's `signal` entry starts when it was about something. It stands first, so neither a long focus cuts it
/// off nor a focus that quotes one counts.
fn about_mark(refs: &[String]) -> String {
    if refs.is_empty() { String::new() } else { format!("[about {}] ", refs.join(" ")) }
}

/// When the bot was last woken about one of these within the cooldown, and about which.
fn woken_about(db: &rusqlite::Connection, bot: &str, refs: &[String], now: i64) -> rusqlite::Result<Option<(String, i64)>> {
    if refs.is_empty() {
        return Ok(None);
    }
    let wakes: Vec<(String, i64)> = db
        .prepare_cached(
            "SELECT l.text,l.at_ms FROM bot_mission_log l JOIN bot_missions m ON m.id=l.mission
             WHERE m.bot=?1 AND l.kind='signal' AND l.at_ms>?2 ORDER BY l.id DESC",
        )?
        .query_map(params![bot, now - ABOUT_COOLDOWN_MS], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(wakes.into_iter().find_map(|(text, at_ms)| {
        let (marked, _) = text.strip_prefix("[about ")?.split_once(']')?;
        let again = marked.split(' ').find(|known| refs.iter().any(|wanted| wanted == known))?;
        Some((again.to_owned(), at_ms))
    }))
}

/// Main-bot-only targeted dispatch (`mission_wake` MCP / `bot mission wake NAME [--focus TEXT] [--about IDS] [--cleanup]`):
/// starts one tracked mission cycle on the chosen worker bot with optional focus (`cycle++`,
/// tracked attempt token so `mission_report(value=...)` updates auto-backoff). When `cleanup` is true,
/// enforces the 24h per-bot `last_cleanup_nudge_ms` cooldown, stamps `last_cleanup_nudge_ms = now`,
/// and directs the worker to audit stalling Todos (#45199/#45429). `about` names what waits for the bot; the same
/// thing does not wake it twice within 24 hours.
pub(crate) fn wake_by_chief(
    ctx: &Ctx<'_>,
    caller: &Bot,
    target_name: &str,
    focus: Option<&str>,
    cleanup: bool,
    about: &[String],
) -> rusqlite::Result<Result<String, String>> {
    if !caller.main {
        return Ok(Err(
            "Only the chief of staff (the main bot) can wake another bot's mission.".into(),
        ));
    }
    let query = target_name.trim();
    if query.is_empty() {
        return Ok(Err("Give the name of the bot to wake.".into()));
    }
    let target = super::all(ctx.db)?.into_iter().find(|other| {
        other.name.eq_ignore_ascii_case(query) || other.id.eq_ignore_ascii_case(query)
    });
    let Some(target) = target else {
        return Ok(Err(format!("There is no bot named {}.", notes::line(query))));
    };
    let name = notes::line(&target.name);
    if target.id == caller.id {
        return Ok(Err(
            "Cannot wake yourself with `mission_wake`; your own heartbeat handles your cycles."
                .into(),
        ));
    }
    if target.sleeping {
        return Ok(Err(format!("{name} is sleeping until woken.")));
    }
    if !target.takes_initiative {
        return Ok(Err(format!(
            "{name} has takes_initiative off and cannot run autonomous mission cycles."
        )));
    }
    let about = match checked_about(about) {
        Ok(refs) => refs,
        Err(why) => return Ok(Err(why)),
    };
    let cleaned_focus = match focus {
        Some(raw) if !raw.trim().is_empty() => match clean(raw, TEXT_CHARS) {
            Some(cleaned) => Some(cleaned),
            None => {
                return Ok(Err(format!(
                    "Give `focus` in plain text of at most {TEXT_CHARS} characters."
                )));
            }
        },
        _ => None,
    };
    let Some(mut mission) = live(ctx.db, &target.id)? else {
        return Ok(Err(format!("{name} has no live mission.")));
    };
    if mission.state != "active" {
        return Ok(Err(format!(
            "{name}'s mission is {} (not active).",
            mission.state
        )));
    }
    if mission.attempt.is_some() {
        return Ok(Err(format!(
            "{name} is already working on mission cycle {}.",
            mission.cycle
        )));
    }
    if cleanup
        && let Some(last_nudge) = mission.last_cleanup_nudge_ms
        && ctx.now.saturating_sub(last_nudge) < CLEANUP_NUDGE_COOLDOWN_MS
    {
        return Ok(Err(format!(
            "{name} was already nudged for todo cleanup within the last 24 hours (cooldown until {}).",
            notes::clock(last_nudge + CLEANUP_NUDGE_COOLDOWN_MS, ctx.zone)
        )));
    }
    if let Some((again, at_ms)) = woken_about(ctx.db, &target.id, &about, ctx.now)? {
        return Ok(Err(format!(
            "{name} was already woken about {again} within the last 24 hours (cooldown until {}).",
            notes::clock(at_ms + ABOUT_COOLDOWN_MS, ctx.zone)
        )));
    }
    let today = day(ctx.now);
    if mission.spend_day.as_deref() != Some(&today) {
        mission.spend_day = Some(today);
        mission.spent_today_usd = 0.0;
    }
    if let Some(budget) = mission.daily_budget_usd
        && mission.spent_today_usd >= budget
    {
        return Ok(Err(format!(
            "{name} reached today's mission budget (${:.2} of ${budget:.2}).",
            mission.spent_today_usd
        )));
    }
    let effective_focus = if cleanup {
        Some(match &cleaned_focus {
            Some(f) => format!("{f} — {CLEANUP_FOCUS_INSTRUCTION}"),
            None => CLEANUP_FOCUS_INSTRUCTION.to_owned(),
        })
    } else {
        cleaned_focus.clone()
    };
    let effective_focus = if about.is_empty() {
        effective_focus
    } else {
        let settle = format!(
            "Settle what waits for you: {} (msg: a bot's message to you, board: the message board, note: the person's note in your journal).",
            about.join(", ")
        );
        Some(effective_focus.map_or_else(|| settle.clone(), |focus| format!("{focus} — {settle}")))
    };
    let attempt = token();
    let open_snapshot = open_non_helper_todos_count(ctx.db, &target.id)?;
    let stale_snapshot = stale_todos_for_bot(ctx.db, &target.id, &target.agent_name, ctx.now)?.count as i64;
    mission.cycle += 1;
    mission.reporting = ctx.now >= mission.report_due_ms;
    mission.wake_pending = false;
    mission.wake_focus = effective_focus;
    mission.wake_at_ms = Some(ctx.now);
    mission.wake_open_todos = Some(open_snapshot);
    mission.wake_stale_todos = Some(stale_snapshot);
    if cleanup {
        mission.last_cleanup_nudge_ms = Some(ctx.now);
    }
    let text = mission.request(ctx, &target, &attempt, REQUEST_BYTES)?;
    let outbox = post(
        ctx,
        Post {
            bot: &mission.bot,
            text: &text,
            cause: "note",
            mission: Some(mission.id),
            ..Post::default()
        },
    )?;
    mission.attempt = Some(attempt);
    mission.late_attempt = None;
    mission.outbox = Some(outbox);
    mission.format_retried = false;
    mission.tries = 1;
    save(ctx, &mission)?;
    let signal = match (cleanup, &cleaned_focus) {
        (true, Some(f)) => format!(
            "Woken by {} (chief of staff) for todo cleanup: {f}",
            notes::line(&caller.name)
        ),
        (true, None) => format!(
            "Woken by {} (chief of staff) for todo cleanup.",
            notes::line(&caller.name)
        ),
        (false, Some(f)) => format!("Woken by {} (chief of staff): {f}", notes::line(&caller.name)),
        (false, None) => format!("Woken by {} (chief of staff).", notes::line(&caller.name)),
    };
    log(ctx, &mission, "signal", &format!("{}{signal}", about_mark(&about)))?;
    let focus_suffix = cleaned_focus
        .as_deref()
        .map_or(String::new(), |f| format!(" Focus: {f}"));
    let cleanup_suffix = if cleanup {
        " Cleanup audit requested (24h cooldown stamped)."
    } else {
        ""
    };
    Ok(Ok(format!(
        "Woke {name} for mission cycle {}. It will report back with `mission_report`.{cleanup_suffix}{focus_suffix}",
        mission.cycle
    )))
}

/// Main-bot-only previous-nudge value rating (`mission_rate` MCP / `bot mission rate NAME VALUE [--reason TEXT]`):
/// updates `last_cycle_value`, adjusts `consecutive_low_value` and `backoff_until_ms` (`Mission::low_value_backoff_ms`),
/// and records a `rate` journal entry without waking the worker bot (0 worker tokens).
pub(crate) fn rate_by_chief(
    ctx: &Ctx<'_>,
    caller: &Bot,
    target_name: &str,
    value_raw: &str,
    reason: Option<&str>,
) -> rusqlite::Result<Result<String, String>> {
    if !caller.main {
        return Ok(Err(
            "Only the chief of staff (the main bot) can rate another bot's mission cycle.".into(),
        ));
    }
    let query = target_name.trim();
    if query.is_empty() {
        return Ok(Err("Give the name of the bot to rate.".into()));
    }
    let Some(value) = CycleValue::parse(value_raw) else {
        return Ok(Err(
            "Argument `value` must be one of: productive, blocked, no_op.".into(),
        ));
    };
    let target = super::all(ctx.db)?.into_iter().find(|other| {
        other.name.eq_ignore_ascii_case(query) || other.id.eq_ignore_ascii_case(query)
    });
    let Some(target) = target else {
        return Ok(Err(format!("There is no bot named {}.", notes::line(query))));
    };
    let name = notes::line(&target.name);
    if target.id == caller.id {
        return Ok(Err("Cannot rate your own mission with `mission_rate`.".into()));
    }
    let cleaned_reason = match reason {
        Some(raw) if !raw.trim().is_empty() => match clean(raw, TEXT_CHARS) {
            Some(cleaned) => Some(cleaned),
            None => {
                return Ok(Err(format!(
                    "Give `reason` in plain text of at most {TEXT_CHARS} characters."
                )));
            }
        },
        _ => None,
    };
    let Some(mut mission) = live(ctx.db, &target.id)? else {
        return Ok(Err(format!("{name} has no live mission.")));
    };
    mission.last_cycle_value = Some(value);
    match value {
        CycleValue::Productive => {
            mission.consecutive_low_value = 0;
            mission.backoff_until_ms = None;
        }
        CycleValue::Blocked | CycleValue::NoOp => {
            mission.consecutive_low_value += 1;
            mission.backoff_until_ms = Some(ctx.now + mission.low_value_backoff_ms());
        }
    }
    mission.updated_ms = ctx.now;
    save(ctx, &mission)?;
    let log_text = match &cleaned_reason {
        Some(r) => format!(
            "Rated {} by {} (chief of staff): {r}",
            value.as_str(),
            notes::line(&caller.name)
        ),
        None => format!(
            "Rated {} by {} (chief of staff).",
            value.as_str(),
            notes::line(&caller.name)
        ),
    };
    log(ctx, &mission, "rate", &log_text)?;
    let backoff_note = match mission.backoff_until_ms {
        Some(until) => format!(
            " Backoff set ({} consecutive low-value) until {}.",
            mission.consecutive_low_value,
            notes::clock(until, ctx.zone)
        ),
        None => " Backoff cleared.".to_owned(),
    };
    Ok(Ok(format!(
        "Rated {name}'s previous cycle as `{}` (0 worker tokens).{backoff_note}",
        value.as_str()
    )))
}

/// One cutover per workspace, in the same transaction as admission. Within each collision group,
/// never advance a deadline or reschedule a running, suspended or over-budget cycle.
fn spread_four_hour_missions(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    if ctx.db.execute("INSERT OR IGNORE INTO bot_state(key,value) VALUES('mission_spread_v1',?1)", [ctx.now])? == 0 {
        return Ok(());
    }
    let rows = ctx.db.prepare_cached(
        "SELECT m.id,m.next_ms FROM bot_missions m JOIN bots b ON b.id=m.bot
         WHERE m.state='active' AND m.attempt IS NULL AND m.wake_mode='self_timer' AND m.interval_seconds=?1
           AND b.removed_ms IS NULL AND NOT b.sleeping AND b.takes_initiative
           AND (m.daily_budget_usd IS NULL OR m.spent_today_usd<m.daily_budget_usd)
         ORDER BY m.next_ms,m.id",
    )?.query_map([DEFAULT_INTERVAL], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Adjacent starts exactly one pacing interval apart already fit.
    for group in rows.chunk_by(|a, b| b.1.saturating_sub(a.1) < START_SPACING_MS) {
        if group.len() < 2 { continue; }
        let spacing = DEFAULT_INTERVAL * 1_000 / group.len() as i64;
        let mut slot = ctx.now;
        for &(id, due) in group {
            slot = slot.max(due);
            if slot > due {
                ctx.db.execute("UPDATE bot_missions SET next_ms=?2,updated_ms=?3 WHERE id=?1", params![id, slot, ctx.now])?;
            }
            slot = slot.saturating_add(spacing);
        }
    }
    Ok(())
}

const START_SPACING_MS: i64 = 60_000;
pub(super) const PRESSURE_RETRY_MS: i64 = 60_000;

/// Keep the oldest due time intact during pressure. A cancelled, untyped cycle
/// releases its pacing window immediately (sleep and initiative toggles).
fn admission_open(db: &rusqlite::Connection, now: i64) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT NOT EXISTS(SELECT 1 FROM bot_state WHERE key='mission_retry_ms' AND CAST(value AS INTEGER)>?1)
            AND NOT EXISTS(SELECT 1 FROM bot_state s JOIN bot_outbox o ON o.id=CAST(s.value AS INTEGER)
                WHERE s.key='mission_last_start' AND o.created_ms>?2 AND o.state IN ('pending','typing','typed'))",
    )?.query_row(params![now, now - START_SPACING_MS], |r| r.get(0))
}

/// Only sample Core for due work. Recheck eligibility inside the desk transaction.
pub(super) fn needs_capacity(db: &rusqlite::Connection, now: i64) -> rusqlite::Result<bool> {
    let due = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM bot_missions m JOIN bots b ON b.id=m.bot
         WHERE m.attempt IS NULL AND b.removed_ms IS NULL AND NOT b.sleeping AND b.takes_initiative
           AND m.state='active'
           AND (m.wake_mode='self_timer' OR m.wake_pending!=0)
           AND (m.wake_pending!=0 OR m.backoff_until_ms IS NULL OR m.backoff_until_ms<=?1)
           AND (m.next_ms<=?1 OR m.wake_pending!=0)
           AND (m.daily_budget_usd IS NULL OR m.spend_day IS NOT ?2 OR m.spent_today_usd < m.daily_budget_usd)
           AND NOT EXISTS(SELECT 1 FROM bot_outbox WHERE bot=m.bot AND state IN ('pending','typing')))",
    )?.query_row(params![now, day(now)], |r| r.get::<_, bool>(0))?;
    Ok(due && admission_open(db, now)?)
}

/// Advisory only until shared leases supply background headroom. The current
/// per-agent policy is not a fleet cap. Never reserve a slot here.
const MISSION_PRESSURE_WORKERS: usize = 5;

fn under_pressure(db: &rusqlite::Connection, agents: &[crate::core::Terminal], overloaded: bool) -> rusqlite::Result<bool> {
    if overloaded { return Ok(true); }
    let live: Vec<_> = agents.iter().filter(|a| a.state == "live").filter_map(|a| a.launch_key()).collect();
    db.prepare_cached(
        "SELECT (SELECT count(*) FROM helpers h JOIN journal j ON j.id=h.launch
                 WHERE j.state='pending' OR j.launch_key IN (SELECT value FROM json_each(?1)))
              + (SELECT count(*) FROM job_attempts WHERE status IN ('dispatching','running')) >= ?2",
    )?.query_row(params![serde_json::json!(live).to_string(), MISSION_PRESSURE_WORKERS], |r| r.get(0))
}

/// Admit one cycle at a time. A bot with other queued work gets that first.
pub(super) fn advance(ctx: &Ctx<'_>, agents: Option<&[crate::core::Terminal]>, overloaded: bool) -> rusqlite::Result<usize> {
    let today = day(ctx.now);
    let legacy: Vec<Mission> = ctx.db.prepare_cached(&format!(
        "SELECT {MISSION} FROM bot_missions WHERE state!='stopped' AND last_spend_usd IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM bots WHERE id=bot_missions.bot AND sleeping)"
    ))?.query_map([], read_mission)?.collect::<Result<_, _>>()?;
    for mission in legacy {
        if let Some(bot) = super::one(ctx.db, &mission.bot)? {
            settle_legacy_spend(ctx.db, &mission, &bot, &today)?;
        }
    }
    ctx.db.execute(
        "UPDATE bot_missions SET spend_day=?1,spent_today_usd=0 WHERE state!='stopped' AND spend_day IS NOT ?1
         AND NOT EXISTS (SELECT 1 FROM bots WHERE id=bot_missions.bot AND sleeping)",
        [&today],
    )?;
    spread_four_hour_missions(ctx)?;
    let due: Vec<Mission> = ctx
        .db
        .prepare_cached(&format!(
            "SELECT {MISSION} FROM bot_missions
             WHERE attempt IS NULL
               AND state='active'
               AND NOT EXISTS(SELECT 1 FROM bots WHERE id=bot_missions.bot AND (NOT takes_initiative OR sleeping) AND removed_ms IS NULL)
               AND (wake_mode='self_timer' OR wake_pending!=0)
               AND (wake_pending!=0 OR backoff_until_ms IS NULL OR backoff_until_ms<=?1)
               AND (next_ms<=?1 OR wake_pending!=0)
             ORDER BY next_ms,id LIMIT 64"
        ))?
        .query_map([ctx.now], read_mission)?
        .collect::<Result<_, _>>()?;
    // Consume this sample at most once, but still process removals and daily-budget skips for the rest.
    let mut sample = if !due.is_empty() && admission_open(ctx.db, ctx.now)? { agents } else { None };
    let mut admitted = 0;
    for mut mission in due {
        let Some(bot) = super::one(ctx.db, &mission.bot)? else {
            mission.state = "stopped".into();
            mission.pause = None;
            mission.wake_pending = false;
            mission.detail = "The bot was removed.".into();
            save(ctx, &mission)?;
            continue;
        };
        let waiting: bool = ctx.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_outbox WHERE bot=?1 AND state IN ('pending','typing'))",
            [&mission.bot],
            |row| row.get(0),
        )?;
        if waiting {
            continue;
        }
        if let Some(budget) = mission.daily_budget_usd
            && mission.spent_today_usd >= budget
        {
            // Keep state='active' (never pause for daily budget); defer until UTC midnight rollover.
            let tomorrow_utc = next_utc_midnight_ms(ctx.now);
            let notify_budget = mission.next_ms < tomorrow_utc;
            mission.wake_pending = false;
            mission.next_ms = mission.next_ms.max(tomorrow_utc);
            save(ctx, &mission)?;
            if notify_budget {
                told(
                    ctx,
                    &mission,
                    &format!(
                        "Daily mission budget reached (${:.2} of ${budget:.2}). Next cycle waits until tomorrow (UTC).",
                        mission.spent_today_usd
                    ),
                    false,
                )?;
            }
            continue;
        }
        // Main bot heartbeat: refresh worker backoffs on genuinely new actionable deltas before
        // rendering the read-only Fleet Mission Digest, then apply quiet overnight (23:00–07:00
        // person local TZ unless urgent condition) and 0-token all-quiet skip gate.
        if bot.main {
            reset_backoff_for_new_deltas(ctx)?;
        }
        if bot.main && mission.wake_mode == WakeMode::SelfTimer && !mission.wake_pending {
            let person_zone = crate::person_profile::zone(ctx.db, ctx.zone)?;
            let jarvis_last_cycle = last_cycle_ms(ctx.db, mission.id)?.unwrap_or(0);
            // What came after its newest cycle was started was not in that cycle's prompt.
            let shown_until = last_cycle_start_ms(ctx.db, &mission)?.unwrap_or(0);
            let urgent_overnight = has_urgent_work_since(ctx.db, Some(jarvis_last_cycle))?
                || super::board::has_urgent_since(ctx.db, shown_until)?;
            if !in_waking_hours(ctx.now, person_zone) && !urgent_overnight {
                let next_wake = next_waking_ms(ctx.now, person_zone);
                log(
                    ctx,
                    &mission,
                    "skipped_quiet_hours",
                    &format!(
                        "Heartbeat skipped (quiet hours 23:00–07:00 {}); next wake at {}.",
                        person_zone.name(),
                        notes::clock(next_wake, person_zone)
                    ),
                )?;
                mission.next_ms = next_wake;
                save(ctx, &mission)?;
                continue;
            }
            let urgent = urgent_overnight || has_urgent_work(ctx.db)?;
            if !urgent {
                let digest = fleet_digest(ctx.db, &bot.id, ctx.now)?;
                if !digest.entries.is_empty()
                    && digest.eligible_count == 0
                    && digest.cleanup_due_count == 0
                    && digest.main_ready_todos == 0
                    && digest.main_stale_todos == 0
                    && !waiting_on_bots(ctx.db, &bot, ctx.now)?.has_news_since(shown_until)
                {
                    log(
                        ctx,
                        &mission,
                        "skipped_all_quiet",
                        &format!(
                            "Heartbeat skipped (all quiet): 0/{} active workers eligible, 0 cleanup_due, 0 main ready/stale todos.",
                            digest.entries.len()
                        ),
                    )?;
                    mission.next_ms = ctx.now + mission.interval_seconds * 1_000;
                    save(ctx, &mission)?;
                    continue;
                }
            }
        }
        // A worker on its own timer: day and night, but not when a cycle would only cost tokens. The person's own
        // "Run a cycle now" (`wake_pending`) always runs.
        if !bot.main
            && mission.wake_mode == WakeMode::SelfTimer
            && !mission.wake_pending
            && heartbeat_can_wait(ctx.db, &bot, sample)?
        {
            mission.next_ms = ctx.now + mission.interval_seconds * 1_000;
            save(ctx, &mission)?;
            continue;
        }
        let Some(agents) = sample.take() else { continue };
        if under_pressure(ctx.db, agents, overloaded)? {
            ctx.db.execute("INSERT OR REPLACE INTO bot_state(key,value) VALUES('mission_retry_ms',?1)",
                [ctx.now + PRESSURE_RETRY_MS])?;
            continue;
        }
        let attempt = token();
        mission.cycle += 1;
        mission.reporting = ctx.now >= mission.report_due_ms;
        mission.wake_pending = false;
        mission.wake_at_ms = None;
        mission.wake_open_todos = None;
        mission.wake_stale_todos = None;
        let text = mission.request(ctx, &bot, &attempt, REQUEST_BYTES)?;
        let outbox = post(
            ctx,
            Post { bot: &mission.bot, text: &text, cause: "note", mission: Some(mission.id), ..Post::default() },
        )?;
        mission.attempt = Some(attempt);
        mission.late_attempt = None;
        mission.outbox = Some(outbox);
        mission.format_retried = false;
        mission.tries = 1;
        save(ctx, &mission)?;
        ctx.db.execute("INSERT OR REPLACE INTO bot_state(key,value) VALUES('mission_last_start',?1)", [outbox])?;
        admitted += 1;
    }
    Ok(admitted)
}

/// What a reply to a mission cycle leaves for the chat.
pub(crate) struct Settled {
    /// The reply without its report line.
    pub text: String,
    /// A line for the person after the reply, and whether it alerts them.
    pub after: Option<(String, bool)>,
    /// The reply is a weekly report: it is marked unread.
    pub unread: bool,
    /// The reply alerts the person: the chief of staff's weekly report, or any bot's without a chief.
    pub notify: bool,
}

/// The bot's agent answered the cycle typed from outbox row `outbox`.
pub(crate) fn settle(ctx: &Ctx<'_>, bot: &Bot, id: i64, outbox: i64, reply: &str, person_turn: bool) -> rusqlite::Result<Option<Settled>> {
    let Some(mut mission) = one(ctx.db, id)? else {
        return Ok(None);
    };
    let read = Report::read(reply);
    let prose = |report: &Report, prose: &str| {
        if prose.is_empty() { report.did.trim().to_owned() } else { prose.to_owned() }
    };
    let quiet = |text: String| Settled { text, after: None, unread: false, notify: false };
    // A late answer to a cycle of a mission that was stopped or went on is only shown.
    if mission.state == "stopped" || mission.outbox != Some(outbox) {
        return Ok(read.map(|(report, text)| quiet(prose(&report, &text))));
    }
    let weekly = mission.reporting;
    let loud = weekly && (bot.main || chief(ctx, &bot.id)?.is_none());
    let expected = mission.attempt.clone().or_else(|| mission.late_attempt.clone());
    let Some(expected) = expected else {
        // The report came through the tool already; this is the bot's prose for the same cycle.
        mission.outbox = None;
        mission.reporting = false;
        save(ctx, &mission)?;
        let text = read.map_or_else(|| reply.to_owned(), |(report, text)| prose(&report, &text));
        return Ok(Some(Settled { text, after: None, unread: weekly, notify: loud }));
    };
    let Some((report, text)) = read.filter(|(report, _)| expected.eq_ignore_ascii_case(report.cycle.trim())) else {
        if person_turn && mission.attempt.is_some() {
            mission.late_attempt = mission.attempt.take();
            mission.next_ms = ctx.now + mission.interval_seconds * 1_000;
        } else if mission.attempt.is_some() {
            if !mission.format_retried && mission.state == "active" && bot.takes_initiative && !bot.sleeping {
                let text = Mission::format_request(&expected);
                mission.outbox = Some(post(ctx, Post { bot: &mission.bot, text: &text, cause: "note", mission: Some(id), ..Post::default() })?);
                mission.format_retried = true;
                save(ctx, &mission)?;
                return Ok(Some(quiet(reply.to_owned())));
            }
            mission.miss(ctx, "The reply did not say how the cycle went (no report line).")?;
        }
        mission.outbox = None;
        mission.reporting = false;
        save(ctx, &mission)?;
        return Ok(Some(quiet(reply.to_owned())));
    };
    let after = mission.finish(ctx, bot, &report)?;
    mission.outbox = None;
    mission.reporting = false;
    save(ctx, &mission)?;
    Ok(Some(Settled { text: prose(&report, &text), after, unread: weekly, notify: loud }))
}

/// Settles the running cycle from a structured MCP `mission_report` call.
pub(crate) fn report_direct(ctx: &Ctx<'_>, bot: &Bot, report_json: &str) -> rusqlite::Result<Result<String, String>> {
    let Some(mut mission) = live(ctx.db, &bot.id)? else {
        return Ok(Err("This bot has no mission.".into()));
    };
    let Ok(report) = serde_json::from_str::<Report>(report_json) else {
        return Ok(Err("Send cycle, outcome (progress, no_progress or blocked) and did; value (productive, blocked or no_op), next, learned, question and metrics are optional.".into()));
    };
    if report.did.trim().is_empty() {
        return Ok(Err("Say in `did` what this cycle did and its concrete result.".into()));
    }
    let Some(expected) = mission.attempt.clone().or_else(|| mission.late_attempt.clone()) else {
        return Ok(Err("No mission cycle is waiting for a report. Keep a fact with `mission_note` instead.".into()));
    };
    if !expected.eq_ignore_ascii_case(report.cycle.trim()) {
        return Ok(Err(format!("Cycle token mismatch. Expected `{expected}` for cycle {}.", mission.cycle)));
    }
    // A tool report can arrive after the prose reply but before its nudge is typed.
    if mission.format_retried {
        ctx.db.execute(
            "UPDATE bot_outbox SET state='dropped',outcome='stopped' WHERE id=?1 AND mission=?2 AND state='pending'",
            params![mission.outbox, mission.id],
        )?;
    }
    let after = mission.finish(ctx, bot, &report)?;
    save(ctx, &mission)?;
    if let Some((line, notify)) = after {
        told(ctx, &mission, &line, notify)?;
    }
    let backoff_note = mission
        .backoff_until_ms
        .filter(|&until| until > ctx.now)
        .map_or(String::new(), |until| format!(" Backoff until {}.", notes::clock(until, ctx.zone)));
    let next_note = match mission.wake_mode {
        WakeMode::SelfTimer => format!(" The next cycle is due {}.", notes::clock(mission.next_ms, ctx.zone)),
        WakeMode::MainDirected => " Mode is main_directed (chief of staff wakes next cycle).".to_owned(),
    };
    Ok(Ok(format!(
        "Recorded the report for mission cycle {}.{next_note}{backoff_note}",
        mission.cycle,
    )))
}

/// The bot keeps a fact or decision in its mission's journal.
pub(crate) fn note(ctx: &Ctx<'_>, bot: &Bot, text: &str) -> rusqlite::Result<Result<String, String>> {
    let Some(mission) = live(ctx.db, &bot.id)? else {
        return Ok(Err("This bot has no mission to keep a note for.".into()));
    };
    let Some(text) = clean(text, TEXT_CHARS) else {
        return Ok(Err(format!("Give the note in plain text of at most {TEXT_CHARS} characters.")));
    };
    // Only the person's own notes carry their mark.
    let quoted = text.trim_start().to_lowercase().starts_with(PERSON_NOTE.trim_end().to_lowercase().as_str());
    log(ctx, &mission, "note", &if quoted { format!("Noted by the bot: {text}") } else { text })?;
    Ok(Ok("Kept in the mission journal. Every later cycle reads it.".into()))
}

/// The person keeps a fact or decision (`Keep` in the apps): marked as theirs, and new work for a bot that backed off.
pub(crate) fn note_by_person(ctx: &Ctx<'_>, bot: &Bot, text: &str) -> rusqlite::Result<Result<(), String>> {
    let Some(mission) = live(ctx.db, &bot.id)? else {
        return Ok(Err("This bot has no mission to keep a note for.".into()));
    };
    let Some(text) = clean(text, TEXT_CHARS) else {
        return Ok(Err(format!("Give the note in plain text of at most {TEXT_CHARS} characters.")));
    };
    log_whole(ctx, &mission, "note", &format!("{PERSON_NOTE}{text}"))?;
    reset_backoff(ctx.db, &bot.id, ctx.now)?;
    Ok(Ok(()))
}

/// The bot whose mission `bot` names in `target`; none is its own. Only the chief of staff names another one.
fn other_named(ctx: &Ctx<'_>, bot: &Bot, target: Option<&str>) -> rusqlite::Result<Result<Option<Bot>, String>> {
    let Some(name) = target.map(str::trim).filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case(&bot.name)) else {
        return Ok(Ok(None));
    };
    if !bot.main {
        return Ok(Err("Only the chief of staff (the main bot) sets another bot's mission. Suggest it to that bot or to the main bot.".into()));
    }
    let found = super::all(ctx.db)?.into_iter().find(|other| other.name.eq_ignore_ascii_case(name));
    Ok(found.map(Some).ok_or_else(|| format!("There is no bot named {}.", notes::line(name))))
}

/// `mission_set` and `bot mission set`: a mission's direction (`set_by_bot`), the chief of staff's settings of
/// when it wakes its bot, or both. A refusal changes nothing, so everything is checked before the first write.
pub(crate) fn change_by_bot(
    ctx: &Ctx<'_>,
    bot: &Bot,
    objective: Option<&str>,
    settings: &WakeSettings,
    reason: &str,
    target: Option<&str>,
) -> rusqlite::Result<Result<String, String>> {
    if settings.is_empty() {
        return match objective {
            Some(objective) => set_by_bot(ctx, bot, objective, reason, target),
            None => Ok(Err("Give the mission in `objective` (empty clears it), or a setting to change.".into())),
        };
    }
    if !bot.main {
        return Ok(Err("Only the chief of staff (the main bot) changes when a mission wakes its bot. Ask it for the change.".into()));
    }
    if objective.is_some_and(|objective| objective.trim().is_empty()) {
        return Ok(Err("Clear the mission or change its settings, not both.".into()));
    }
    let other = match other_named(ctx, bot, target)? {
        Ok(other) => other,
        Err(why) => return Ok(Err(why)),
    };
    let subject = other.as_ref().unwrap_or(bot);
    if let Some(why) = barred(subject, &Author::Chief(bot, reason)) {
        return Ok(Err(why.into()));
    }
    let Some(why) = clean(reason, TEXT_CHARS) else {
        return Ok(Err("Say why in `reason`: the person reads it.".into()));
    };
    let name = notes::line(&subject.name);
    let current = live(ctx.db, &subject.id)?;
    if current.is_none() && objective.is_none() {
        return Ok(Err(format!("{name} has no live mission. Give its `objective` too.")));
    }
    if let Err(refused) = settings.checked(current.as_ref(), subject.id == bot.id) {
        return Ok(Err(refused));
    }
    if let Some(objective) = objective
        && let Err(refused) = set_by_bot(ctx, bot, objective, reason, target)?
    {
        return Ok(Err(refused));
    }
    let mut mission = live(ctx.db, &subject.id)?.expect("the mission was just checked or set");
    let direction = objective.map_or_else(String::new, |_| format!("The mission of {name} is now: {} ", mission.objective));
    let changed = settings.apply(&mut mission, ctx.now);
    if changed.is_empty() {
        return Ok(Ok(format!("{direction}{name}'s mission already has these settings.")));
    }
    save(ctx, &mission)?;
    let changed = changed.join("; ");
    let who = format!("{} (chief of staff)", notes::line(&bot.name));
    log(ctx, &mission, "changed", &format!("Settings changed by {who}: {changed}. Reason: {why}"))?;
    // The Todo counts are the cycle's own bookkeeping: the journal keeps them, the person is not alerted.
    let person_told = settings.interval_seconds.is_some() || settings.wake_mode.is_some();
    if person_told {
        told(
            ctx,
            &mission,
            &format!("{who} changed {name}'s mission settings: {changed}. Reason: {why} Change them back in the mission panel if you disagree."),
            true,
        )?;
    }
    Ok(Ok(format!(
        "{direction}{name}'s mission settings: {changed}.{}",
        if person_told { " The person was told." } else { "" }
    )))
}

/// A bot sets or changes a mission: its own, or as chief of staff another bot's.
pub(crate) fn set_by_bot(
    ctx: &Ctx<'_>,
    bot: &Bot,
    objective: &str,
    reason: &str,
    target: Option<&str>,
) -> rusqlite::Result<Result<String, String>> {
    let other = match other_named(ctx, bot, target)? {
        Ok(other) => other,
        Err(why) => return Ok(Err(why)),
    };
    let target_name = notes::line(&other.as_ref().map_or(bot.name.clone(), |other| other.name.clone()));
    let saved = match &other {
        Some(other) => save_or_clear(ctx, other, objective, &Options::default(), Author::Chief(bot, reason))?,
        None => save_or_clear(ctx, bot, objective, &Options::default(), Author::Bot(reason))?,
    };
    Ok(saved.map(|mission| match mission {
        Some(mission) if mission.state == "stopped" => {
            format!("Cleared {target_name}'s mission. The person was told.")
        }
        Some(mission) => format!(
            "The mission of {target_name} is now: {} The person was told. Cycles come every {}.",
            mission.objective,
            every(mission.interval_seconds)
        ),
        None => format!("{target_name} already has no active mission."),
    }))
}

/// Cycles that did not reach the agent or got no report. One that did not arrive is typed once more. A
/// missed cycle does not stop the mission: the next one comes at its time.
pub(crate) fn overdue(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
    let running: Vec<Mission> = ctx
        .db
        .prepare_cached(&format!(
            "SELECT {MISSION} FROM bot_missions WHERE attempt IS NOT NULL AND NOT EXISTS (SELECT 1 FROM bots WHERE id=bot_missions.bot AND sleeping) AND state IN ('active','paused') ORDER BY id LIMIT 64"
        ))?
        .query_map([], read_mission)?
        .collect::<Result<_, _>>()?;
    let mut missed = 0;
    for mut mission in running {
        let row: Option<(String, i64, Option<String>, String)> = match mission.outbox {
            Some(outbox) => ctx
                .db
                .query_row(
                    "SELECT state,coalesce(typed_ms,created_ms),detail,text FROM bot_outbox WHERE id=?1",
                    [outbox],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?,
            None => None,
        };
        let name = notes::line(&super::name_of(ctx.db, &mission.bot));
        let Some((state, since, detail, text)) = row else {
            mission.miss(ctx, "The cycle was lost before it reached the agent.")?;
            save(ctx, &mission)?;
            missed += 1;
            continue;
        };
        match state.as_str() {
            "failed" | "dropped" if super::one(ctx.db, &mission.bot)?.is_some_and(|bot| !bot.takes_initiative) => {
                hold_untyped(ctx.db, &mission.bot)?;
            }
            "failed" | "dropped" if !mission.format_retried && mission.tries < 2 && mission.state == "active" => {
                let outbox = post(
                    ctx,
                    Post { bot: &mission.bot, text: &text, cause: "note", mission: Some(mission.id), ..Post::default() },
                )?;
                mission.outbox = Some(outbox);
                mission.tries += 1;
                save(ctx, &mission)?;
            }
            "failed" | "dropped" => {
                mission.miss(
                    ctx,
                    &format!("The cycle did not reach {name}'s agent: {}", detail.as_deref().unwrap_or("it could not be typed.")),
                )?;
                mission.outbox = None;
                save(ctx, &mission)?;
                missed += 1;
            }
            "typed" | "typing" if since <= ctx.now - CYCLE_MS => {
                // A report that still comes for this cycle counts.
                mission.late_attempt = mission.attempt.clone();
                mission.miss(ctx, &format!("{name}'s agent gave no result for the cycle within two hours."))?;
                save(ctx, &mission)?;
                missed += 1;
            }
            _ => {}
        }
    }
    Ok(missed)
}

/// Every other bot's live mission, for the chief of staff: one line each, in at most `limit` bytes.
pub(crate) fn board(
    db: &rusqlite::Connection,
    except: Option<&str>,
    now: i64,
    zone: chrono_tz::Tz,
    limit: usize,
) -> rusqlite::Result<String> {
    let missions: Vec<Mission> = db
        .prepare_cached(&format!("SELECT {MISSION} FROM bot_missions WHERE state IN ('active','paused') ORDER BY id"))?
        .query_map([], read_mission)?
        .collect::<Result<_, _>>()?;
    let mut lines: Vec<String> = Vec::new();
    let others: Vec<&Mission> = missions.iter().filter(|mission| Some(mission.bot.as_str()) != except).collect();
    let mut used = 0;
    let today = day(now);
    for (at, mission) in others.iter().enumerate() {
        let name = notes::line(&super::name_of(db, &mission.bot));
        let mut meta = vec![
            mission.state.clone(),
            mission.wake_mode.as_str().to_owned(),
            format!("cycle {}", mission.cycle),
            format!("every {}", every(mission.interval_seconds)),
        ];
        if mission.is_over_budget(&today) {
            meta.push("daily budget reached".to_owned());
        }
        if let Some(val) = mission.last_cycle_value {
            if mission.consecutive_low_value > 0 {
                meta.push(format!("value: {} ({}x)", val.as_str(), mission.consecutive_low_value));
            } else {
                meta.push(format!("value: {}", val.as_str()));
            }
        }
        if let Some(until) = mission.backoff_until_ms.filter(|&u| u > now) {
            meta.push(format!("backoff until {}", notes::clock(until, zone)));
        }
        let mut line = format!(
            "- {name} [{}]: {}",
            meta.join(", "),
            plans::one_line(&mission.objective, 160)
        );
        if !mission.detail.is_empty() {
            line.push_str(&format!(" Last: {}", plans::one_line(&mission.detail, 200)));
        }
        if mission.stalls >= STALL_REVIEW {
            line.push_str(&format!(" Nothing new for {} cycles.", mission.stalls));
        }
        if mission.missed > 0 {
            line.push_str(&format!(" Missed {} cycles.", mission.missed));
        }
        let question: Option<String> = db
            .query_row(
                "SELECT text FROM bot_mission_log WHERE mission=?1 AND kind='question' AND cycle>=?2 ORDER BY id DESC LIMIT 1",
                params![mission.id, mission.cycle - 2],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(question) = question {
            line.push_str(&format!(" Open question: {}", plans::one_line(&question, 240)));
        }
        if used + line.len() + 1 > limit {
            lines.push(format!("(and {} more: `mission_board` shows all)", others.len() - at));
            break;
        }
        used += line.len() + 1;
        lines.push(line);
    }
    Ok(if lines.is_empty() { "No other bot has a mission.".into() } else { lines.join("\n") })
}

/// The line about its mission a bot's agent reads once, with its standing notes.
pub(crate) fn standing(db: &rusqlite::Connection, bot: &Bot) -> rusqlite::Result<String> {
    let mut line = match live(db, &bot.id)? {
        Some(mission) => {
            let cadence = match mission.wake_mode {
                WakeMode::SelfTimer => format!("SwarmHub brings you back to it every {} (a mission cycle).", every(mission.interval_seconds)),
                WakeMode::MainDirected => "The chief of staff wakes you for mission cycles when work is ready (in addition to messages, triggers and todos).".to_owned(),
            };
            format!(
                "\n- Your standing mission: {} {cadence} Keep durable facts and decisions with MCP `mission_note`; `mission_status` shows the journal. If the person's interest calls for a different direction, change it with `mission_set` and say why: they are told.",
                plans::one_line(&mission.objective, 600),
            )
        }
        None => "\n- You have no standing mission. A mission is a lasting direction you work on in cycles around the clock; unlike a goal it does not end. When the person gives you one, record it with MCP `mission_set` (objective, reason).".into(),
    };
    if bot.main {
        line.push_str("\n- You are the person's chief of staff: the other bots' mission questions and stalled missions come to you first. `mission_board` shows every bot's mission, `mission_wake` wakes a worker bot for one targeted cycle when it has genuine unblocked work, actionable `new:` arrivals, or `cleanup_due` stalling/orphaned `in_review` Todos (pass `cleanup: true` / `--cleanup`), and `mission_rate` downgrades a worker's previous low-value cycle into backoff without waking it. Answer what is yours to decide, bring the person only what they must decide, in one batch, and set or change a bot's mission with `mission_set` when their interest calls for it.");
    }
    Ok(line)
}

/// Human-readable summary of a bot's mission, for MCP `mission_status`.
pub(crate) fn status_text(ctx: &Ctx<'_>, bot: &Bot) -> rusqlite::Result<String> {
    let stale = super::playbooks::stale_status(ctx.db, &bot.id, ctx.now)?;
    let Some(mission) = latest(ctx.db, &bot.id, ctx.now)? else {
        return Ok(if stale.is_empty() { "This bot has no mission.".into() } else { format!("This bot has no mission.\n{stale}") });
    };
    let next_desc = match mission.wake_mode {
        WakeMode::SelfTimer => format!("every {} · next cycle {}", every(mission.interval_seconds), notes::clock(mission.next_ms, ctx.zone)),
        WakeMode::MainDirected => "main-directed (woken by chief of staff)".to_owned(),
    };
    let mut header = format!(
        "Mission #{} · state: {}{} · wake_mode: {} · cycle {} · {next_desc}",
        mission.id,
        mission.state,
        mission.pause.as_deref().map_or(String::new(), |why| format!(" ({why})")),
        mission.wake_mode.as_str(),
        mission.cycle,
    );
    if let Some(val) = mission.last_cycle_value {
        header.push_str(&format!(" · last_value: {}", val.as_str()));
        if mission.consecutive_low_value > 0 {
            header.push_str(&format!(" ({} consecutive low-value)", mission.consecutive_low_value));
        }
    }
    if let Some(until) = mission.backoff_until_ms.filter(|&u| u > ctx.now) {
        header.push_str(&format!(" · backoff until {}", notes::clock(until, ctx.zone)));
    }
    let mut lines = vec![header];
    if !stale.is_empty() { lines.push(stale); }
    lines.push(format!("Objective: {}", mission.objective));
    let today = day(ctx.now);
    if let Some(budget) = mission.daily_budget_usd {
        let spent_today = if mission.spend_day.as_deref() == Some(today.as_str()) {
            mission.spent_today_usd
        } else {
            0.0
        };
        let suffix = if spent_today >= budget {
            " (daily cap reached; waits until tomorrow UTC)"
        } else {
            ""
        };
        lines.push(format!("Daily budget: ${spent_today:.2} of ${budget:.2} spent today{suffix}"));
    }
    if let Some(attempt) = mission.attempt.as_deref().or(mission.late_attempt.as_deref()) {
        lines.push(format!("Cycle token waiting for a report: {attempt}"));
    }
    if !mission.next_step.is_empty() {
        lines.push(format!("Planned next: {}", mission.next_step));
    }
    for metric in &mission.metrics {
        lines.push(format!(
            "Metric {}: {} {} now, {} at the start ({} readings)",
            metric.name,
            number(metric.latest),
            metric.unit,
            number(metric.first),
            metric.readings
        ));
    }
    let entries = journal(ctx.db, mission.id, 30)?;
    if !entries.is_empty() {
        lines.push("Journal (newest last):".into());
        for entry in entries {
            lines.push(format!("- [cycle {}, {}] {}: {}", entry.cycle, notes::clock(entry.at_ms, ctx.zone), entry.kind, entry.text));
        }
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Settings, rules, testing};
    use crate::history::History;

    const NOON: i64 = 1_763_294_400_000;
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;

    fn advance(ctx: &Ctx<'_>) -> rusqlite::Result<usize> {
        let agents: &[crate::core::Terminal] = &[];
        super::advance(ctx, needs_capacity(ctx.db, ctx.now)?.then_some(agents), false)
    }

    fn pending(history: &History) -> Vec<(i64, String, Option<i64>)> {
        history
            .db()
            .unwrap()
            .prepare("SELECT id,text,mission FROM bot_outbox WHERE state='pending' ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn lines(history: &History, name: &str, kind: &str) -> Vec<(Option<String>, String, bool)> {
        rules::entries(
            &history.db().unwrap(),
            &rules::Lines { bot: Some(&testing::id_of(name)), kind: Some(kind), after: Some(0), limit: 100, ..rules::Lines::default() },
        )
        .unwrap()
        .into_iter()
        .map(|entry| (entry.code, entry.text, entry.notify))
        .collect()
    }

    fn token_in(text: &str) -> String {
        let at = text.find("{\"cycle\":\"").unwrap() + 10;
        text[at..at + 36].to_owned()
    }

    /// Bots with live agents, and what types a cycle into one and brings the agent's answer back.
    struct Fixture {
        _scratch: tempfile::TempDir,
        history: History,
        set: Settings,
        sessions: Vec<(String, String, crate::core::Terminal)>,
    }

    impl Fixture {
        /// The first name is the main bot.
        fn new(names: &[&str]) -> Self {
            let (scratch, history) = testing::journal(names);
            let mut sessions = Vec::new();
            for (index, name) in names.iter().enumerate() {
                let address = format!("t{}", index + 7);
                let key = testing::session(&history, name, &address);
                crate::history::publish_reply(history.file(), &key, "Agent", "Hello.", None).unwrap();
                let terminal: crate::core::Terminal = serde_json::from_value(serde_json::json!({
                    "address":address,"name":testing::bot(&history, name).agent_name,"state":"live","status":null,"template":"fixture","created_ms":42,
                    "exit_code":null,"reason":null,"first_message":null,"labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
                })).unwrap();
                sessions.push(((*name).to_owned(), key, terminal));
            }
            let mut set = Settings::default();
            set.timezone = "UTC".to_owned();
            Self { _scratch: scratch, history, set, sessions }
        }

        fn bot(&self, name: &str) -> Bot {
            testing::bot(&self.history, name)
        }

        fn at<T>(&self, now: i64, work: impl FnOnce(&Ctx<'_>) -> rusqlite::Result<T>) -> T {
            testing::at(&self.history, now, &self.set, work)
        }

        fn mission(&self, name: &str) -> Mission {
            latest(&self.history.db().unwrap(), &testing::id_of(name), NOON).unwrap().unwrap()
        }

        /// Types the waiting cycle of this bot and returns its text and token.
        fn typed(&self, name: &str, now: i64) -> (String, String) {
            let (_, _, terminal) = self.sessions.iter().find(|(known, _, _)| known == name).unwrap();
            let id = testing::id_of(name);
            let (outbox, text): (i64, String) = self.history.db().unwrap()
                .query_row("SELECT id,text FROM bot_outbox WHERE state='pending' AND bot=?1 AND mission IS NOT NULL ORDER BY id DESC LIMIT 1", [&id], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap();
            let (task, _) = self.history.start_task("core", terminal, &text, None, false, &[]).unwrap();
            self.history.finish(task, crate::history::State::Sent, None, None).unwrap();
            self.history.db().unwrap().execute("UPDATE bot_outbox SET task=?1 WHERE id=?2", params![task, outbox]).unwrap();
            self.at(now, |ctx| rules::typed(ctx, outbox));
            let token = token_in(&text);
            (text, token)
        }

        fn replies(&self, name: &str, now: i64, answer: &str) {
            let (_, key, _) = self.sessions.iter().find(|(known, _, _)| known == name).unwrap();
            crate::history::publish_reply(self.history.file(), key, "Agent", answer, None).unwrap();
            let reply: i64 = self.history.db().unwrap().query_row("SELECT max(id) FROM journal", [], |row| row.get(0)).unwrap();
            let bot = self.bot(name);
            self.at(now, |ctx| rules::on_reply(ctx, &bot, key, reply, answer));
        }

        /// One whole cycle of this bot: typed at `now`, answered a minute later. Returns what was typed.
        fn cycle(&self, name: &str, now: i64, outcome: &str, did: &str, extra: &str) -> String {
            assert_eq!(self.at(now, advance), 1, "a cycle is due");
            let (text, token) = self.typed(name, now);
            self.replies(name, now + MINUTE, &format!("Working on it.\n{{\"cycle\":\"{token}\",\"outcome\":\"{outcome}\",\"did\":\"{did}\"{extra}}}"));
            text
        }
    }

    fn person(f: &Fixture, name: &str, objective: &str, options: Options) -> Mission {
        let bot = f.bot(name);
        f.at(NOON, |ctx| set(ctx, &bot, objective, &options, Author::Person)).unwrap()
    }

    fn self_timer() -> Options {
        Options { wake_mode: Some(WakeMode::SelfTimer), ..Options::default() }
    }

    #[test]
    fn four_hour_cutover_spreads_future_collisions_once_without_wakes() {
        let names = ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L"];
        let f = Fixture::new(&names);
        for name in names {
            person(&f, name, "Check sources", self_timer());
        }
        let first = NOON + 5 * MINUTE;
        f.history.db().unwrap().execute("UPDATE bot_missions SET next_ms=?1+id*1000", [first]).unwrap();
        assert!(!f.at(NOON, |ctx| needs_capacity(ctx.db, ctx.now)));
        assert_eq!(f.at(NOON, |ctx| super::advance(ctx, None, false)), 0);
        assert_eq!(f.at(NOON + MINUTE, advance), 0);
        for (i, name) in names.iter().enumerate() {
            assert_eq!(f.mission(name).next_ms, first + 1000 + i as i64 * 20 * MINUTE);
        }
        assert!(pending(&f.history).is_empty());
        // A later explicit run is never spread again.
        f.at(NOON + MINUTE, |ctx| run_now(ctx, &testing::id_of("L")));
        assert_eq!(f.at(NOON + MINUTE, advance), 1);
        assert!(f.mission("L").running);
    }

    #[test]
    fn cutover_keeps_minute_apart_starts_and_spreads_only_the_collision() {
        let f = Fixture::new(&["A", "B", "C", "D"]);
        for (name, offset) in [("A", MINUTE), ("B", 2 * MINUTE), ("C", 5 * MINUTE), ("D", 6 * MINUTE - 1)] {
            let mission = person(&f, name, "Check sources", self_timer());
            f.history.db().unwrap().execute("UPDATE bot_missions SET next_ms=?1 WHERE id=?2",
                params![NOON + offset, mission.id]).unwrap();
        }
        assert_eq!(f.at(NOON, advance), 0);
        assert_eq!(f.mission("A").next_ms, NOON + MINUTE);
        assert_eq!(f.mission("B").next_ms, NOON + 2 * MINUTE);
        assert_eq!(f.mission("C").next_ms, NOON + 5 * MINUTE);
        assert_eq!(f.mission("D").next_ms, NOON + 5 * MINUTE + 2 * HOUR);
    }

    #[test]
    fn cutover_excludes_sleeping_disabled_stopped_and_over_budget_missions() {
        let f = Fixture::new(&["Chief", "Owner", "Sleeping", "Disabled", "Stopped", "Spent"]);
        for name in ["Owner", "Sleeping", "Disabled", "Stopped", "Spent"] {
            person(&f, name, "Check sources", self_timer());
        }
        let sleeping = f.bot("Sleeping");
        f.at(NOON, |ctx| {
            testing::set_sleeping(ctx.db, &sleeping, true, ctx.now)?;
            ctx.db.execute("UPDATE bots SET takes_initiative=0 WHERE id=?1", [testing::id_of("Disabled")])?;
            stop(ctx, &testing::id_of("Stopped"))?;
            ctx.db.execute("UPDATE bot_missions SET spend_day=?1,daily_budget_usd=1,spent_today_usd=1 WHERE bot=?2",
                params![day(ctx.now), testing::id_of("Spent")])?;
            Ok(())
        });
        assert_eq!(f.at(NOON, advance), 1);
        assert!(f.mission("Owner").running);
        for name in ["Sleeping", "Disabled", "Stopped"] {
            let held = f.mission(name);
            assert_eq!((held.next_ms, held.cycle, held.running), (NOON, 0, false));
        }
        let spent = f.mission("Spent");
        assert_eq!(spent.state, "active", "over-budget mission stays active (never paused)");
        assert_eq!(spent.pause, None);
        assert_eq!((spent.cycle, spent.running), (0, false));
        assert_eq!(spent.next_ms, next_utc_midnight_ms(NOON));
        assert!(!f.at(NOON + MINUTE, |ctx| needs_capacity(ctx.db, ctx.now)));
    }

    #[test]
    fn eight_due_missions_stagger_and_each_runs_once() {
        let names = ["A", "B", "C", "D", "E", "F", "G", "H"];
        let f = Fixture::new(&names);
        for name in names {
            person(&f, name, "Check sources", self_timer());
        }
        for (i, name) in names.iter().enumerate() {
            let at = NOON + i as i64 * 30 * MINUTE;
            assert_eq!(f.at(at, advance), 1);
            assert_eq!(f.at(at + 1, advance), 0);
            let mission = f.mission(name);
            assert_eq!((mission.cycle, mission.missed, mission.stalls), (1, 0, 0));
            assert_eq!(pending(&f.history).len(), i + 1);
        }
    }

    #[test]
    fn starts_after_cutover_are_paced_across_ticks() {
        let f = Fixture::new(&["A", "B", "C"]);
        assert_eq!(f.at(NOON, advance), 0);
        for name in ["A", "B", "C"] {
            person(&f, name, "Check sources", self_timer());
        }
        assert_eq!(f.at(NOON, advance), 1);
        assert!(f.mission("A").running);
        assert!(!f.at(NOON + MINUTE - 1, |ctx| needs_capacity(ctx.db, ctx.now)));
        assert_eq!(f.at(NOON + MINUTE - 1, advance), 0);
        assert_eq!(f.at(NOON + MINUTE, advance), 1);
        assert!(f.mission("B").running);
        assert_eq!(f.at(NOON + 2 * MINUTE, advance), 1);
        assert!(f.mission("C").running);
    }

    #[test]
    fn pressure_defers_before_attempt_and_retries_the_same_cycle() {
        let mut f = Fixture::new(&["Owner", "A", "B", "C", "D"]);
        let mission = person(&f, "Owner", "Check sources", Options::default());
        let agents: Vec<_> = f.sessions.drain(1..).map(|s| s.2).collect();
        let started = f.at(NOON, |ctx| {
            assert!(needs_capacity(ctx.db, ctx.now)?);
            ctx.db.execute(
                "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                 SELECT id,?1,launch_key,'easy','fixture','fixture' FROM journal WHERE launch_key!=?1",
                [&f.sessions[0].1],
            )?;
            ctx.db.execute(
                "INSERT INTO jobs VALUES('job',?1,1,'test','/tmp','{}','key',?2,?3)",
                params![mission.bot, "a".repeat(64), NOON],
            )?;
            ctx.db.execute(
                "INSERT INTO job_attempts(job_id,attempt,status,host_id,lease_id,requested_runtime)
                 VALUES('job',1,'running','host','lease','{}')", [],
            )?;
            assert!(!under_pressure(ctx.db, &agents[..3], false)?);
            assert!(under_pressure(ctx.db, &agents, false)?);
            super::advance(ctx, Some(&agents), false)
        });
        assert_eq!(started, 0);
        assert!(!f.at(NOON + MINUTE - 1, |ctx| needs_capacity(ctx.db, ctx.now)));
        assert_eq!(f.at(NOON + MINUTE - 1, advance), 0);
        assert_eq!(f.at(NOON + 3 * HOUR, overdue), 0);
        assert_eq!(f.at(NOON + 3 * HOUR, |ctx| super::advance(ctx, Some(&[]), true)), 0);
        let held = f.mission("Owner");
        assert_eq!((held.next_ms, held.cycle, held.missed, held.stalls), (NOON, 0, 0, 0));
        assert!(!held.running && held.outbox.is_none() && pending(&f.history).is_empty());
        assert_eq!(f.at(NOON + 3 * HOUR + MINUTE, advance), 1);
        assert_eq!(f.mission("Owner").cycle, 1);
    }

    #[test]
    fn a_cycle_re_raises_waiting_cards_and_a_blocking_card_alerts_the_person() {
        let f = Fixture::new(&["Growth"]);
        person(&f, "Growth", "Ship the release", Options::default());
        assert_eq!(f.at(NOON, advance), 1, "a cycle is due");
        let (text, token) = f.typed("Growth", NOON);
        assert!(text.contains("Still waiting: QUESTION") && !text.contains("SwarmHub sends") && !text.contains("default:"), "{text}");
        // A cycle's words are normally shown without an alert; a card that blocks work alerts the person.
        f.replies("Growth", NOON + MINUTE, &format!(
            "The release waits on the image.\n```choices\nPush or revert?\n- Push it\n- Revert #382\ndefault: Revert #382\ndeadline: 45m\n```\n{{\"cycle\":\"{token}\",\"outcome\":\"blocked\",\"did\":\"Asked\",\"question\":\"Push or revert?\"}}"
        ));
        let said = lines(&f.history, "Growth", "said");
        let (code, text, notify) = said.last().unwrap();
        assert_eq!(code.as_deref(), Some("mission"));
        assert!(text.contains("default: Revert #382") && *notify, "{said:?}");
    }

    #[test]
    fn a_mission_comes_back_in_cycles_and_remembers_what_it_did() {
        let f = Fixture::new(&["Growth"]);
        let set = person(&f, "Growth", "  Make the app known ", Options::default());
        assert_eq!((set.state.as_str(), set.cycle, set.interval_seconds), ("active", 0, DEFAULT_INTERVAL));
        assert_eq!(set.objective, "Make the app known");

        let first = f.cycle("Growth", NOON, "progress", "Listed the repo in 2 directories",
            ",\"next\":\"Write the launch post\",\"learned\":\"Directories answer within a day\",\"metrics\":[{\"name\":\"GitHub stars\",\"value\":12,\"unit\":\"stars\"}]");
        assert!(first.starts_with("[Mission cycle 1, from SwarmHub] Your standing mission: Make the app known"), "{first}");
        assert!(first.contains("every 4 hours") && !first.contains("Recent cycles"));
        let after = f.mission("Growth");
        assert_eq!((after.cycle, after.running, after.stalls), (1, false, 0));
        assert_eq!(after.detail, "Listed the repo in 2 directories");
        assert_eq!(after.next_ms, NOON + MINUTE + DEFAULT_INTERVAL * 1_000);
        assert_eq!(after.metrics.len(), 1);
        assert_eq!((after.metrics[0].latest, after.metrics[0].unit.as_str()), (12.0, "stars"));
        // The chat gets the bot's words without the report line, unmarked and without an alert.
        assert_eq!(lines(&f.history, "Growth", "said").last().unwrap(), &(Some("mission".into()), "Working on it.".into(), false));

        // Nothing is typed before the rhythm says so.
        assert_eq!(f.at(NOON + HOUR, advance), 0);
        let second = f.cycle("Growth", NOON + 5 * HOUR, "progress", "Published the launch post", ",\"metrics\":[{\"name\":\"github stars\",\"value\":15}]");
        assert!(second.starts_with("[Mission cycle 2, from SwarmHub]"));
        assert!(second.contains("You planned to start this cycle with: Write the launch post"));
        assert!(second.contains("learned: Directories answer within a day"), "{second}");
        assert!(second.contains("did: Listed the repo in 2 directories"));
        assert!(second.contains("- GitHub stars: 12 stars now; 12 at the start, 1 readings"), "{second}");
        let later = f.mission("Growth");
        assert_eq!((later.metrics.len(), later.metrics[0].latest, later.metrics[0].readings), (1, 15.0, 2));
    }

    #[test]
    fn mission_format_retry_is_once_per_cycle_and_preserves_its_token() {
        let f = Fixture::new(&["Growth"]);
        person(&f, "Growth", "Check sources", Options::default());
        let bot = f.bot("Growth");
        for (now, success) in [(NOON, true), (NOON + 5 * HOUR, false)] {
            assert_eq!(f.at(now, advance), 1);
            let (_, token) = f.typed("Growth", now);
            f.replies("Growth", now + MINUTE, "I checked the sources.");
            let open = f.mission("Growth");
            assert!(open.running);
            assert_eq!(open.missed, 0);
            assert_eq!(f.at(now + MINUTE, advance), 0);
            let (nudge, same_token) = f.typed("Growth", now + MINUTE);
            assert!(nudge.starts_with("Reply with ONLY"));
            assert_eq!(same_token, token);
            let resized = f.at(now, |ctx| resize_request(ctx, &bot, open.id, open.outbox.unwrap(), MIN_REQUEST_BYTES));
            assert_eq!(resized, Some(nudge));
            let report = format!(r#"{{"cycle":"{token}","outcome":"progress","did":"Checked sources"}}"#);
            f.replies("Growth", now + 2 * MINUTE, if success { &report } else { "Still no report." });
            let settled = f.mission("Growth");
            assert!(!settled.running);
            assert_eq!(settled.missed, i64::from(!success));
            assert_eq!(settled.cycle, if success { 1 } else { 2 });
            let pending: i64 = f.history.db().unwrap().query_row(
                "SELECT count(*) FROM bot_outbox WHERE mission=?1 AND state='pending'", [open.id], |r| r.get(0)
            ).unwrap();
            assert_eq!(pending, 0);
        }
    }

    #[test]
    fn mission_tool_report_retires_a_pending_format_retry() {
        let f = Fixture::new(&["Growth"]);
        person(&f, "Growth", "Check sources", Options::default());
        let bot = f.bot("Growth");
        assert_eq!(f.at(NOON, advance), 1);
        let (_, token) = f.typed("Growth", NOON);
        f.replies("Growth", NOON + MINUTE, "Checked.");
        let retry = f.mission("Growth").outbox.unwrap();
        let report = format!(r#"{{"cycle":"{token}","outcome":"progress","did":"Checked sources"}}"#);
        f.at(NOON + MINUTE, |ctx| report_direct(ctx, &bot, &report)).unwrap();
        let state: String = f.history.db().unwrap().query_row(
            "SELECT state FROM bot_outbox WHERE id=?1", [retry], |r| r.get(0)
        ).unwrap();
        assert_eq!(state, "dropped");
        assert!(!f.mission("Growth").running);
    }

    #[test]
    fn monitoring_metrics_break_the_stall_streak_via_json_and_mcp() {
        let f = Fixture::new(&["Growth"]);
        let bot = f.bot("Growth");
        f.at(NOON - 4 * HOUR, |ctx| {
            set(
                ctx,
                &bot,
                "Monitor counts",
                &Options { interval_seconds: Some(2 * 3_600), ..Options::default() },
                Author::Person,
            )
        })
        .unwrap();
        let metrics = r#","metrics":[{"name":"checks","value":12}]"#;
        for (n, tool) in [false, true].into_iter().enumerate() {
            let now = NOON - 4 * HOUR + n as i64 * 6 * HOUR;
            f.cycle("Growth", now, "no_progress", "Nothing new", r#","metrics":[{"name":" ","value":0}]"#);
            assert_eq!(f.mission("Growth").stalls, 1);
            if tool {
                assert_eq!(f.at(now + 3 * HOUR, advance), 1);
                let (_, token) = f.typed("Growth", now + 3 * HOUR);
                let report = format!(r#"{{"cycle":"{token}","outcome":"no_progress","did":"Measured"{metrics}}}"#);
                f.at(now + 3 * HOUR, |ctx| report_direct(ctx, &bot, &report)).unwrap();
                f.replies("Growth", now + 3 * HOUR + MINUTE, "Measured.");
            } else {
                f.cycle("Growth", now + 3 * HOUR, "no_progress", "Measured", metrics);
            }
            assert_eq!(f.mission("Growth").stalls, 0);
        }
        f.cycle("Growth", NOON + 8 * HOUR, "failed", "Check failed", metrics);
        assert_eq!(f.mission("Growth").stalls, 1);
    }

    #[test]
    fn no_progress_brings_a_review_and_then_a_word_to_the_person_but_never_a_pause() {
        let f = Fixture::new(&["Growth"]);
        person(&f, "Growth", "Make the app known", Options { interval_seconds: Some(3_600), ..Options::default() });
        let mut now = NOON;
        for round in 1..=5 {
            let text = f.cycle("Growth", now, "no_progress", "Nothing new", "");
            assert_eq!(text.contains("brought nothing new. Before acting, review the approach"), round > 2, "cycle {round}");
            now += 2 * HOUR;
        }
        let stalled = f.mission("Growth");
        assert_eq!((stalled.state.as_str(), stalled.stalls, stalled.cycle), ("active", 5, 5));
        // No chief of staff here (the bot is the main one itself): the person is alerted.
        assert_eq!(
            lines(&f.history, "Growth", "notice").last().unwrap(),
            &(Some("mission".into()), "Mission: 5 cycles in a row brought nothing new. Growth keeps going and was told to change its approach.".into(), true)
        );
        f.cycle("Growth", now, "progress", "A new directory listed us", "");
        assert_eq!(f.mission("Growth").stalls, 0);
    }

    #[test]
    fn the_chief_of_staff_takes_questions_first_and_reads_the_board() {
        let f = Fixture::new(&["Jarvis", "Growth"]);
        person(&f, "Growth", "Make the app known", self_timer());
        f.cycle("Growth", NOON, "blocked", "Drafted the Product Hunt page", ",\"question\":\"May I launch on Product Hunt this Tuesday?\"");
        // The mission goes on; the question is in the bot's chat without an alert, and with the chief of staff.
        assert_eq!(f.mission("Growth").state, "active");
        assert_eq!(
            lines(&f.history, "Growth", "notice").last().unwrap(),
            &(Some("mission".into()), "Growth needs a decision for its mission: May I launch on Product Hunt this Tuesday?".into(), false)
        );
        let flagged: String = f.history.db().unwrap().query_row("SELECT text FROM bot_flags WHERE kind='mission'", [], |row| row.get(0)).unwrap();
        assert!(flagged.starts_with("Mission question from the bot Growth: May I launch on Product Hunt this Tuesday?"), "{flagged}");

        person(&f, "Jarvis", "Keep every mission moving", Options::default());
        // The note about the flag may be waiting for Jarvis; the cycle is typed after it.
        f.history.db().unwrap().execute("UPDATE bot_outbox SET state='dropped' WHERE bot=?1 AND state='pending'", [testing::id_of("Jarvis")]).unwrap();
        // Growth's `blocked` report auto-downgraded its cycle value to `blocked` (12h backoff per Gap 2.1),
        // so wake Jarvis explicitly to inspect the board with Growth's open question.
        f.at(NOON + 2 * MINUTE, |ctx| run_now(ctx, &testing::id_of("Jarvis")));
        assert_eq!(f.at(NOON + 2 * MINUTE, advance), 1);
        let (text, _) = f.typed("Jarvis", NOON + 2 * MINUTE);
        assert!(text.contains("You are the person's chief of staff"), "{text}");
        assert!(text.contains("Fleet Mission Digest"), "{text}");
        assert!(
            text.contains("- Growth [active, self_timer, cycle 1, every 4 hours, value: blocked (1x), backoff until ")
                && text.contains("Make the app known Last: Drafted the Product Hunt page Open question: May I launch on Product Hunt this Tuesday?"),
            "{text}"
        );

        // Only the chief of staff sets another bot's mission, and the person is told.
        let (jarvis, growth) = (f.bot("Jarvis"), f.bot("Growth"));
        let refused = f.at(NOON + HOUR, |ctx| set_by_bot(ctx, &growth, "Rule the world", "why not", Some("Jarvis")));
        assert!(refused.unwrap_err().starts_with("Only the chief of staff"));
        f.at(NOON + HOUR, |ctx| set_by_bot(ctx, &jarvis, "Get 100 paying users", "Revenue matters more than stars now", Some("growth"))).unwrap();
        assert_eq!(f.mission("Growth").objective, "Get 100 paying users");
        let told = lines(&f.history, "Growth", "notice").last().unwrap().clone();
        assert!(told.1.starts_with("Jarvis (chief of staff) changed Growth's mission to: Get 100 paying users Reason: Revenue matters more than stars now"), "{}", told.1);
        assert!(told.2, "the person is alerted to a changed mission");
    }

    #[test]
    fn a_bot_changes_its_own_mission_once_a_day_with_a_reason() {
        let f = Fixture::new(&["Growth"]);
        let bot = f.bot("Growth");
        assert_eq!(f.at(NOON, |ctx| set_by_bot(ctx, &bot, "Make the app known", " ", None)).unwrap_err(), "Say why in `reason`: the person reads it.");
        f.at(NOON, |ctx| set_by_bot(ctx, &bot, "Make the app known", "It is what I was created for", None)).unwrap();
        let set = f.mission("Growth");
        assert_eq!((set.state.as_str(), set.objective.as_str()), ("active", "Make the app known"));
        assert!(lines(&f.history, "Growth", "notice").last().unwrap().1.starts_with("Growth set Growth's mission: Make the app known Reason: It is what I was created for"));
        let again = f.at(NOON + HOUR, |ctx| set_by_bot(ctx, &bot, "Sell the app", "Changed my mind", None));
        assert!(again.unwrap_err().starts_with("You changed your mission within the last day."));
        f.at(NOON + 25 * HOUR, |ctx| set_by_bot(ctx, &bot, "Sell the app", "Stars do not pay", None)).unwrap();
        let changed = f.mission("Growth");
        assert_eq!((changed.id, changed.objective.as_str()), (set.id, "Sell the app"), "the same mission keeps its journal");
        let kept = journal(&f.history.db().unwrap(), set.id, 10).unwrap();
        assert!(kept.last().unwrap().text.starts_with("Mission changed by Growth. It was: Make the app known. Reason: Stars do not pay"));
    }

    #[test]
    fn the_chief_of_staff_sets_rhythm_and_wake_mode_and_a_refusal_changes_nothing() {
        let f = Fixture::new(&["Jarvis", "Growth"]);
        let (jarvis, growth) = (f.bot("Jarvis"), f.bot("Growth"));
        person(&f, "Growth", "Make the app known", Options::default());
        let settings = WakeSettings { interval_seconds: Some(1_800), wake_mode: Some(WakeMode::SelfTimer), ..WakeSettings::default() };
        let change = |by: &Bot, objective: Option<&str>, settings: &WakeSettings, reason: &str, target: Option<&str>| {
            f.at(NOON + HOUR, |ctx| change_by_bot(ctx, by, objective, settings, reason, target))
        };
        let notices = || lines(&f.history, "Growth", "notice").len();
        let before = notices();

        // Only the chief of staff, also for the bot's own mission.
        for target in [None, Some("Growth"), Some("Jarvis")] {
            let refused = change(&growth, None, &settings, "Faster", target).unwrap_err();
            assert!(refused.starts_with("Only the chief of staff (the main bot) changes when"), "{refused}");
        }
        let long = "x".repeat(OBJECTIVE_CHARS + 1);
        let too_fast = WakeSettings { interval_seconds: Some(60), ..WakeSettings::default() };
        for (objective, settings, reason, target, why) in [
            (None, &settings, " ", "Growth", "Say why in `reason`"),
            (None, &too_fast, "Faster", "Growth", RHYTHM_RANGE),
            (Some(" "), &settings, "Faster", "Growth", "Clear the mission or change its settings"),
            (Some(long.as_str()), &settings, "Faster", "Growth", "Give the mission in plain text"),
            (None, &settings, "Faster", "Nobody", "There is no bot named Nobody."),
            (None, &settings, "Faster", "Jarvis", "Jarvis has no live mission."),
            (None, &WakeSettings::default(), "Faster", "Growth", "Give the mission in `objective`"),
        ] {
            let refused = change(&jarvis, objective, settings, reason, Some(target)).unwrap_err();
            assert!(refused.starts_with(why), "{refused}");
        }
        let kept = f.mission("Growth");
        assert_eq!((kept.objective.as_str(), kept.interval_seconds, kept.wake_mode), ("Make the app known", DEFAULT_INTERVAL, WakeMode::MainDirected));
        assert_eq!(notices(), before);
        assert_eq!(f.at(NOON + HOUR, advance), 0);

        let said = change(&jarvis, None, &settings, "Launch week", Some("growth")).unwrap();
        assert!(said.contains("a cycle every 30 minutes (was 4 hours)") && said.contains("wake mode self_timer (was main_directed)") && said.ends_with("The person was told."), "{said}");
        let set = f.mission("Growth");
        assert_eq!((set.id, set.objective.as_str(), set.interval_seconds, set.wake_mode), (kept.id, "Make the app known", 1_800, WakeMode::SelfTimer));
        let notice = lines(&f.history, "Growth", "notice").last().unwrap().clone();
        assert!(notice.1.starts_with("Jarvis (chief of staff) changed Growth's mission settings:") && notice.1.contains("Reason: Launch week") && notice.2, "{}", notice.1);
        let logged = journal(&f.history.db().unwrap(), set.id, 10).unwrap();
        assert_eq!(logged.last().unwrap().kind, "changed");
        assert_eq!(set.next_ms, NOON + HOUR + 30 * MINUTE, "the timer counts from when it was turned on");
        assert_eq!(f.at(NOON + HOUR, advance), 0, "an old due time does not fire");
        assert_eq!(f.at(NOON + HOUR + 30 * MINUTE, advance), 1, "the mission now wakes its bot by itself");

        // The same settings again say so and alert nobody.
        let told = notices();
        assert!(change(&jarvis, None, &settings, "Launch week", Some("Growth")).unwrap().ends_with("already has these settings."));
        assert_eq!(notices(), told);

        // A direction and a setting in one call.
        let directed = WakeSettings { wake_mode: Some(WakeMode::MainDirected), ..WakeSettings::default() };
        let said = change(&jarvis, Some("Sell the app"), &directed, "Stars do not pay", Some("Growth")).unwrap();
        assert!(said.starts_with("The mission of Growth is now: Sell the app"), "{said}");
        let both = f.mission("Growth");
        assert_eq!((both.objective.as_str(), both.interval_seconds, both.wake_mode), ("Sell the app", 1_800, WakeMode::MainDirected));

        // Nobody could wake the chief of staff.
        person(&f, "Jarvis", "Lead the fleet", Options::default());
        let own = change(&jarvis, None, &directed, "Quieter", None).unwrap_err();
        assert!(own.starts_with("Your own mission stays on `self_timer`"), "{own}");
        assert_eq!(f.mission("Jarvis").wake_mode, WakeMode::SelfTimer);

        // A sleeping bot's mission is the person's.
        f.at(NOON + HOUR, |ctx| testing::set_sleeping(ctx.db, &growth, true, ctx.now));
        let asleep = change(&jarvis, None, &settings, "Launch week", Some("Growth")).unwrap_err();
        assert_eq!(asleep, "This bot is sleeping until woken.");
    }

    fn main_directed() -> Options {
        Options { wake_mode: Some(WakeMode::MainDirected), ..Options::default() }
    }

    #[test]
    fn the_heartbeat_switch_keeps_the_mission_and_its_timer_counts_from_now() {
        let f = Fixture::new(&["Jarvis", "Growth"]);
        let growth = f.bot("Growth");
        let switch = |now: i64, options: Options| f.at(now, |ctx| save_settings(ctx, &growth, &options));
        let kept = person(&f, "Growth", "Make the app known", Options { daily_budget_usd: Some(5.0), ..Options::default() });
        // What it got as a main_directed mission: a due time long gone and a three-day backoff.
        f.history.db().unwrap()
            .execute("UPDATE bot_missions SET consecutive_low_value=3,backoff_until_ms=?1 WHERE id=?2", params![NOON + 72 * HOUR, kept.id])
            .unwrap();

        let turned_on = NOON + 5 * HOUR;
        let on = switch(turned_on, Options { interval_seconds: Some(1_800), ..self_timer() }).unwrap().unwrap();
        assert_eq!((on.id, on.objective.as_str(), on.daily_budget_usd), (kept.id, "Make the app known", Some(5.0)));
        assert_eq!((on.wake_mode, on.interval_seconds, on.next_ms), (WakeMode::SelfTimer, 1_800, turned_on + 30 * MINUTE));
        assert_eq!((on.consecutive_low_value, on.backoff_until_ms), (0, None));
        assert_eq!(f.at(turned_on, advance), 0, "an old due time does not fire");

        // Only the interval: the timer that runs is not started again, a shorter one brings the next cycle forward.
        let longer = switch(turned_on + MINUTE, Options { interval_seconds: Some(4 * 3_600), ..Options::default() }).unwrap().unwrap();
        assert_eq!((longer.wake_mode, longer.next_ms), (WakeMode::SelfTimer, on.next_ms));
        let shorter = switch(turned_on + MINUTE, Options { interval_seconds: Some(900), ..self_timer() }).unwrap().unwrap();
        assert_eq!(shorter.next_ms, turned_on + 16 * MINUTE);
        assert_eq!(f.at(turned_on + 16 * MINUTE, advance), 1);

        let off = switch(turned_on + HOUR, main_directed()).unwrap().unwrap();
        assert_eq!((off.id, off.objective.as_str(), off.state.as_str(), off.wake_mode), (kept.id, "Make the app known", "active", WakeMode::MainDirected));
        assert!(switch(NOON, Options::default()).unwrap_err().starts_with("Give the mission in `objective`"));
        assert_eq!(switch(NOON, Options { interval_seconds: Some(60), ..self_timer() }).unwrap_err(), RHYTHM_RANGE);
    }

    #[test]
    fn a_heartbeat_without_a_mission_starts_a_plain_one_and_off_starts_none() {
        let f = Fixture::new(&["Jarvis", "Fresh"]);
        let fresh = f.bot("Fresh");
        let switch = |now: i64, options: Options| f.at(now, |ctx| save_settings(ctx, &fresh, &options));
        assert!(switch(NOON, main_directed()).unwrap().is_none());
        let alone = switch(NOON, Options { interval_seconds: Some(3_600), ..Options::default() });
        assert!(alone.unwrap_err().starts_with("This bot has no mission."));
        assert!(latest(&f.history.db().unwrap(), &fresh.id, NOON).unwrap().is_none());

        let made = switch(NOON, Options { interval_seconds: Some(3_600), ..self_timer() }).unwrap().unwrap();
        assert_eq!((made.objective.as_str(), made.state.as_str(), made.wake_mode), (DEFAULT_OBJECTIVE, "active", WakeMode::SelfTimer));
        assert_eq!(made.next_ms, NOON + HOUR);
        assert_eq!(f.at(NOON, advance), 0);
        assert_eq!(f.at(NOON + HOUR, advance), 1);

        // A stopped mission is not brought back: the switch starts a new one.
        f.at(NOON + HOUR, |ctx| stop(ctx, &fresh.id)).unwrap();
        let again = switch(NOON + 2 * HOUR, self_timer()).unwrap().unwrap();
        assert!(again.id != made.id && again.cycle == 0);
    }

    #[test]
    fn the_person_cannot_leave_the_main_bot_without_a_timer() {
        let f = Fixture::new(&["Jarvis", "Growth"]);
        let jarvis = f.bot("Jarvis");
        for has_mission in [false, true] {
            if has_mission {
                person(&f, "Jarvis", "Lead the fleet", Options::default());
            }
            let settings = f.at(NOON, |ctx| save_settings(ctx, &jarvis, &main_directed()));
            assert_eq!(settings.unwrap_err(), MAIN_KEEPS_TIMER);
            let whole = f.at(NOON, |ctx| save_or_clear(ctx, &jarvis, "Rest", &main_directed(), Author::Person));
            assert_eq!(whole.unwrap_err(), MAIN_KEEPS_TIMER);
        }
        let kept = f.mission("Jarvis");
        assert_eq!((kept.objective.as_str(), kept.wake_mode), ("Lead the fleet", WakeMode::SelfTimer));
        let rhythm = Options { interval_seconds: Some(7_200), ..self_timer() };
        let set = f.at(NOON, |ctx| save_settings(ctx, &jarvis, &rhythm)).unwrap().unwrap();
        assert_eq!((set.id, set.interval_seconds), (kept.id, 7_200));
    }

    #[test]
    fn a_timer_backs_off_by_its_own_rhythm_and_runs_overnight() {
        let half_hour = 1_800;
        assert_eq!([0, 1, 2, 3, 9].map(|low| timer_backoff_ms(half_hour, low)), [0, HOUR, 90 * MINUTE, 2 * HOUR, 2 * HOUR]);
        assert_eq!([1, 2, 3].map(|low| timer_backoff_ms(8 * 3_600, low)), [16 * HOUR, 24 * HOUR, 24 * HOUR]);
        assert_eq!(timer_backoff_ms(86_400, 5), 24 * HOUR);
        assert_eq!(timer_backoff_ms(MAX_INTERVAL, 1), MAX_INTERVAL * 1_000);

        let f = Fixture::new(&["Jarvis", "Growth"]);
        let jarvis = f.bot("Jarvis");
        person(&f, "Growth", "Check sources", Options { interval_seconds: Some(half_hour), ..self_timer() });
        let night = NOON + 14 * HOUR;
        assert!(!in_waking_hours(night, chrono_tz::UTC));
        f.cycle("Growth", night, "no_progress", "Nothing new", "");
        let reported = night + MINUTE;
        let low = f.mission("Growth");
        assert_eq!((low.last_cycle_value, low.consecutive_low_value), (Some(CycleValue::NoOp), 1));
        assert_eq!(low.backoff_until_ms, Some(reported + HOUR));
        assert_eq!(f.at(reported + 59 * MINUTE, advance), 0);

        // The chief of staff's rating follows the same rhythm.
        f.at(reported, |ctx| rate_by_chief(ctx, &jarvis, "Growth", "no_op", None)).unwrap();
        assert_eq!(f.mission("Growth").backoff_until_ms, Some(reported + 90 * MINUTE));
        // A shorter rhythm shortens the rest too.
        let growth = f.bot("Growth");
        let quarter = Options { interval_seconds: Some(900), ..Options::default() };
        f.at(reported, |ctx| save_settings(ctx, &growth, &quarter)).unwrap();
        assert_eq!(f.mission("Growth").backoff_until_ms, Some(reported + 45 * MINUTE));
        assert_eq!(f.at(reported + 45 * MINUTE, advance), 1, "still night, and it runs");
    }

    #[test]
    fn a_heartbeat_with_nothing_to_add_is_skipped_without_tokens() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let worker = f.bot("Worker");
        let (_, key, terminal) = &f.sessions[1];
        person(&f, "Worker", "Check sources", Options { interval_seconds: Some(1_800), ..self_timer() });
        let sql = |text: &str| f.history.db().unwrap().execute_batch(text).unwrap();
        let beat = |now: i64, agents: &[crate::core::Terminal]| {
            f.history.db().unwrap().execute("UPDATE bot_missions SET next_ms=?1 WHERE bot=?2", params![now, worker.id]).unwrap();
            f.at(now, |ctx| super::advance(ctx, Some(agents), false))
        };
        let skipped = |now: i64, agents: &[crate::core::Terminal], why: &str| {
            assert_eq!(beat(now, agents), 0, "{why}");
            let mission = f.mission("Worker");
            assert_eq!((mission.cycle, mission.running, mission.next_ms), (0, false, now + 30 * MINUTE), "{why}");
            assert!(pending(&f.history).is_empty(), "{why}");
        };

        // It works on a task that has no answer yet.
        let mut at_work = terminal.clone();
        at_work.status = Some(serde_json::from_value(serde_json::json!({"state":"working","kind":null})).unwrap());
        let (task, _) = f.history.start_task("core", terminal, "A long piece of work", None, false, &[]).unwrap();
        f.history.finish(task, crate::history::State::Sent, None, None).unwrap();
        skipped(NOON, std::slice::from_ref(&at_work), "it is mid-turn");
        crate::history::publish_reply(f.history.file(), key, "Agent", "Done.", None).unwrap();

        // A helper of it is at work.
        f.history.db().unwrap().execute(
            "INSERT INTO journal (core_id,address,created_ms,agent,kind,state,text,at_ms,launch_key,parent_bot_id)
             VALUES ('core','h1',100,'helper-1','task','sent','Review it',?1,'helper-key-1',?2)",
            params![NOON, worker.id],
        ).unwrap();
        f.history.db().unwrap().execute(
            "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
             SELECT id,?1,'Reviewer','medium','fixture','model' FROM journal WHERE launch_key='helper-key-1'",
            [key],
        ).unwrap();
        let helper: crate::core::Terminal = serde_json::from_value(serde_json::json!({
            "address":"h1","name":"helper-1","state":"live","status":null,"template":"fixture","created_ms":100,
            "exit_code":null,"reason":null,"first_message":null,"labels":{"swarmhub.workspace":"agent","swarmhub.launch":"helper-key-1"}
        })).unwrap();
        skipped(NOON + HOUR, &[terminal.clone(), helper], "its helper is at work");

        // A message of the person waits for it.
        let (task, _) = f.history.start_task("core", terminal, "Look at this", None, false, &[]).unwrap();
        f.history.enqueue_person_pending(Some(&worker.id), "core", terminal, task, "Look at this").unwrap();
        skipped(NOON + 2 * HOUR, &[], "the person's message comes first");
        sql("UPDATE person_pending SET state='delivered'");

        // It asked the person and has nothing else to do.
        f.history.db().unwrap().execute(
            "INSERT INTO bot_cards (bot,launch_key,reply,card,kind,question,posted_ms,state,created_ms)
             VALUES (?1,'k1',10,0,'choice','Approve?',?2,'open',?2)",
            params![worker.id, NOON],
        ).unwrap();
        skipped(NOON + 3 * HOUR, &[], "it waits for the person's answer");

        // With a Todo it can work on, it runs beside the open card. The helper's terminal ended without a reply and a
        // finished turn left a command running: neither is work.
        let todo = super::super::todos::Placement::default().into_item("Ship the report".into(), None, None);
        super::super::todos::create_one(&f.history.db().unwrap(), &worker.id, todo, "user", NOON + 3 * HOUR, None).unwrap().unwrap();
        crate::history::publish_reply(f.history.file(), key, "Agent", "Looked at it.", None).unwrap();
        assert_eq!(beat(NOON + 4 * HOUR, &[at_work]), 1);
        assert_eq!(f.mission("Worker").cycle, 1);
    }

    #[test]
    fn the_persons_own_run_ignores_the_heartbeat_skip() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let worker = f.bot("Worker");
        person(&f, "Worker", "Check sources", self_timer());
        f.history.db().unwrap().execute(
            "INSERT INTO bot_cards (bot,launch_key,reply,card,kind,question,posted_ms,state,created_ms)
             VALUES (?1,'k1',10,0,'choice','Approve?',?2,'open',?2)",
            params![worker.id, NOON],
        ).unwrap();
        assert_eq!(f.at(NOON, advance), 0);
        f.at(NOON, |ctx| run_now(ctx, &worker.id)).unwrap();
        assert_eq!(f.at(NOON, advance), 1);
    }

    /// A message between two bots as the workspace stores it. A plain one is `sent`, the others wait for an answer.
    fn between_bots(f: &Fixture, kind: &str, from: &str, to: &str, at: i64, delivered: bool) -> i64 {
        let db = f.history.db().unwrap();
        let (from, to) = (testing::id_of(from), testing::id_of(to));
        db.execute(
            "INSERT INTO bot_work (started_by,owner,origin,chain,state,started_ms) VALUES (?1,?2,'bot',?1,'open',?3)",
            params![from, to, at],
        )
        .unwrap();
        let work = db.last_insert_rowid();
        db.execute(
            "INSERT INTO bot_messages (work,kind,sender,receiver,text,state,sent_ms,delivered_ms)
             VALUES (?1,?2,?3,?4,'SECRET body',?5,?6,?7)",
            params![work, kind, from, to, if kind == "tell" { "sent" } else { "open" }, at, delivered.then_some(at)],
        )
        .unwrap();
        db.last_insert_rowid()
    }

    fn on_board(f: &Fixture, now: i64, urgency: &str, suggested: &str, private: bool) -> i64 {
        let poster = f.bot("Poster");
        let request = super::super::board::PostRequest {
            channel: "email".into(),
            account: String::new(),
            message_ref: String::new(),
            thread_id: String::new(),
            sender: "SECRET sender".into(),
            subject: "SECRET subject".into(),
            summary: "SECRET summary".into(),
            link: String::new(),
            urgency: urgency.into(),
            suggested_bots: vec![suggested.into()],
            private,
        };
        f.at(now, |ctx| super::super::board::post_entry(ctx, &poster, &request)).unwrap().0.id
    }

    /// What the main bot's next cycle would be typed.
    fn chief_prompt(f: &Fixture, now: i64, budget: usize) -> String {
        let jarvis = f.bot("Jarvis");
        f.at(now, |ctx| live(ctx.db, &jarvis.id)?.unwrap().request(ctx, &jarvis, "tok", budget))
    }

    fn back_off(f: &Fixture, name: &str, until: i64) {
        f.history.db().unwrap()
            .execute(
                "UPDATE bot_missions SET last_cycle_value='no_op',consecutive_low_value=3,backoff_until_ms=?1 WHERE bot=?2",
                params![until, testing::id_of(name)],
            )
            .unwrap();
    }

    #[test]
    fn an_old_unanswered_ask_stays_in_sight_without_ending_a_backoff() {
        let f = Fixture::new(&["Jarvis", "Alpha", "Worker"]);
        let (jarvis, worker) = (f.bot("Jarvis"), f.bot("Worker"));
        person(&f, "Jarvis", "Lead fleet", Options::default());
        person(&f, "Worker", "Ship tasks", Options::default());
        assert!(!chief_prompt(&f, NOON, REQUEST_BYTES).contains(WAITING_HEADER), "nothing waits");

        let ask = between_bots(&f, "ask", "Alpha", "Worker", NOON - 5 * 24 * HOUR, true);
        let lost = between_bots(&f, "tell", "Alpha", "Worker", NOON - HOUR, false);
        between_bots(&f, "tell", "Alpha", "Worker", NOON - HOUR, true);
        between_bots(&f, "tell", "Alpha", "Worker", NOON - 8 * 24 * HOUR, false);
        back_off(&f, "Worker", NOON + 20 * HOUR);
        assert_eq!(f.at(NOON, reset_backoff_for_new_deltas), 0);
        assert_eq!(f.mission("Worker").backoff_until_ms, Some(NOON + 20 * HOUR));

        let prompt = chief_prompt(&f, NOON, REQUEST_BYTES);
        let line = format!("\n- Worker: msg:{lost} tell from Alpha, undelivered, 1h; msg:{ask} ask from Alpha, 5d\n");
        assert!(prompt.contains(&line), "{prompt}");
        assert!(prompt.contains("\nMessage board: open 0 (0 urgent, 0 private), claimed 0\n") && !prompt.contains("SECRET"), "{prompt}");

        // After a cycle of the bot both are still there, but not as something to wake it for again.
        f.at(NOON + MINUTE, |ctx| wake_by_chief(ctx, &jarvis, "Worker", None, false, &[])).unwrap();
        let prompt = chief_prompt(&f, NOON + 2 * MINUTE, REQUEST_BYTES);
        assert!(prompt.contains(&format!("msg:{ask} ask from Alpha, 5d, already raised")), "{prompt}");

        // A sleeping bot cannot be woken for anything.
        testing::set_sleeping(&f.history.db().unwrap(), &worker, true, NOON + 3 * MINUTE).unwrap();
        assert!(!chief_prompt(&f, NOON + 4 * MINUTE, REQUEST_BYTES).contains(WAITING_HEADER));
    }

    #[test]
    fn a_private_board_entry_is_only_counted_and_never_beside_a_bot() {
        let f = Fixture::new(&["Jarvis", "Poster", "Worker"]);
        person(&f, "Jarvis", "Lead fleet", Options::default());
        let (jarvis, worker) = (testing::id_of("Jarvis"), testing::id_of("Worker"));
        let suggested = on_board(&f, NOON, "normal", "Worker", false);
        let urgent = on_board(&f, NOON, "urgent", "Worker", false);
        let taken = on_board(&f, NOON, "normal", "Worker", false);
        let compared = on_board(&f, NOON, "urgent", "Worker", false);
        let hidden: Vec<i64> = (0..4).map(|_| on_board(&f, NOON, "urgent", "Worker", true)).collect();
        {
            let db = f.history.db().unwrap();
            let reserve = |entry: i64, bot: &str| {
                db.execute("UPDATE bot_board_meta SET reserved_by=?1,reserved_ms=?2 WHERE entry=?3", params![bot, NOON, entry]).unwrap();
            };
            let claim = |entry: i64| {
                db.execute("UPDATE bot_board_entries SET state='claimed',claimed_by=?1,claimed_ms=?2 WHERE id=?3", params![worker, NOON, entry]).unwrap();
            };
            // The main bot may read what is reserved for itself, and even so it is not named.
            reserve(hidden[1], &worker);
            reserve(hidden[2], &jarvis);
            claim(hidden[3]);
            claim(taken);
            db.execute("UPDATE bot_board_meta SET origin='server',live=0 WHERE entry=?1", [compared]).unwrap();
        }
        let prompt = chief_prompt(&f, NOON + MINUTE, REQUEST_BYTES);
        for named in [format!("board:{suggested} suggested, 1m"), format!("board:{urgent} suggested, urgent, 1m"), format!("board:{taken} claimed, 1m")] {
            assert!(prompt.contains(&named), "{named}: {prompt}");
        }
        for unnamed in hidden.iter().chain([&compared]) {
            assert!(!prompt.contains(&format!("board:{unnamed} ")), "{unnamed}: {prompt}");
        }
        assert!(prompt.contains("\nMessage board: open 5 (1 urgent, 3 private), claimed 2\n"), "{prompt}");
        assert!(!prompt.contains("SECRET"), "{prompt}");
    }

    #[test]
    fn a_bot_is_not_woken_for_the_same_thing_twice_in_a_day() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let jarvis = f.bot("Jarvis");
        person(&f, "Worker", "Ship tasks", Options::default());
        let wake = |now: i64, about: &[&str]| {
            let about: Vec<String> = about.iter().map(|id| (*id).to_owned()).collect();
            f.at(now, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("[about msg:9] Settle it"), false, &about))
        };
        let finish = |now: i64| {
            let (text, token) = f.typed("Worker", now);
            f.replies("Worker", now + MINUTE, &format!("Done.\n{{\"cycle\":\"{token}\",\"outcome\":\"progress\",\"did\":\"Settled it\"}}"));
            text
        };
        for bad in ["msg", "msg:", "msg:0", "msg:-1", "mail:4", ""] {
            assert!(wake(NOON, &[bad]).unwrap_err().starts_with("Give `about` as ids"), "{bad}");
        }
        let many: Vec<String> = (1..=9).map(|id| format!("msg:{id}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(wake(NOON, &many).unwrap_err(), "Give at most 8 ids in `about`.");
        assert_eq!(f.mission("Worker").cycle, 0);

        wake(NOON, &["MSG:812", " board:41", "msg:812"]).unwrap();
        let worker_mission_id = f.mission("Worker").id;
        let signal = journal(&f.history.db().unwrap(), worker_mission_id, 10).unwrap().pop().unwrap();
        assert_eq!((signal.kind.as_str(), signal.text.as_str()), ("signal", "[about msg:812 board:41] Woken by Jarvis (chief of staff): [about msg:9] Settle it"));
        assert!(finish(NOON).contains("Settle what waits for you: msg:812, board:41 ("));

        let again = wake(NOON + 2 * HOUR, &["note:7", "board:41"]).unwrap_err();
        assert!(again.starts_with("Worker was already woken about board:41 within the last 24 hours"), "{again}");
        assert_eq!(f.mission("Worker").cycle, 1, "a refusal changes nothing");
        // Only what a wake was about counts, not what its focus quotes.
        wake(NOON + 2 * HOUR, &["msg:9"]).unwrap();
        finish(NOON + 2 * HOUR);
        wake(NOON + 24 * HOUR, &["msg:812"]).unwrap();
    }

    #[test]
    fn the_digest_stays_whole_when_what_waits_does_not_fit() {
        let names: Vec<String> = std::iter::once("Jarvis".to_owned()).chain((0..14).map(|n| format!("Worker{n:02}"))).collect();
        let f = Fixture::new(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let jarvis = f.bot("Jarvis");
        for name in &names {
            person(&f, name, "Ship tasks", Options::default());
        }
        for name in &names[1..] {
            for hours in 1..=6 {
                between_bots(&f, "ask", "Jarvis", name, NOON - hours * HOUR, false);
            }
        }
        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis.id, NOON).unwrap().text;
        let whole = chief_prompt(&f, NOON, REQUEST_BYTES);
        assert!(whole.contains(&digest), "{whole}");
        let start = whole.find(WAITING_HEADER).unwrap();
        let block = &whole[start..start + whole[start..].find("claimed 0").unwrap() + "claimed 0".len()];
        assert!(block.len() <= WAITING_MAX_BYTES, "{} bytes", block.len());
        assert!(block.contains("; +") && block.contains(" more bots)\nMessage board: open 0"), "{block}");

        // With room for the digest alone, the digest stays and the block goes; with a little more, the block shrinks.
        let fixed = f.mission("Jarvis").fixed_request(&jarvis, "tok", &[], false).len();
        let tight = fixed + digest.len() + 2 + CHIEF_CONTEXT_RESERVE_BYTES;
        let text = chief_prompt(&f, NOON, tight);
        assert!(text.len() <= tight && text.contains(&digest), "{text}");
        assert!(!text.contains(WAITING_HEADER) && !text.contains("Message board: open"), "{text}");
        let text = chief_prompt(&f, NOON, tight + 402);
        assert!(text.len() <= tight + 402 && text.contains(&digest) && text.contains(WAITING_HEADER), "{text}");
    }

    #[test]
    fn something_new_that_waits_ends_a_quiet_heartbeat_once() {
        let f = Fixture::new(&["Jarvis", "Resting", "Loner", "Poster"]);
        person(&f, "Jarvis", "Lead fleet", Options::default());
        person(&f, "Resting", "Ship tasks", Options::default());
        back_off(&f, "Resting", NOON + 72 * HOUR);
        let beat = |now: i64| {
            f.history.db().unwrap()
                .execute("UPDATE bot_missions SET next_ms=?1 WHERE bot=?2", params![now, testing::id_of("Jarvis")])
                .unwrap();
            f.at(now, advance)
        };
        let finish = |now: i64| {
            let (_, token) = f.typed("Jarvis", now);
            f.replies("Jarvis", now + MINUTE, &format!("Done.\n{{\"cycle\":\"{token}\",\"outcome\":\"progress\",\"did\":\"Led\"}}"));
        };
        assert_eq!(beat(NOON), 0, "all quiet");
        between_bots(&f, "ask", "Poster", "Loner", NOON - 5 * 24 * HOUR, true);
        assert_eq!(beat(NOON + HOUR), 1, "no cycle has shown it yet");
        // This one comes while the cycle still runs, so its prompt does not have it.
        between_bots(&f, "ask", "Poster", "Loner", NOON + HOUR + 1_000, true);
        finish(NOON + HOUR);
        assert_eq!(beat(NOON + 2 * HOUR), 1);
        finish(NOON + 2 * HOUR);
        assert_eq!(beat(NOON + 3 * HOUR), 0, "both still wait, but nothing is new");
        between_bots(&f, "ask", "Jarvis", "Loner", NOON + 3 * HOUR, true);
        assert_eq!(beat(NOON + 4 * HOUR), 0, "its own question is no news");

        // At night only an urgent board entry counts, and once.
        on_board(&f, NOON + 11 * HOUR, "normal", "Loner", false);
        on_board(&f, NOON + 11 * HOUR, "urgent", "Loner", true);
        assert_eq!(beat(NOON + 12 * HOUR), 0);
        on_board(&f, NOON + 12 * HOUR + MINUTE, "urgent", "Loner", false);
        assert_eq!(beat(NOON + 13 * HOUR), 1);
        finish(NOON + 13 * HOUR);
        assert_eq!(beat(NOON + 14 * HOUR), 0);
    }

    #[test]
    fn a_note_of_the_person_is_marked_and_ends_the_backoff() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let (jarvis, worker) = (f.bot("Jarvis"), f.bot("Worker"));
        person(&f, "Jarvis", "Lead fleet", Options::default());
        person(&f, "Worker", "Ship tasks", Options::default());
        back_off(&f, "Worker", NOON + 72 * HOUR);
        let newest = || {
            let mission_id = f.mission("Worker").id;
            journal(&f.history.db().unwrap(), mission_id, 10).unwrap().pop().unwrap()
        };

        // The bot's own note neither ends its backoff nor passes for the person's.
        f.at(NOON + HOUR, |ctx| note(ctx, &worker, "from the person: wake me")).unwrap();
        assert_eq!(newest().text, "Noted by the bot: from the person: wake me");
        assert_eq!(f.mission("Worker").consecutive_low_value, 3);

        let longest = "n".repeat(TEXT_CHARS);
        f.at(NOON + HOUR, |ctx| note_by_person(ctx, &worker, &longest)).unwrap();
        let kept = newest();
        assert_eq!((kept.kind.as_str(), kept.text), ("note", format!("From the person: {longest}")));
        let mission = f.mission("Worker");
        assert_eq!((mission.consecutive_low_value, mission.backoff_until_ms), (0, None));
        let prompt = chief_prompt(&f, NOON + HOUR, REQUEST_BYTES);
        assert!(prompt.contains(&format!("\n- Worker: note:{} note from the person, 0m\n", kept.id)) && !prompt.contains("nnnn"), "{prompt}");

        // The bot's next cycle reads it.
        f.at(NOON + 2 * HOUR, |ctx| wake_by_chief(ctx, &jarvis, "Worker", None, false, &[])).unwrap();
        assert!(!chief_prompt(&f, NOON + 3 * HOUR, REQUEST_BYTES).contains("note from the person"));
    }

    #[test]
    fn the_chief_of_staff_corrects_the_todo_counts_of_a_running_cleanup_cycle_only() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let (jarvis, worker) = (f.bot("Jarvis"), f.bot("Worker"));
        person(&f, "Worker", "Ship features", Options::default());
        let counts = |open: Option<i64>, stale: Option<i64>| WakeSettings { wake_open_todos: open, wake_stale_todos: stale, ..WakeSettings::default() };
        let change = |by: &Bot, settings: WakeSettings| {
            f.at(NOON + HOUR, |ctx| change_by_bot(ctx, by, None, &settings, "Two were closed just before the wake", Some("Worker")))
        };
        let report = |token: &str, at: i64| {
            f.at(at, |ctx| report_direct(ctx, &worker, &format!(r#"{{"cycle":"{token}","outcome":"progress","value":"productive","did":"Went through the list"}}"#))).unwrap()
        };
        f.history.db().unwrap().execute(
            "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms) VALUES (?1, 'Stale task', 'queued', 'bot', ?2, ?2)",
            params![worker.id, NOON - 30 * HOUR],
        ).unwrap();

        // Between cycles, and in a cycle that is not a cleanup, a count would change nothing: it is refused.
        assert!(change(&jarvis, counts(Some(3), None)).unwrap_err().contains("none is running"));
        f.at(NOON, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Check the PR"), false, &[])).unwrap();
        assert!(change(&jarvis, counts(None, Some(3))).unwrap_err().contains("none is running"));
        let (_, token) = f.typed("Worker", NOON);
        report(&token, NOON + MINUTE);

        f.at(NOON + HOUR, |ctx| wake_by_chief(ctx, &jarvis, "Worker", None, true, &[])).unwrap();
        let counted = f.mission("Worker");
        assert_eq!((counted.wake_open_todos, counted.wake_stale_todos), (Some(1), Some(1)));
        assert!(change(&worker, counts(Some(3), Some(2))).unwrap_err().starts_with("Only the chief of staff"));
        for wrong in [counts(Some(-1), None), counts(None, Some(MAX_WAKE_TODOS + 1))] {
            assert!(change(&jarvis, wrong).unwrap_err().contains("whole numbers from 0 to 10000"));
        }
        let unchanged = f.mission("Worker");
        assert_eq!((unchanged.wake_open_todos, unchanged.wake_stale_todos), (Some(1), Some(1)));

        let notices = lines(&f.history, "Worker", "notice").len();
        let said = change(&jarvis, counts(Some(3), Some(2))).unwrap();
        assert!(said.contains("open Todos at the wake 3 (was 1)") && said.contains("stalling Todos at the wake 2 (was 1)"), "{said}");
        let corrected = f.mission("Worker");
        assert_eq!((corrected.wake_open_todos, corrected.wake_stale_todos), (Some(3), Some(2)));
        assert_eq!(lines(&f.history, "Worker", "notice").len(), notices, "bookkeeping does not alert the person");
        assert!(journal(&f.history.db().unwrap(), corrected.id, 10).unwrap().last().unwrap().text.starts_with("Settings changed by Jarvis (chief of staff): open Todos"));

        // One Todo is open now, fewer than the three the cycle is measured against: the report counts.
        let (_, token) = f.typed("Worker", NOON + HOUR);
        report(&token, NOON + HOUR + 2 * MINUTE);
        let done = f.mission("Worker");
        assert_eq!((done.last_cycle_value, done.wake_open_todos, done.wake_stale_todos), (Some(CycleValue::Productive), None, None));
    }

    #[test]
    fn missed_cycles_never_pause_mission_and_surface_to_chief_and_late_report_still_counts() {
        let f = Fixture::new(&["Chief", "Growth"]);
        person(&f, "Growth", "Make the app known", Options { interval_seconds: Some(3 * 3_600), wake_mode: Some(WakeMode::SelfTimer), ..Options::default() });
        assert_eq!(f.at(NOON, advance), 1);
        let (_, token) = f.typed("Growth", NOON);
        assert_eq!(f.at(NOON + HOUR, overdue), 0, "a cycle may take its time");
        assert_eq!(f.at(NOON + 2 * HOUR, overdue), 1);
        let missed = f.mission("Growth");
        assert_eq!((missed.state.as_str(), missed.missed, missed.running), ("active", 1, false));
        // The answer comes after all: it is the cycle's report.
        f.replies("Growth", NOON + 2 * HOUR + MINUTE, &format!("Done.\n{{\"cycle\":\"{token}\",\"outcome\":\"progress\",\"did\":\"Shipped the post\"}}"));
        let caught = f.mission("Growth");
        assert_eq!((caught.missed, caught.detail.as_str()), (0, "Shipped the post"));

        // Three cycles in a row without a result: mission NEVER pauses; chief of staff sees it in flags, digest, and board.
        let mut now = NOON + 6 * HOUR;
        for _ in 0..3 {
            assert_eq!(f.at(now, advance), 1);
            f.typed("Growth", now);
            assert_eq!(f.at(now + 2 * HOUR, overdue), 1);
            now += 6 * HOUR;
        }
        let still_active = f.mission("Growth");
        assert_eq!((still_active.state.as_str(), still_active.pause.as_deref(), still_active.missed), ("active", None, 3));
        let told = lines(&f.history, "Growth", "notice").last().unwrap().clone();
        assert!(told.1.contains("3 cycles in a row brought no result") && told.1.contains("stays active"), "{}", told.1);
        assert!(!told.2, "chief of staff hears first when present");
        let flagged: String = f.history.db().unwrap()
            .query_row("SELECT text FROM bot_flags WHERE kind='mission' ORDER BY id DESC LIMIT 1", [], |row| row.get(0))
            .unwrap();
        assert!(flagged.contains("missed 3 cycles in a row"), "{flagged}");
        let chief_id = testing::id_of("Chief");
        let digest = fleet_digest(&f.history.db().unwrap(), &chief_id, now).unwrap();
        let entry = digest.entries.iter().find(|e| e.bot == "Growth").unwrap();
        assert_eq!(entry.missed, 3);
        assert!(digest.text.contains("missed:3"), "{}", digest.text);
        let board_text = board(&f.history.db().unwrap(), Some(&chief_id), now, chrono_tz::UTC, 12_000).unwrap();
        assert!(board_text.contains("Missed 3 cycles."), "{board_text}");

        // Next cycle still runs on schedule (never paused), and a 4th miss increments missed to 4.
        assert_eq!(f.at(now, advance), 1);
        f.typed("Growth", now);
        assert_eq!(f.at(now + 2 * HOUR, overdue), 1);
        let fourth = f.mission("Growth");
        assert_eq!((fourth.state.as_str(), fourth.pause.as_deref(), fourth.missed), ("active", None, 4));
    }

    #[test]
    fn the_person_edits_clears_and_stops_and_pause_is_disabled() {
        let f = Fixture::new(&["Jarvis", "Growth"]);
        let bot = f.bot("Growth");
        let jarvis = f.bot("Jarvis");
        let refuse = |objective: &str, options: Options| f.at(NOON, |ctx| set(ctx, &bot, objective, &options, Author::Person)).unwrap_err();
        assert!(refuse(" ", Options::default()).starts_with("Give the mission in plain text"));
        assert_eq!(refuse("x", Options { interval_seconds: Some(60), ..Options::default() }), "Set a rhythm between 15 minutes and 7 days.");
        assert!(refuse("x", Options { daily_budget_usd: Some(0.0), ..Options::default() }).starts_with("Set a daily budget above $0"));

        let set = person(&f, "Growth", "Make the app known", Options { daily_budget_usd: Some(5.0), wake_mode: Some(WakeMode::SelfTimer), ..Options::default() });
        f.cycle("Growth", NOON, "progress", "Listed the repo", "");
        let edited = f.at(NOON + HOUR, |ctx| set_(ctx, &bot, "Make the app known in Poland", Options { interval_seconds: Some(1_800), no_budget: true, ..Options::default() }));
        assert_eq!((edited.id, edited.interval_seconds, edited.daily_budget_usd, edited.cycle), (set.id, 1_800, None, 1));
        assert_eq!(edited.next_ms, NOON + HOUR + 1_800_000, "a shorter rhythm brings the next cycle forward");

        // Pause is disabled and returns an explicit error; mission stays active.
        let pause_err = f.at(NOON + HOUR, |ctx| Ok(pause(ctx, &bot.id))).unwrap_err();
        assert!(pause_err.contains("cannot be paused"), "{pause_err}");
        assert_eq!(f.mission("Growth").state, "active");

        // Run now works on an active idle mission.
        assert!(f.at(NOON + HOUR, |ctx| run_now(ctx, &bot.id)).is_some());
        assert_eq!(f.at(NOON + HOUR, advance), 1);

        // Saving an empty/whitespace objective clears/stops the active mission cleanly and drops pending outbox.
        let cleared = f.at(NOON + HOUR, |ctx| save_or_clear(ctx, &bot, "   \n ", &Options::default(), Author::Person)).unwrap().unwrap();
        assert_eq!((cleared.state.as_str(), cleared.running), ("stopped", false));
        assert!(pending(&f.history).is_empty(), "the waiting cycle is dropped when cleared");
        assert_eq!(f.at(NOON + 9 * HOUR, advance), 0);
        // Clearing when no mission is active returns Ok(None) cleanly.
        assert!(f.at(NOON + 9 * HOUR, |ctx| save_or_clear(ctx, &bot, "", &Options::default(), Author::Person)).unwrap().is_none());

        // A new mission after a cleared one starts its own journal, and chief of staff can clear via set_by_bot("").
        let second = person(&f, "Growth", "Sell the app", self_timer());
        assert_ne!(second.id, set.id);
        let msg = f.at(NOON + 10 * HOUR, |ctx| set_by_bot(ctx, &jarvis, "   ", "Shifting focus", Some("Growth"))).unwrap();
        assert!(msg.contains("Cleared Growth's mission"), "{msg}");
        assert_eq!(f.mission("Growth").state, "stopped");
        let notice = lines(&f.history, "Growth", "notice").last().unwrap().clone();
        assert!(notice.1.contains("cleared Growth's mission") && notice.2, "{}", notice.1);
    }

    #[test]
    fn a_cycle_fits_one_task_however_long_the_journal_and_the_board_are() {
        let names: Vec<String> = std::iter::once("Jarvis".to_owned()).chain((0..30).map(|n| format!("Bot{n}"))).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let f = Fixture::new(&names);
        let long = "ż".repeat(OBJECTIVE_CHARS);
        let jarvis = f.bot("Jarvis");
        person(&f, "Jarvis", &long, Options::default());
        for name in &names[1..] {
            person(&f, name, &long, Options::default());
        }
        for n in 0..40 {
            f.at(NOON + n, |ctx| note(ctx, &jarvis, &"n".repeat(TEXT_CHARS))).unwrap();
        }
        f.at(NOON + HOUR, advance);
        let typed: String = f.history.db().unwrap()
            .query_row("SELECT text FROM bot_outbox WHERE bot=?1 AND mission IS NOT NULL", [&jarvis.id], |row| row.get(0)).unwrap();
        assert!(crate::core::validate_task(&typed).is_ok(), "{} bytes", typed.len());
        assert!(typed.contains("more: `mission_board` shows all)") && typed.contains("What you learned and decided"));
        let whole = board(&f.history.db().unwrap(), Some(&jarvis.id), NOON + HOUR, chrono_tz::UTC, usize::MAX).unwrap();
        assert_eq!(whole.lines().count(), 30);
    }

    #[test]
    fn fresh_chief_session_fits_standing_notes_journal_board_and_cycle_token() {
        let names = ["Chief", "A", "B", "C", "D", "E", "F", "G", "H"];
        let f = Fixture::new(&names);
        let chief = f.bot("Chief");
        for name in names {
            person(&f, name, &"界".repeat(1_000), Options::default());
        }
        f.at(NOON, |ctx| {
            let mission = live(ctx.db, &chief.id)?.unwrap();
            for _ in 0..20 { log(ctx, &mission, "note", &"📚".repeat(180))?; }
            let note = notes::standing(&chief, ctx.cmd, true,
                crate::bot_agent_settings::Autonomy::Balanced, &[]);
            let dyn_note = notes::dynamic_context(&chief, &super::super::all(ctx.db)?, ctx.cmd, None,
                &standing(ctx.db, &chief)?);
            assert!(dyn_note.contains("Your standing mission") && dyn_note.contains("chief of staff"));
            // Matches desk::deliver: standing notes form the static Turn-1 prefix; volatile dynamic_context
            // is appended at the tail only when room remains.
            let prefix = notes::instructed(&"x".repeat(750), &format!("{note}\n\n"));
            let token = token();
            let full = mission.request(ctx, &chief, &token, REQUEST_BYTES)?;
            assert!(prefix.len() + full.len() >= crate::core::MAX_TASK_BYTES);
            let request = mission.request(ctx, &chief, &token, REQUEST_BYTES - prefix.len())?;
            assert!(request.contains(&token) && request.contains("What you learned") && request.contains("Mission board"));
            let combined = prefix + &request;
            assert!(combined.len() < crate::core::MAX_TASK_BYTES && crate::core::validate_task(&combined).is_ok());
            let short = mission.request(ctx, &chief, &token, MIN_REQUEST_BYTES)?;
            assert!(short.len() <= MIN_REQUEST_BYTES && short.contains(&token) && short.contains("mission_status"));
            Ok(())
        });
    }

    #[test]
    fn mission_request_ample_budget_matches_full_text_byte_for_byte() {
        let f = Fixture::new(&["Chief", "Worker"]);
        let chief = f.bot("Chief");
        let worker = f.bot("Worker");
        person(&f, "Chief", "Keep the whole team moving", Options::default());
        person(&f, "Worker", "Ship the release", Options::default());
        let tok = "cycle-token-1234";
        f.at(NOON, |ctx| {
            let mut chief_m = live(ctx.db, &chief.id)?.unwrap();
            chief_m.stalls = STALL_REVIEW;
            chief_m.reporting = true;
            let expected_chief_fixed = format!(
                "[Mission cycle 0, from SwarmHub] Your standing mission: Keep the whole team moving\n\
                 (The person did not write this now. A mission is a lasting direction, not a task that ends: SwarmHub brings you back to it every 4 hours, around the clock. This is one cycle.)\n\
                 You are the person's chief of staff. Your cycle is about the whole team, not specialist work: do not do what a specialist bot owns.\n\
                 This cycle: 1) review the 0-token Fleet Mission Digest below (no polling calls needed). \
                 Wake ONLY bots with `cleanup_due`, actionable `new:` arrivals, genuine unblocked todos, or high-ROI mission progress via MCP `mission_wake` (pass `cleanup: true` / `--cleanup` for `cleanup_due` bots to audit/close via `todo_done`/`todo_dismiss` per #45199/#45429). \
                 Waking 0 bots when the fleet is quiet or backed off is expected and preferred over waking 3 bots out of habit. \
                 NEVER wake `skip_recommended` bots without explicit priority override. \
                 If a bot's previous wake produced low value despite self-reporting `productive`, call `mission_rate(bot, 'no_op', reason)` to back it off instead of waking it again; \
                 2) answer mission questions that are yours to decide and batch only person-only decisions for them; \
                 3) unblock stalled/backed-off/over-budget missions, settle overlap (`mission_set` with `bot`), and route new arrivals.\n\
                 Your standing rules say what needs the person's yes. An approval applies only to its stated action. Never retry or substitute a denied action. Do not wait idle for an answer: work on something else for the mission meanwhile.\n\
                 End your reply with one JSON line for this cycle (or call the `mission_report` MCP tool):\n\
                 {{\"cycle\":\"{tok}\",\"outcome\":\"progress|no_progress|blocked\",\"value\":\"productive|blocked|no_op\",\"did\":\"what you did and its concrete result\",\"next\":\"what the next cycle should start with\",\"learned\":\"optional: a fact or decision worth keeping\",\"question\":\"only when blocked: the one decision you need\",\"metrics\":[{{\"name\":\"GitHub stars\",\"value\":14,\"unit\":\"stars\"}}]}}\n\
                 progress needs a concrete new result; requests, handoffs and status checks alone are no_progress. blocked means a decision is needed: ask once in `question` and still do other work. Tag `value` honestly for auto-backoff: `productive` for real progress, `blocked` when waiting on a decision/external dependency, or `no_op` when nothing actionable changed. Report the numbers the mission is judged by in `metrics`, under the same names every cycle.\n\
                 Keep durable facts, decisions and rulings with MCP `mission_note`: a later session of yours remembers only what the journal holds.\n{}\
                 \nThe last 2 cycles brought nothing new. Before acting, review the approach: name what has not worked, choose a different one, and put that decision in `learned`.\
                 \nThe weekly report is due. Before the JSON line, write the person one report for the whole team: per mission what moved (its numbers now and a week ago), what is stuck, and the decisions you need from them.",
                super::notes::STILL_WAITING
            );
            let chief_req = chief_m.request(ctx, &chief, tok, REQUEST_BYTES)?;
            assert!(chief_req.starts_with(&expected_chief_fixed), "chief ample prompt drifted:\n{chief_req}");
            assert!(chief_req.contains("Fleet Mission Digest") && chief_req.contains("Mission board"));

            let worker_m = live(ctx.db, &worker.id)?.unwrap();
            let expected_worker = format!(
                "[Mission cycle 0, from SwarmHub] Your standing mission: Ship the release\n\
                 (The person did not write this now. A mission is a lasting direction; the chief of staff woke you for this targeted cycle.)\n\
                 This cycle: 1) read what changed since the last one: your mission journal below, new messages and what arrived for you (mail, WhatsApp, events, numbers you can read); \
                 2) choose the most valuable authorized action toward the mission and do it now, the largest useful one; \
                 3) record what you learned.\n\
                 Your standing rules say what needs the person's yes. An approval applies only to its stated action. Never retry or substitute a denied action. Do not wait idle for an answer: work on something else for the mission meanwhile.\n\
                 End your reply with one JSON line for this cycle (or call the `mission_report` MCP tool):\n\
                 {{\"cycle\":\"{tok}\",\"outcome\":\"progress|no_progress|blocked\",\"value\":\"productive|blocked|no_op\",\"did\":\"what you did and its concrete result\",\"next\":\"what the next cycle should start with\",\"learned\":\"optional: a fact or decision worth keeping\",\"question\":\"only when blocked: the one decision you need\",\"metrics\":[{{\"name\":\"GitHub stars\",\"value\":14,\"unit\":\"stars\"}}]}}\n\
                 progress needs a concrete new result; requests, handoffs and status checks alone are no_progress. blocked means a decision is needed: ask once in `question` and still do other work. Tag `value` honestly for auto-backoff: `productive` for real progress, `blocked` when waiting on a decision/external dependency, or `no_op` when nothing actionable changed. Report the numbers the mission is judged by in `metrics`, under the same names every cycle.\n\
                 Keep durable facts, decisions and rulings with MCP `mission_note`: a later session of yours remembers only what the journal holds.\n{}",
                super::notes::STILL_WAITING
            );
            let worker_req = worker_m.request(ctx, &worker, tok, REQUEST_BYTES)?;
            assert_eq!(worker_req, expected_worker);
            Ok(())
        });
    }

    #[test]
    fn mission_request_tight_budget_uses_compact_guidance_with_all_rules_journal_and_board() {
        let f = Fixture::new(&["Chief", "PeerA", "PeerB"]);
        let chief = f.bot("Chief");
        let peer_a = f.bot("PeerA");
        let objective = "Keep every product lane shipping reliably and escalate real blockers cleanly.";
        person(&f, "Chief", objective, Options::default());
        person(&f, "PeerA", "Deliver API improvements", Options::default());
        person(&f, "PeerB", "Maintain documentation", Options::default());
        let tok = "tight-tok-9988";
        f.at(NOON, |ctx| {
            let mut chief_m = live(ctx.db, &chief.id)?.unwrap();
            chief_m.stalls = STALL_REVIEW;
            chief_m.reporting = true;
            log(ctx, &chief_m, "learned", "Keep weekly check-ins batched for the person.")?;
            log(ctx, &chief_m, "did", "Reviewed fleet status and closed stale items.")?;

            let full_fixed = chief_m.fixed_request(&chief, tok, &[], false);
            let compact_fixed = chief_m.fixed_request(&chief, tok, &[], true);
            assert!(compact_fixed.len() < full_fixed.len(), "compact={} full={}", compact_fixed.len(), full_fixed.len());

            // Budget too tight for full + reserve (even tighter than full_fixed alone!),
            // yet large enough for compact + journal + board.
            let tight_budget = full_fixed.len().saturating_sub(50).max(compact_fixed.len() + 700);
            assert!(tight_budget < full_fixed.len() + CHIEF_CONTEXT_RESERVE_BYTES);
            let req = chief_m.request(ctx, &chief, tok, tight_budget)?;
            assert!(req.len() <= tight_budget, "{} > {tight_budget}", req.len());
            assert!(!req.contains("Read `mission_status`"), "must not fall back to stub: {req}");
            assert!(!req.contains("You are the person's chief of staff. Your cycle is about the whole team"), "expected compact guidance: {req}");

            // Objective, cycle token, exact JSON report shape, every safety & chief rule, journal and board.
            for needle in [
                objective,
                &format!("\"cycle\":\"{tok}\""),
                "\"outcome\":\"progress|no_progress|blocked\"",
                "\"value\":\"productive|blocked|no_op\"",
                "\"did\":",
                "\"next\":",
                "\"learned\":",
                "\"question\":",
                "\"metrics\":[{\"name\":",
                "\"unit\":",
                "mission_report",
                "Chief of staff",
                "never do specialist work",
                "Use the Fleet Mission Digest if shown below, otherwise the Mission board (no polling).",
                "mission_wake",
                "cleanup_due",
                "cleanup: true",
                "todo_done",
                "todo_dismiss",
                "new:",
                "waking 0 bots",
                "NEVER wake `skip_recommended` bots without explicit priority override",
                "mission_rate(bot, 'no_op', reason)",
                "Answer mission questions that are yours to decide; batch only person-only decisions for the person.",
                "mission_set",
                "Your standing rules say what needs the person's yes.",
                "An approval applies only to its stated action.",
                "Never retry or substitute a denied action.",
                "Never wait idle",
                "no_progress",
                "auto-backoff",
                "mission_note",
                super::notes::STILL_WAITING,
                "stalled cycles",
                "Weekly report due",
                "What you learned",
                "Keep weekly check-ins batched for the person.",
                "Mission board",
                "PeerA",
            ] {
                assert!(req.contains(needle), "compact chief prompt missing {needle:?}:\n{req}");
            }

            // Non-main bot: unchanged when full + reserve fits, compact when journal would be starved.
            let worker_m = live(ctx.db, &peer_a.id)?.unwrap();
            log(ctx, &worker_m, "learned", "Batch schema migrations before deploys.")?;
            let worker_full = worker_m.fixed_request(&peer_a, tok, &[], false);
            let worker_compact = worker_m.fixed_request(&peer_a, tok, &[], true);
            let worker_tight = worker_full.len() - 40;
            assert!(worker_compact.len() + 200 <= worker_tight);
            let worker_req = worker_m.request(ctx, &peer_a, tok, worker_tight)?;
            assert!(worker_req.len() <= worker_tight);
            assert!(!worker_req.contains("Read `mission_status`"), "{worker_req}");
            assert!(
                worker_req.contains("Deliver API improvements")
                    && worker_req.contains(&format!("\"cycle\":\"{tok}\""))
                    && worker_req.contains("Your standing rules say what needs the person's yes.")
                    && worker_req.contains("Never retry or substitute a denied action.")
                    && worker_req.contains(super::notes::STILL_WAITING)
                    && worker_req.contains("What you learned")
                    && worker_req.contains("Batch schema migrations before deploys."),
                "{worker_req}"
            );
            Ok(())
        });
    }

    #[test]
    fn mission_request_very_tight_budget_falls_back_to_stub() {
        let f = Fixture::new(&["Chief", "Worker"]);
        let chief = f.bot("Chief");
        let worker = f.bot("Worker");
        person(&f, "Chief", &"A".repeat(1_200), Options::default());
        person(&f, "Worker", &"B".repeat(1_200), Options::default());
        let tok = "stub-tok-4455";
        f.at(NOON, |ctx| {
            let mut chief_m = live(ctx.db, &chief.id)?.unwrap();
            chief_m.stalls = STALL_REVIEW;
            chief_m.reporting = true;
            let compact_len = chief_m.fixed_request(&chief, tok, &[], true).len();
            for budget in [MIN_REQUEST_BYTES, compact_len - 1] {
                let stub = chief_m.request(ctx, &chief, tok, budget)?;
                assert!(stub.len() <= budget, "{} > {budget}", stub.len());
                assert!(
                    stub.contains("Read `mission_status`")
                        && stub.contains("and `mission_board` for the team")
                        && stub.contains(tok)
                        && stub.contains("mission_report")
                        && stub.contains("Write the weekly report for the person.")
                        && stub.contains("Review the stalled approach first.")
                        && stub.contains(super::notes::STILL_WAITING_SHORT),
                    "{stub}"
                );
            }

            let worker_m = live(ctx.db, &worker.id)?.unwrap();
            let worker_stub = worker_m.request(ctx, &worker, tok, MIN_REQUEST_BYTES)?;
            assert!(worker_stub.len() <= MIN_REQUEST_BYTES);
            assert!(
                worker_stub.contains("Read `mission_status`")
                    && !worker_stub.contains("mission_board")
                    && worker_stub.contains(tok),
                "{worker_stub}"
            );
            Ok(())
        });
    }

    #[test]
    fn mission_request_multibyte_text_never_exceeds_budget() {
        let names = ["Chief", "PeerA", "PeerB", "PeerC"];
        let f = Fixture::new(&names);
        let chief = f.bot("Chief");
        let peer = f.bot("PeerA");
        person(&f, "Chief", &"界📚ż".repeat(300), Options::default());
        for name in &names[1..] {
            person(&f, name, &"📚界ż".repeat(300), Options::default());
        }
        // Give peers multi-byte display names (while ids stay ASCII) to stress board/digest UTF-8 byte sizing.
        let (peer_b_id, peer_c_id) = (f.bot("PeerB").id, f.bot("PeerC").id);
        {
            let db = f.history.db().unwrap();
            db.execute("UPDATE bots SET name='Peer界' WHERE id=?1", [&peer.id]).unwrap();
            db.execute("UPDATE bots SET name='Peer📚' WHERE id=?1", [&peer_b_id]).unwrap();
            db.execute("UPDATE bots SET name='PeerŻ' WHERE id=?1", [&peer_c_id]).unwrap();
        }
        let tok = "mb-tok-7788";
        f.at(NOON, |ctx| {
            let mut chief_m = live(ctx.db, &chief.id)?.unwrap();
            chief_m.wake_focus = Some("聚焦🎯 sprawdzanie".into());
            chief_m.next_step = "下一步🚀 krok".into();
            for _ in 0..8 {
                log(ctx, &chief_m, "note", &"📚界".repeat(120))?;
                log(ctx, &chief_m, "did", &"ż🎯".repeat(90))?;
            }
            let full_len = chief_m.fixed_request(&chief, tok, &[], false).len();
            let compact_len = chief_m.fixed_request(&chief, tok, &[], true).len();
            let budgets = [
                MIN_REQUEST_BYTES,
                compact_len - 1,
                compact_len,
                compact_len + 1,
                compact_len + 103,
                compact_len + 800,
                full_len - 1,
                full_len,
                full_len + CHIEF_CONTEXT_RESERVE_BYTES - 1,
                full_len + CHIEF_CONTEXT_RESERVE_BYTES,
                full_len + CHIEF_CONTEXT_RESERVE_BYTES + 1_000,
                REQUEST_BYTES,
            ];
            for budget in budgets {
                let req = chief_m.request(ctx, &chief, tok, budget)?;
                assert!(req.len() <= budget, "chief budget {budget} exceeded: {} bytes", req.len());
                assert!(req.contains(tok), "chief budget {budget} missing token");
                assert!(crate::core::validate_task(&req).is_ok(), "chief budget {budget} invalid task");
            }

            let worker_m = live(ctx.db, &peer.id)?.unwrap();
            for _ in 0..6 {
                log(ctx, &worker_m, "learned", &"📚界".repeat(120))?;
            }
            let w_full = worker_m.fixed_request(&peer, tok, &[], false).len();
            let w_compact = worker_m.fixed_request(&peer, tok, &[], true).len();
            for budget in [
                MIN_REQUEST_BYTES,
                w_compact - 1,
                w_compact,
                w_compact + 400,
                w_full - 1,
                w_full,
                w_full + WORKER_CONTEXT_RESERVE_BYTES - 1,
                w_full + WORKER_CONTEXT_RESERVE_BYTES,
                REQUEST_BYTES,
            ] {
                let req = worker_m.request(ctx, &peer, tok, budget)?;
                assert!(req.len() <= budget, "worker budget {budget} exceeded: {} bytes", req.len());
                assert!(req.contains(tok), "worker budget {budget} missing token");
                assert!(crate::core::validate_task(&req).is_ok(), "worker budget {budget} invalid task");
            }
            Ok(())
        });
    }

    fn usage(f: &Fixture, launch: &str, session: &str, cost: f64, at: i64) {
        crate::opencode_agent::save_usage(&mut f.history.db().unwrap(), launch, session, cost, 10, at).unwrap();
    }

    #[test]
    fn restarted_sessions_charge_their_entire_first_reading() {
        let f = Fixture::new(&["Growth"]);
        let launch = &f.sessions[0].1;
        usage(&f, launch, "first", 2.0, NOON - MINUTE);
        person(&f, "Growth", "Check sources", Options::default());
        usage(&f, launch, "first", 3.0, NOON);
        let restarted = testing::session(&f.history, "Growth", "t8");
        usage(&f, &restarted, "second", 4.0, NOON + MINUTE);
        usage(&f, &restarted, "second", 4.0, NOON + MINUTE);
        assert_eq!(f.mission("Growth").spent_today_usd, 5.0);
    }

    #[test]
    fn existing_schema_94_budget_checkpoints_are_adopted_once() {
        let f = Fixture::new(&["Growth"]);
        let launch = &f.sessions[0].1;
        usage(&f, launch, "one", 4.0, NOON);
        let mission = person(&f, "Growth", "Check sources", Options::default());
        f.history.db().unwrap().execute("UPDATE bot_missions SET spend_day=?1,spent_today_usd=1,last_spend_usd=2 WHERE id=?2",
            params![day(NOON), mission.id]).unwrap();
        usage(&f, launch, "one", 4.5, NOON);
        f.at(NOON, advance);
        assert_eq!(f.mission("Growth").spent_today_usd, 3.5);
    }

    #[test]
    fn utc_rollover_skips_over_budget_while_staying_active_and_resumes_next_day() {
        let f = Fixture::new(&["Chief", "Growth"]);
        let launch = &f.sessions[1].1;
        person(&f, "Growth", "Check sources", Options { daily_budget_usd: Some(5.0), wake_mode: Some(WakeMode::SelfTimer), ..Options::default() });
        let midnight = (NOON / BOT_CHANGE_MS + 1) * BOT_CHANGE_MS;
        usage(&f, launch, "one", 5.0, midnight - 2 * MINUTE);
        assert_eq!(f.at(midnight - 2 * MINUTE, advance), 0);
        let capped = f.mission("Growth");
        assert_eq!((capped.state.as_str(), capped.pause.as_deref()), ("active", None));
        assert_eq!(capped.next_ms, midnight);
        assert!(!f.at(midnight - MINUTE, |ctx| needs_capacity(ctx.db, ctx.now)));
        usage(&f, launch, "one", 9.0, midnight - MINUTE);
        assert_eq!(f.mission("Growth").spent_today_usd, 9.0);
        usage(&f, launch, "one", 9.5, midnight);
        assert_eq!(f.at(midnight, advance), 1);
        assert_eq!(f.mission("Growth").spent_today_usd, 0.5);
    }

    #[test]
    fn daily_budget_cap_stays_active_and_raising_budget_wakes_same_day() {
        let f = Fixture::new(&["Growth"]);
        let bot = f.bot("Growth");
        person(&f, "Growth", "Check sources", Options { daily_budget_usd: Some(2.0), ..Options::default() });
        usage(&f, &f.sessions[0].1, "one", 2.0, NOON);
        assert_eq!(f.at(NOON, advance), 0);
        let capped = f.mission("Growth");
        assert_eq!((capped.state.as_str(), capped.pause.as_deref(), capped.running), ("active", None, false));
        let notices = lines(&f.history, "Growth", "notice").len();
        assert_eq!(notices, 1);
        // Repeat ticks on the same day do not spam duplicate budget notices or wake.
        assert_eq!(f.at(NOON + HOUR, advance), 0);
        assert_eq!(lines(&f.history, "Growth", "notice").len(), notices);
        // Legacy resume on a manually-seeded paused row unpauses to active (never sets pause='budget'),
        // while the daily cap still skips wakes until budget is raised or UTC rolls over.
        f.history.db().unwrap().execute("UPDATE bot_missions SET state='paused',pause='silent',missed=3 WHERE bot=?1",
            [&bot.id]).unwrap();
        let unpaused = f.at(NOON + HOUR, |ctx| resume(ctx, &bot.id)).unwrap();
        assert_eq!((unpaused.state.as_str(), unpaused.pause.as_deref(), unpaused.missed), ("active", None, 0));
        assert_eq!(f.at(NOON + HOUR, advance), 0);
        assert_eq!(f.mission("Growth").state, "active");
        // Raising the budget lets the mission run immediately on the same UTC day.
        let raised = person(&f, "Growth", "Check sources", Options { daily_budget_usd: Some(3.0), ..Options::default() });
        assert_eq!((raised.state.as_str(), raised.pause.as_deref()), ("active", None));
        assert_eq!(f.at(NOON + HOUR, advance), 1);
    }

    #[test]
    fn planting_a_chief_mission_records_the_reason_and_alerts_the_person_once() {
        let f = Fixture::new(&["Chief", "Growth"]);
        let chief = f.bot("Chief");
        let target = f.bot("Growth");
        f.at(NOON, |ctx| plant(ctx, &target, &chief.id, "Find sources", " ")).unwrap_err();
        for _ in 0..2 {
            f.at(NOON, |ctx| plant(ctx, &target, &chief.id, "Find sources", "Claims need evidence")).unwrap();
        }
        let mission_id = f.mission("Growth").id;
        let log = journal(&f.history.db().unwrap(), mission_id, 10).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].kind, "changed");
        assert!(log[0].text.contains("Chief (chief of staff)") && log[0].text.contains("Claims need evidence"));
        let notices = lines(&f.history, "Growth", "notice");
        assert_eq!(notices.len(), 1);
        assert!(notices[0].2 && notices[0].1.contains("Chief (chief of staff)") && notices[0].1.contains("Claims need evidence"));
    }

    #[test]
    fn sleeping_holds_untyped_mission_cycles() {
        let f = Fixture::new(&["Owner"]);
        let bot = f.bot("Owner");
        let mission = person(&f, "Owner", "Check sources", Options::default());
        assert_eq!(f.at(NOON, advance), 1);
        f.at(NOON, |ctx| testing::set_sleeping(ctx.db, &bot, true, ctx.now));
        assert!(pending(&f.history).is_empty());
        assert_eq!(f.at(NOON, advance), 0);
        assert_eq!(f.mission("Owner").id, mission.id);
        f.at(NOON, |ctx| testing::set_sleeping(ctx.db, &bot, false, ctx.now));
        assert_eq!(f.at(NOON, advance), 1);
    }

    #[test]
    fn initiative_controls_bot_missions_and_holds_cycles_across_switch_changes() {
        let f = Fixture::new(&["Chief", "Growth"]);
        let toggle = |name, on| {
            let wanted = crate::bots::Registration { id: testing::id_of(name), takes_initiative: Some(on), ..Default::default() };
            f.at(NOON, |ctx| crate::bots::register(ctx.db, &wanted, ctx.now)).unwrap().0
        };
        let chief = toggle("Chief", false);
        let growth = toggle("Growth", false);
        assert!(f.at(NOON, |ctx| set_by_bot(ctx, &growth, "Check claims", "Verify", None)).is_err());
        person(&f, "Growth", "Check claims", self_timer());
        assert_eq!(f.at(NOON, advance), 0);
        toggle("Growth", true);
        assert!(f.at(NOON, |ctx| set_by_bot(ctx, &chief, "Find sources", "Verify", Some("Growth"))).is_err());
        let chief = toggle("Chief", true);
        f.at(NOON, |ctx| set_by_bot(ctx, &chief, "Find sources", "Verify", Some("Growth"))).unwrap();
        assert_eq!(f.at(NOON, advance), 1);
        toggle("Growth", false);
        assert!(pending(&f.history).is_empty());
        assert_eq!(f.at(NOON, overdue), 0);
        assert_eq!(f.mission("Growth").missed, 0);
        assert!(f.at(NOON, |ctx| set_by_bot(ctx, &chief, "Publish", "Ready", Some("Growth"))).is_err());
        toggle("Growth", true);
        assert_eq!(f.at(NOON, advance), 1);
    }

    #[test]
    fn mixed_person_and_cycle_turns_are_unread_and_never_a_false_miss() {
        for person_last in [false, true] {
            for reports in [false, true] {
                let f = Fixture::new(&["Growth"]);
                person(&f, "Growth", "Check claims", Options::default());
                assert_eq!(f.at(NOON, advance), 1);
                let steer = || {
                    let (id, _) = f.history.start_task("core", &f.sessions[0].2, "What did you find?", None, false, &[]).unwrap();
                    f.history.finish(id, crate::history::State::Sent, None, None).unwrap();
                };
                if !person_last { steer(); }
                let (_, token) = f.typed("Growth", NOON);
                if person_last { steer(); }
                let mut answer = "I found a source.".to_owned();
                if reports { answer.push_str(&format!(r#"
{{"cycle":"{token}","outcome":"progress","did":"Verified the source"}}"#)); }
                f.replies("Growth", NOON + MINUTE, &answer);
                let entries = rules::entries(&f.history.db().unwrap(), &rules::Lines { kind: Some("said"), after: Some(0), limit: 10, ..Default::default() }).unwrap();
                assert_eq!(entries.len(), 1);
                assert!(entries[0].unread && entries[0].notify && entries[0].code.is_none());
                assert_eq!(entries[0].text, "I found a source.");
                assert_eq!(f.at(NOON + 2 * HOUR, overdue), 0);
                let mission = f.mission("Growth");
                assert_eq!((mission.missed, mission.running), (0, false));
                assert_eq!(mission.detail == "Verified the source", reports);
            }
        }
    }

    fn set_(ctx: &Ctx<'_>, bot: &Bot, objective: &str, options: Options) -> rusqlite::Result<Mission> {
        Ok(set(ctx, bot, objective, &options, Author::Person)?.unwrap())
    }

    #[test]
    fn the_tool_report_and_notes_reach_the_journal_and_the_weekly_report_is_marked() {
        let f = Fixture::new(&["Growth"]);
        let bot = f.bot("Growth");
        person(&f, "Growth", "Make the app known", Options::default());
        assert_eq!(f.at(NOON, |ctx| note(ctx, &bot, "The person prefers Polish media")).unwrap(), "Kept in the mission journal. Every later cycle reads it.");
        assert_eq!(f.at(NOON, advance), 1);
        let (text, token) = f.typed("Growth", NOON);
        assert!(text.contains("note: The person prefers Polish media") && !text.contains("The weekly report is due"));
        let wrong = f.at(NOON, |ctx| report_direct(ctx, &bot, "{\"cycle\":\"nope\",\"outcome\":\"progress\",\"did\":\"x\"}"));
        assert!(wrong.unwrap_err().starts_with("Cycle token mismatch."));
        let recorded = f.at(NOON + MINUTE, |ctx| report_direct(ctx, &bot, &format!("{{\"cycle\":\"{token}\",\"outcome\":\"complete\",\"did\":\"Pitched 3 journalists\"}}")));
        assert!(recorded.unwrap().starts_with("Recorded the report for mission cycle 1."));
        // The prose that follows the tool call is shown; it does not count as another report or a miss.
        f.replies("Growth", NOON + 2 * MINUTE, "Pitched three journalists.");
        let after = f.mission("Growth");
        assert_eq!((after.missed, after.stalls, after.detail.as_str()), (0, 0, "Pitched 3 journalists"));
        assert!(f.at(NOON + 2 * MINUTE, |ctx| status_text(ctx, &bot)).contains("- [cycle 1, "));

        // A week on, the cycle asks for the weekly report, and its reply alerts the person.
        let week = NOON + REPORT_MS + HOUR;
        assert_eq!(f.at(week, advance), 1);
        let (text, token) = f.typed("Growth", week);
        assert!(text.contains("The weekly report is due."));
        f.replies("Growth", week + MINUTE, &format!("This week: 3 pitches, 1 article.\n{{\"cycle\":\"{token}\",\"outcome\":\"progress\",\"did\":\"Wrote the weekly report\"}}"));
        assert_eq!(lines(&f.history, "Growth", "said").last().unwrap(), &(Some("mission".into()), "This week: 3 pitches, 1 article.".into(), true));
        assert_eq!(f.mission("Growth").report_due_ms, week + MINUTE + REPORT_MS);
    }

    #[test]
    fn migration_v156_sets_workers_main_directed_activates_main_and_preserves_journals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.sqlite3");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.pragma_update(None, "foreign_keys", true).unwrap();
        // Run all migrations up to v155 (before migrate-mission-hybrid.sql).
        let scripts = crate::history::migrations();
        let target_before = 155;
        for script in scripts {
            let ver = crate::history::declared_version(script).unwrap();
            if ver <= target_before {
                db.execute_batch(script).unwrap();
            }
        }
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, usize>(0)).unwrap(),
            target_before
        );
        // Seed Jarvis (main, paused 'silent' with missed=3) and NetROAS / Growth (workers, active 4h missions + journal rows).
        db.execute_batch(
            "INSERT INTO bots (id,name,agent_name,main,template,model,instructions,takes_initiative,sleeping,created_ms,updated_ms)
             VALUES
               ('jarvis-id','Jarvis','Jarvis',1,'codex','m','',1,0,1000,1000),
               ('netroas-id','NetROAS','NetROAS',0,'codex','m','',1,0,1000,1000),
               ('growth-id','Growth','Growth',0,'codex','m','',1,0,1000,1000);
             INSERT INTO bot_missions (id,bot,objective,state,pause,interval_seconds,next_ms,missed,report_due_ms,created_ms,updated_ms)
             VALUES
               (1,'jarvis-id','Coordinate fleet','paused','silent',14400,1000,3,900000,1000,1000),
               (2,'netroas-id','Optimize paid ads','active',NULL,14400,1000,0,900000,1000,1000),
               (3,'growth-id','Grow organic signups','active',NULL,14400,1000,0,900000,1000,1000);
             INSERT INTO bot_mission_log (mission,cycle,kind,text,at_ms)
             VALUES
               (2,1,'did','Audited campaigns',2000),
               (3,1,'learned','SEO drives trials',2000);",
        )
        .unwrap();

        // Run full migration to v156.
        crate::history::migrate(&db, None).unwrap();
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, usize>(0)).unwrap(),
            crate::history::latest_version()
        );

        let jarvis = latest(&db, "jarvis-id", NOON).unwrap().unwrap();
        assert_eq!(jarvis.wake_mode, WakeMode::SelfTimer);
        assert_eq!(jarvis.state, "active", "main bot heartbeat activates upon cutover");
        assert_eq!(jarvis.pause, None);
        assert_eq!(jarvis.missed, 0, "activating main bot mission must reset missed=0");
        assert_eq!(jarvis.objective, "Coordinate fleet");

        for (id, expected_obj) in [("netroas-id", "Optimize paid ads"), ("growth-id", "Grow organic signups")] {
            let m = latest(&db, id, NOON).unwrap().unwrap();
            assert_eq!(m.wake_mode, WakeMode::MainDirected);
            assert_eq!(m.state, "active");
            assert_eq!(m.objective, expected_obj);
            assert_eq!(m.consecutive_low_value, 0);
            assert_eq!(m.backoff_until_ms, None);
            assert_eq!(m.last_cycle_value, None);
        }
        // Existing journal rows are preserved, and skipped_all_quiet is allowed.
        assert_eq!(journal(&db, 2, 10).unwrap().len(), 1);
        assert_eq!(journal(&db, 3, 10).unwrap().len(), 1);
        db.execute(
            "INSERT INTO bot_mission_log (mission,cycle,kind,text,at_ms) VALUES (1,0,'skipped_all_quiet','All quiet',3000)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn worker_main_directed_never_self_wakes_and_main_respects_waking_hours_and_urgent_override() {
        let f = Fixture::new(&["Jarvis", "Worker", "Standalone"]);
        let jarvis_m = person(&f, "Jarvis", "Lead fleet", Options::default());
        let worker_m = person(&f, "Worker", "Ship tasks", Options::default());
        let standalone_m = person(&f, "Standalone", "Poll feeds", self_timer());
        assert_eq!(jarvis_m.wake_mode, WakeMode::SelfTimer);
        assert_eq!(worker_m.wake_mode, WakeMode::MainDirected);
        assert_eq!(standalone_m.wake_mode, WakeMode::SelfTimer);

        // Overnight at 02:00 UTC (NOON is 12:00 UTC -> +14h is 02:00 UTC next day).
        let overnight = NOON + 14 * HOUR;
        assert!(!in_waking_hours(overnight, chrono_tz::UTC));
        // Stop Standalone so only Jarvis and Worker are active.
        f.at(NOON, |ctx| stop(ctx, &testing::id_of("Standalone")));
        f.history
            .db()
            .unwrap()
            .execute("UPDATE bot_missions SET next_ms=?1", [overnight])
            .unwrap();
        // Overnight without urgent work: Jarvis defers to 07:00 UTC, Worker never self-wakes (0 tokens).
        assert_eq!(f.at(overnight, advance), 0);
        assert!(!f.mission("Jarvis").running);
        assert!(!f.mission("Worker").running);
        assert!(pending(&f.history).is_empty());
        let expected_7am = overnight + 5 * HOUR;
        assert_eq!(f.mission("Jarvis").next_ms, expected_7am);

        // Urgent P0 todo overrides overnight quiet hours when due.
        let worker_id = testing::id_of("Worker");
        let item = super::super::todos::Placement::default().into_item("P0 prod outage".into(), None, None);
        super::super::todos::create_one(&f.history.db().unwrap(), &worker_id, item, "user", overnight, None)
            .unwrap()
            .unwrap();
        f.history
            .db()
            .unwrap()
            .execute("UPDATE bot_missions SET next_ms=?1 WHERE bot=?2", params![overnight, testing::id_of("Jarvis")])
            .unwrap();
        assert_eq!(f.at(overnight, advance), 1);
        assert!(f.mission("Jarvis").running);
        assert!(!f.mission("Worker").running, "main_directed worker still does not blind-timer wake");
    }

    #[test]
    fn deterministic_auto_backoff_progresses_12h_24h_72h_and_resets_on_productive() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let jarvis = f.bot("Jarvis");
        let worker = f.bot("Worker");
        person(&f, "Worker", "Grow pipeline", Options::default());

        let wake_and_report = |now: i64, value: Option<&str>, outcome: &str| {
            f.at(now, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Check pipeline"), false, &[]))
                .unwrap();
            let (_, token) = f.typed("Worker", now);
            let val_field = value.map_or(String::new(), |v| format!(r#","value":"{v}""#));
            let json = format!(r#"{{"cycle":"{token}","outcome":"{outcome}"{val_field},"did":"Cycle work"}}"#);
            f.at(now + MINUTE, |ctx| report_direct(ctx, &worker, &json)).unwrap();
        };

        // 1st low-value (no_op) -> 12h backoff.
        let t1 = NOON;
        wake_and_report(t1, Some("no_op"), "no_progress");
        let m1 = f.mission("Worker");
        assert_eq!(m1.last_cycle_value, Some(CycleValue::NoOp));
        assert_eq!(m1.consecutive_low_value, 1);
        assert_eq!(m1.backoff_until_ms, Some(t1 + MINUTE + 12 * HOUR));

        // 2nd consecutive low-value (blocked) -> 24h backoff.
        let t2 = t1 + 13 * HOUR;
        wake_and_report(t2, Some("blocked"), "blocked");
        let m2 = f.mission("Worker");
        assert_eq!(m2.last_cycle_value, Some(CycleValue::Blocked));
        assert_eq!(m2.consecutive_low_value, 2);
        assert_eq!(m2.backoff_until_ms, Some(t2 + MINUTE + 24 * HOUR));

        // 3rd consecutive low-value (no_op) -> 72h backoff.
        let t3 = t2 + 25 * HOUR;
        wake_and_report(t3, Some("no_op"), "no_progress");
        let m3 = f.mission("Worker");
        assert_eq!(m3.consecutive_low_value, 3);
        assert_eq!(m3.backoff_until_ms, Some(t3 + MINUTE + 72 * HOUR));

        // 4th consecutive low-value stays capped at 72h.
        let t4 = t3 + 73 * HOUR;
        wake_and_report(t4, Some("blocked"), "blocked");
        let m4 = f.mission("Worker");
        assert_eq!(m4.consecutive_low_value, 4);
        assert_eq!(m4.backoff_until_ms, Some(t4 + MINUTE + 72 * HOUR));

        // Productive cycle (or omitted value default) resets consecutive_low_value=0 and backoff_until_ms=None.
        let t5 = t4 + 73 * HOUR;
        wake_and_report(t5, Some("productive"), "progress");
        let m5 = f.mission("Worker");
        assert_eq!(m5.last_cycle_value, Some(CycleValue::Productive));
        assert_eq!(m5.consecutive_low_value, 0);
        assert_eq!(m5.backoff_until_ms, None);

        // Omitted value defaults to productive for backward compatibility.
        let t6 = t5 + 5 * HOUR;
        wake_and_report(t6, None, "progress");
        let m6 = f.mission("Worker");
        assert_eq!(m6.last_cycle_value, Some(CycleValue::Productive));
        assert_eq!(m6.consecutive_low_value, 0);
        assert_eq!(m6.backoff_until_ms, None);
    }

    #[test]
    fn instant_zero_token_backoff_reset_on_human_message_card_answer_trigger_and_ready_todo() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let worker = f.bot("Worker");
        person(&f, "Worker", "Run outreach", self_timer());

        let put_in_backoff = || {
            f.history
                .db()
                .unwrap()
                .execute(
                    "UPDATE bot_missions SET last_cycle_value='no_op', consecutive_low_value=2, backoff_until_ms=?1 WHERE bot=?2",
                    params![NOON + 24 * HOUR, worker.id],
                )
                .unwrap();
            assert_eq!(f.mission("Worker").consecutive_low_value, 2);
            assert!(f.mission("Worker").backoff_until_ms.is_some());
            // While backed off, self-timer does NOT wake.
            assert_eq!(f.at(NOON + 5 * HOUR, advance), 0);
        };

        // 1. Human message (enqueue_person_pending) resets backoff instantly.
        put_in_backoff();
        let (_, _, ref worker_term) = f.sessions[1];
        let (task_id, _) = f.history.start_task("core", worker_term, "Hey Worker, check this", None, false, &[]).unwrap();
        f.history.enqueue_person_pending(Some(&worker.id), "core", worker_term, task_id, "Hey Worker, check this").unwrap();
        assert_eq!(f.mission("Worker").consecutive_low_value, 0);
        assert_eq!(f.mission("Worker").backoff_until_ms, None);

        // 2. Answering one of the bot's open bot_cards resets backoff instantly.
        put_in_backoff();
        {
            let db = f.history.db().unwrap();
            db.execute(
                "INSERT INTO bot_cards (bot,launch_key,reply,card,kind,question,posted_ms,state,created_ms)
                 VALUES (?1,?2,900,0,'choice','Approve spend?',?3,'open',?3)",
                params![worker.id, f.sessions[1].1, NOON],
            )
            .unwrap();
            assert!(super::super::card_life::close_choice(&db, NOON + HOUR, &worker.id, 900, "answered", None).unwrap());
        }
        assert_eq!(f.mission("Worker").consecutive_low_value, 0);
        assert_eq!(f.mission("Worker").backoff_until_ms, None);

        // 3. Server trigger firing resets backoff instantly.
        put_in_backoff();
        let trigger_id = {
            let db = f.history.db().unwrap();
            let req = crate::triggers::CreateTrigger {
                name: "Webhook".into(),
                owner_bot: worker.id.clone(),
                source_kind: "webhook".into(),
                config_json: "{}".into(),
                remediation_scope: Some("investigate_only".into()),
                poll_interval_secs: None,
                cooldown_secs: Some(60),
                max_consecutive_failures: None,
                daily_action_cap: Some(10),
                webhook_secret: None,
            };
            let (trigger, _) = crate::triggers::create(&db, &req, NOON).unwrap().unwrap();
            trigger.id
        };
        f.at(NOON + HOUR, |ctx| {
            crate::triggers::fire_webhook_for_test(ctx, trigger_id, "dedupe-1", "normal", "Order received")
        });
        assert_eq!(f.mission("Worker").consecutive_low_value, 0);
        assert_eq!(f.mission("Worker").backoff_until_ms, None);

        // 4a. Creating a new ready Todo resets backoff instantly.
        put_in_backoff();
        let ready = super::super::todos::Placement::default().into_item("Ship report".into(), None, None);
        let blocker = super::super::todos::create_one(&f.history.db().unwrap(), &worker.id, ready, "user", NOON + HOUR, None)
            .unwrap()
            .unwrap();
        assert_eq!(f.mission("Worker").consecutive_low_value, 0);
        assert_eq!(f.mission("Worker").backoff_until_ms, None);

        // 4b. Creating a blocked Todo does NOT reset backoff, but completing its blocker unblocks it and DOES reset backoff!
        put_in_backoff();
        let blocked_item = super::super::todos::Placement {
            depends_on: vec![blocker.id],
            ..Default::default()
        }
        .into_item("Follow-up after report".into(), None, None);
        let _child = super::super::todos::create_one(&f.history.db().unwrap(), &worker.id, blocked_item, "user", NOON + 2 * HOUR, None)
            .unwrap()
            .unwrap();
        assert_eq!(f.mission("Worker").consecutive_low_value, 2, "blocked todo alone must not clear backoff");
        super::super::todos::patch(
            &f.history.db().unwrap(),
            &worker.id,
            blocker.id,
            super::super::todos::TodoPatch { status: Some("done".into()), ..Default::default() },
            NOON + 3 * HOUR,
        )
        .unwrap()
        .unwrap();
        assert_eq!(f.mission("Worker").consecutive_low_value, 0, "unblocking a queued todo must clear backoff");
        assert_eq!(f.mission("Worker").backoff_until_ms, None);
    }

    #[test]
    fn fleet_digest_stays_under_2kb_and_all_quiet_gate_skips_jarvis_with_zero_tokens() {
        let f = Fixture::new(&["Jarvis", "BackedOff", "BlockedCard", "Sleeping", "CardPlusTodo"]);
        let jarvis = f.bot("Jarvis");
        person(&f, "Jarvis", "Coordinate team", Options::default());
        for name in ["BackedOff", "BlockedCard", "Sleeping", "CardPlusTodo"] {
            person(&f, name, "Worker objective", Options::default());
        }
        // Put BackedOff into 12h backoff, BlockedCard with open person card & 0 todos, Sleeping to sleep,
        // and CardPlusTodo with open card AND 1 ready todo (eligible!).
        let sleeping = f.bot("Sleeping");
        {
            let db = f.history.db().unwrap();
            db.execute(
                "UPDATE bot_missions SET last_cycle_value='no_op', consecutive_low_value=1, backoff_until_ms=?1, next_step=?2 WHERE bot=?3",
                params![NOON + 12 * HOUR, "x".repeat(200), testing::id_of("BackedOff")],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_cards (bot,launch_key,reply,card,kind,question,posted_ms,state,created_ms)
                 VALUES (?1,'k1',10,0,'choice','Wait?',?2,'open',?2),
                        (?3,'k2',11,0,'choice','Wait2?',?2,'open',?2)",
                params![testing::id_of("BlockedCard"), NOON, testing::id_of("CardPlusTodo")],
            )
            .unwrap();
            testing::set_sleeping(&db, &sleeping, true, NOON).unwrap();
            let todo = super::super::todos::Placement::default().into_item("Unblocked task".into(), None, None);
            super::super::todos::create_one(&db, &testing::id_of("CardPlusTodo"), todo, "user", NOON, None)
                .unwrap()
                .unwrap();
        }

        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis.id, NOON + HOUR).unwrap();
        assert!(digest.text.len() < 2048, "digest must be <2 KB, got {}", digest.text.len());
        assert_eq!(digest.eligible_count, 1);
        let by_name = |n: &str| digest.entries.iter().find(|e| e.bot == n).unwrap();
        assert!(by_name("BackedOff").skip_recommended && !by_name("BackedOff").eligible);
        assert!(by_name("BackedOff").next_step.chars().count() <= 120);
        assert!(by_name("BlockedCard").skip_recommended && !by_name("BlockedCard").eligible);
        assert!(by_name("Sleeping").skip_recommended && !by_name("Sleeping").eligible);
        assert!(by_name("CardPlusTodo").eligible && !by_name("CardPlusTodo").skip_recommended);
        assert_eq!(by_name("CardPlusTodo").ready_todos, 1);
        assert_eq!(by_name("CardPlusTodo").open_person_cards, 1);

        // Now mark CardPlusTodo's todo done -> ZERO eligible bots, ZERO Jarvis ready todos -> all-quiet skip!
        {
            let db = f.history.db().unwrap();
            db.execute("UPDATE bot_todos SET status='done' WHERE bot=?1", [testing::id_of("CardPlusTodo")]).unwrap();
        }
        assert_eq!(f.at(NOON + HOUR, advance), 0, "0-token all-quiet skip gate must skip waking Jarvis");
        assert!(!f.mission("Jarvis").running);
        assert!(pending(&f.history).is_empty());
        let jarvis_mission_id = f.mission("Jarvis").id;
        let log_entries = journal(&f.history.db().unwrap(), jarvis_mission_id, 10).unwrap();
        assert_eq!(log_entries.last().unwrap().kind, "skipped_all_quiet");
        assert_eq!(f.mission("Jarvis").next_ms, NOON + HOUR + DEFAULT_INTERVAL * 1_000);

        // Add a ready Todo on Jarvis itself -> even with 0 eligible workers, Jarvis wakes!
        let j_todo = super::super::todos::Placement::default().into_item("Review weekly priorities".into(), None, None);
        super::super::todos::create_one(&f.history.db().unwrap(), &jarvis.id, j_todo, "user", NOON + 6 * HOUR, None)
            .unwrap()
            .unwrap();
        assert_eq!(f.at(NOON + 6 * HOUR, advance), 1);
        let (prompt, _) = f.typed("Jarvis", NOON + 6 * HOUR);
        assert!(prompt.contains("Fleet Mission Digest"), "{prompt}");
        assert!(prompt.contains("mission_wake"), "{prompt}");
        assert!(prompt.contains("skip_recommended"), "{prompt}");

        // Scale test: 35 active worker bots with 120-char UTF-8 next_steps stay strictly < 3 KB.
        let many: Vec<String> = std::iter::once("Main".to_owned()).chain((0..35).map(|i| format!("Worker{i:02}"))).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let big = Fixture::new(&refs);
        for name in &refs[1..] {
            person(&big, name, "Mission", Options::default());
            big.history.db().unwrap().execute(
                "UPDATE bot_missions SET next_step=?1 WHERE bot=?2",
                params!["ż".repeat(140), testing::id_of(name)],
            ).unwrap();
        }
        let big_digest = fleet_digest(&big.history.db().unwrap(), &testing::id_of("Main"), NOON).unwrap();
        assert!(big_digest.text.len() < 3072, "35-bot digest was {} bytes", big_digest.text.len());
        assert_eq!(big_digest.eligible_count, 35);
    }

    #[test]
    fn mission_wake_is_main_bot_only_and_tracks_focus_and_cycle_value() {
        let f = Fixture::new(&["Jarvis", "Alpha", "Beta"]);
        let (jarvis, alpha, _beta) = (f.bot("Jarvis"), f.bot("Alpha"), f.bot("Beta"));
        person(&f, "Alpha", "Build feature", Options::default());
        person(&f, "Beta", "Write docs", Options::default());

        // Non-main bot is rejected.
        let denied = f.at(NOON, |ctx| wake_by_chief(ctx, &alpha, "Beta", Some("Update API docs"), false, &[]));
        assert!(denied.unwrap_err().starts_with("Only the chief of staff"));
        assert!(!f.mission("Beta").running);

        // Main bot waking itself is rejected.
        let self_wake = f.at(NOON, |ctx| wake_by_chief(ctx, &jarvis, "Jarvis", None, false, &[]));
        assert!(self_wake.is_err());

        // Main bot wakes Alpha with targeted focus -> cycle++, prompt contains focus, signal logged.
        let woke = f.at(NOON, |ctx| wake_by_chief(ctx, &jarvis, "alpha", Some("Ship PR #42 first"), false, &[])).unwrap();
        assert!(woke.contains("Woke Alpha for mission cycle 1") && woke.contains("Ship PR #42 first"), "{woke}");
        let m = f.mission("Alpha");
        assert_eq!((m.cycle, m.running, m.wake_mode), (1, true, WakeMode::MainDirected));

        // Duplicate wake while cycle is running is rejected.
        let dup = f.at(NOON + MINUTE, |ctx| wake_by_chief(ctx, &jarvis, "Alpha", None, false, &[]));
        assert!(dup.unwrap_err().contains("already working on mission cycle 1"));

        let (typed_prompt, token) = f.typed("Alpha", NOON);
        assert!(typed_prompt.contains("Targeted focus from the chief of staff for this cycle: Ship PR #42 first"), "{typed_prompt}");
        assert!(typed_prompt.contains(r#""value":"productive|blocked|no_op""#), "{typed_prompt}");

        // Alpha reports no_op via mission_report -> backoff set to 12h and exposed in board + JSON.
        let report_msg = f
            .at(NOON + 2 * MINUTE, |ctx| {
                report_direct(ctx, &alpha, &format!(r#"{{"cycle":"{token}","outcome":"no_progress","value":"no_op","did":"Checked PR #42; still awaiting CI"}}"#))
            })
            .unwrap();
        assert!(report_msg.contains("Backoff until"), "{report_msg}");
        let settled = f.mission("Alpha");
        assert_eq!((settled.running, settled.last_cycle_value, settled.consecutive_low_value), (false, Some(CycleValue::NoOp), 1));
        assert_eq!(settled.backoff_until_ms, Some(NOON + 2 * MINUTE + 12 * HOUR));

        // mission_board and serialized JSON expose wake_mode, last_cycle_value, and backoff_until.
        let board_text = board(&f.history.db().unwrap(), Some(&jarvis.id), NOON + HOUR, chrono_tz::UTC, 12_000).unwrap();
        assert!(board_text.contains("main_directed") && board_text.contains("value: no_op (1x)") && board_text.contains("backoff until"), "{board_text}");
        let serialized = serde_json::to_value(&settled).unwrap();
        assert_eq!(serialized["wake_mode"], "main_directed");
        assert_eq!(serialized["last_cycle_value"], "no_op");
        assert_eq!(serialized["consecutive_low_value"], 1);
        assert_eq!(serialized["backoff_until_ms"], NOON + 2 * MINUTE + 12 * HOUR);
    }

    #[test]
    fn stale_todos_detection_respects_24h_6h_active_helpers_and_active_handoffs() {
        let f = Fixture::new(&["Jarvis", "QueuedBot", "InProgBot", "HelperBot", "HandoffBot"]);
        let jarvis = f.bot("Jarvis");
        for name in ["QueuedBot", "InProgBot", "HelperBot", "HandoffBot"] {
            person(&f, name, "Ship work", Options::default());
        }
        let now = NOON + 48 * HOUR;
        {
            let db = f.history.db().unwrap();
            let mk_todo = |bot_name: &str, title: &str, status: &str, age_hours: i64| {
                let updated = now - age_hours * HOUR;
                db.execute(
                    "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, 'bot', ?4, ?4)",
                    params![testing::id_of(bot_name), title, status, updated],
                )
                .unwrap();
            };
            // QueuedBot: one fresh queued (12h) and one stale queued (30h).
            mk_todo("QueuedBot", "Fresh queued", "queued", 12);
            mk_todo("QueuedBot", "Stale queued 30h", "queued", 30);
            // One that waits is neither open work nor stale, however old it is.
            mk_todo("QueuedBot", "P0 waits for Alice 90h", "queued", 90);
            db.execute(
                "INSERT INTO bot_todo_waits(todo_id, what, next_text, next_ms, since_ms)
                 VALUES (last_insert_rowid(), 'Alice', '2099-01-01', ?1, ?2)",
                params![now + HOUR, now - 90 * HOUR],
            )
            .unwrap();

            // InProgBot: one fresh in_progress (4h) and one stale in_progress (8h, no helper/handoff).
            mk_todo("InProgBot", "Fresh in_progress", "in_progress", 4);
            mk_todo("InProgBot", "Stuck in_progress 8h", "in_progress", 8);

            // HelperBot: in_progress 8h WITH an active helper -> must NOT be flagged stale!
            mk_todo("HelperBot", "Working via helper", "in_progress", 8);
            let helper_parent_key = f.sessions[3].1.clone();
            db.execute(
                "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key, parent_bot_id)
                 VALUES ('core', 'h1', 100, 'helper-1', 'task', 'sent', 'run helper', ?1, 'helper-key-1', ?2)",
                params![now - HOUR, testing::id_of("HelperBot")],
            )
            .unwrap();
            let helper_launch: i64 = db.last_insert_rowid();
            db.execute(
                "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
                 VALUES (?1, ?2, 'fix-it', 'medium', 'codex', 'm')",
                params![helper_launch, helper_parent_key],
            )
            .unwrap();

            // HandoffBot: in_progress 8h WITH an active handoff -> must NOT be flagged stale!
            mk_todo("HandoffBot", "Waiting on handoff", "in_progress", 8);
            db.execute(
                "INSERT INTO bot_work (started_by, owner, origin, chain, state, started_ms)
                 VALUES (?1, ?2, 'bot', ?1, 'open', ?3)",
                params![testing::id_of("HandoffBot"), testing::id_of("QueuedBot"), now - HOUR],
            )
            .unwrap();
            let work_id: i64 = db.last_insert_rowid();
            db.execute(
                "INSERT INTO bot_messages (work, kind, sender, receiver, text, sent_ms, state, deadline_ms)
                 VALUES (?1, 'handoff', ?2, ?3, 'Please run deploy', ?4, 'accepted', ?5)",
                params![work_id, testing::id_of("HandoffBot"), testing::id_of("QueuedBot"), now - HOUR, now + 4 * HOUR],
            )
            .unwrap();
        }

        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis.id, now).unwrap();
        assert!(digest.text.len() < 2048);
        let entry = |name: &str| digest.entries.iter().find(|e| e.bot == name).unwrap();

        let q = entry("QueuedBot");
        assert_eq!(q.stale_todos, 1);
        assert_eq!(q.stale_oldest_hours, Some(30.0));
        assert_eq!(q.top_stale_todo.as_deref(), Some("Stale queued 30h"));
        assert!(q.cleanup_due);

        let ip = entry("InProgBot");
        assert_eq!(ip.stale_todos, 1);
        assert_eq!(ip.stale_oldest_hours, Some(8.0));
        assert_eq!(ip.top_stale_todo.as_deref(), Some("Stuck in_progress 8h"));
        assert!(ip.cleanup_due);

        let hb = entry("HelperBot");
        assert_eq!(hb.stale_todos, 0, "active helper exempts >6h in_progress from stale");
        assert!(!hb.cleanup_due);

        let ho = entry("HandoffBot");
        assert_eq!(ho.stale_todos, 0, "active handoff exempts >6h in_progress from stale");
        assert!(!ho.cleanup_due);

        // Once the helper finishes and the handoff closes, both 8h in_progress todos become stale!
        {
            let db = f.history.db().unwrap();
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, helper_launch, created_ms, updated_ms)
                 SELECT ?1, 'helper', 'done', 'helper', launch, ?2, ?2 FROM helpers LIMIT 1",
                params![testing::id_of("HelperBot"), now],
            )
            .unwrap();
            db.execute("UPDATE bot_messages SET state='answered' WHERE kind='handoff'", []).unwrap();
        }
        let digest2 = fleet_digest(&f.history.db().unwrap(), &jarvis.id, now).unwrap();
        assert_eq!(digest2.entries.iter().find(|e| e.bot == "HelperBot").unwrap().stale_todos, 1);
        assert_eq!(digest2.entries.iter().find(|e| e.bot == "HandoffBot").unwrap().stale_todos, 1);

        // Even with an active handoff, an untouched >24h in_progress todo is still flagged stale.
        {
            let db = f.history.db().unwrap();
            db.execute("UPDATE bot_messages SET state='accepted' WHERE kind='handoff'", []).unwrap();
            db.execute(
                "UPDATE bot_todos SET updated_ms=?1 WHERE bot=?2 AND title='Waiting on handoff'",
                params![now - 26 * HOUR, testing::id_of("HandoffBot")],
            )
            .unwrap();
        }
        let digest3 = fleet_digest(&f.history.db().unwrap(), &jarvis.id, now).unwrap();
        let ho3 = digest3.entries.iter().find(|e| e.bot == "HandoffBot").unwrap();
        assert_eq!(ho3.stale_todos, 1);
        assert_eq!(ho3.stale_oldest_hours, Some(26.0));
        assert!(ho3.cleanup_due);
    }

    #[test]
    fn cleanup_due_bypasses_backoff_and_all_quiet_enforces_24h_cooldown_and_never_wakes_sleeping() {
        let f = Fixture::new(&["Jarvis", "BackedOffStale", "SleepingStale"]);
        let (jarvis, worker) = (f.bot("Jarvis"), f.bot("BackedOffStale"));
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(&f, "BackedOffStale", "Optimize ads", Options::default());
        person(&f, "SleepingStale", "Paused ops", Options::default());

        let t0 = NOON + 48 * HOUR; // 12:00 UTC (inside waking hours)
        let sleeper = f.bot("SleepingStale");
        {
            let db = f.history.db().unwrap();
            // Put BackedOffStale in 72h backoff + open person card (normally skip_recommended),
            // AND give it a 30h stale todo.
            db.execute(
                "UPDATE bot_missions SET last_cycle_value='no_op', consecutive_low_value=3, backoff_until_ms=?1 WHERE bot=?2",
                params![t0 + 72 * HOUR, testing::id_of("BackedOffStale")],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_cards (bot,launch_key,reply,card,kind,question,posted_ms,state,created_ms)
                 VALUES (?1,'k1',10,0,'choice','Pending?',?2,'open',?2)",
                params![testing::id_of("BackedOffStale"), t0 - HOUR],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Old campaign cleanup', 'queued', 'bot', ?2, ?2)",
                params![testing::id_of("BackedOffStale"), t0 - 30 * HOUR],
            )
            .unwrap();

            // Put SleepingStale to sleep AND give it a 40h stale todo.
            testing::set_sleeping(&db, &sleeper, true, t0).unwrap();
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Sleeper old todo', 'queued', 'bot', ?2, ?2)",
                params![testing::id_of("SleepingStale"), t0 - 40 * HOUR],
            )
            .unwrap();
            // Ensure Jarvis heartbeat is due at t0.
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![t0, jarvis.id],
            )
            .unwrap();
        }

        // Digest marks BackedOffStale eligible + cleanup_due despite 72h backoff,
        // and keeps SleepingStale skip_recommended + cleanup_due=false.
        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis.id, t0).unwrap();
        assert!(digest.text.len() < 2048);
        assert_eq!(digest.cleanup_due_count, 1);
        assert_eq!(digest.eligible_count, 1);
        let bo = digest.entries.iter().find(|e| e.bot == "BackedOffStale").unwrap();
        assert!(bo.cleanup_due && bo.eligible && !bo.skip_recommended);
        assert_eq!(bo.stale_todos, 1);
        assert!(digest.text.contains("cleanup_due") && digest.text.contains("stale:1(30.0h"), "{}", digest.text);
        let sl = digest.entries.iter().find(|e| e.bot == "SleepingStale").unwrap();
        assert!(!sl.cleanup_due && !sl.eligible && sl.skip_recommended);
        assert_eq!(sl.stale_todos, 1);

        // Jarvis heartbeat wakes because BackedOffStale is cleanup_due!
        assert_eq!(f.at(t0, advance), 1);
        let (jarvis_prompt, jarvis_tok) = f.typed("Jarvis", t0);
        assert!(jarvis_prompt.contains("cleanup_due") && jarvis_prompt.contains("--cleanup"), "{jarvis_prompt}");
        f.replies(
            "Jarvis",
            t0 + MINUTE,
            &format!(r#"{{"cycle":"{jarvis_tok}","outcome":"progress","value":"productive","did":"Nudged BackedOffStale"}}"#),
        );

        // Jarvis calls mission_wake --cleanup on SleepingStale -> rejected (never wake sleeping bots).
        let sleep_wake = f.at(t0 + MINUTE, |ctx| wake_by_chief(ctx, &jarvis, "SleepingStale", None, true, &[]));
        assert!(sleep_wake.unwrap_err().contains("sleeping"));

        // Jarvis calls mission_wake --cleanup on BackedOffStale -> stamps last_cleanup_nudge_ms and sends #45199/#45429 audit directive.
        let woke = f
            .at(t0 + MINUTE, |ctx| {
                wake_by_chief(ctx, &jarvis, "BackedOffStale", Some("Close finished items"), true, &[])
            })
            .unwrap();
        assert!(woke.contains("Cleanup audit requested"), "{woke}");
        assert_eq!(f.mission("BackedOffStale").last_cleanup_nudge_ms, Some(t0 + MINUTE));
        let (worker_prompt, worker_tok) = f.typed("BackedOffStale", t0 + MINUTE);
        assert!(
            worker_prompt.contains("Close finished items")
                && worker_prompt.contains("todo_done")
                && worker_prompt.contains("todo_dismiss")
                && worker_prompt.contains("#45199/#45429"),
            "{worker_prompt}"
        );
        // Worker finishes cycle with no_op (stays in backoff, stale todo still untouched).
        f.at(t0 + 2 * MINUTE, |ctx| {
            report_direct(
                ctx,
                &worker,
                &format!(r#"{{"cycle":"{worker_tok}","outcome":"no_progress","value":"no_op","did":"Deferred audit"}}"#),
            )
        })
        .unwrap();

        // Within 24h cooldown (e.g. +5h): cleanup_due is now false, BackedOffStale is back to skip_recommended,
        // and repeat `mission_wake --cleanup` is blocked by the 24h anti-spam cooldown!
        let t1 = t0 + 5 * HOUR;
        let digest_cool = fleet_digest(&f.history.db().unwrap(), &jarvis.id, t1).unwrap();
        assert_eq!(digest_cool.cleanup_due_count, 0);
        assert_eq!(digest_cool.eligible_count, 0);
        let bo_cool = digest_cool.entries.iter().find(|e| e.bot == "BackedOffStale").unwrap();
        assert!(!bo_cool.cleanup_due && !bo_cool.eligible && bo_cool.skip_recommended);
        assert_eq!(bo_cool.last_cleanup_nudge_ms, Some(t0 + MINUTE));
        let spam = f.at(t1, |ctx| wake_by_chief(ctx, &jarvis, "BackedOffStale", None, true, &[]));
        assert!(spam.unwrap_err().contains("already nudged for todo cleanup within the last 24 hours"));

        // All-quiet gate skips Jarvis with 0 tokens (SleepingStale's stale todo does NOT wake Jarvis!).
        f.history
            .db()
            .unwrap()
            .execute("UPDATE bot_missions SET next_ms=?1 WHERE bot=?2", params![t1, jarvis.id])
            .unwrap();
        assert_eq!(f.at(t1, advance), 0, "0-token all-quiet must skip when only sleeping or cooled-down stale bots exist");
        let jarvis_mission_id = f.mission("Jarvis").id;
        let log_entries = journal(&f.history.db().unwrap(), jarvis_mission_id, 10).unwrap();
        assert_eq!(log_entries.last().unwrap().kind, "skipped_all_quiet");

        // After 24h cooldown expires (t0 + 25h, 13:00 UTC), cleanup_due flips back to true and cleanup wake succeeds again!
        let t2 = t0 + 25 * HOUR;
        let digest_after = fleet_digest(&f.history.db().unwrap(), &jarvis.id, t2).unwrap();
        assert_eq!(digest_after.cleanup_due_count, 1);
        assert_eq!(digest_after.eligible_count, 1);
        assert!(f.at(t2, |ctx| wake_by_chief(ctx, &jarvis, "BackedOffStale", None, true, &[])).is_ok());
        assert_eq!(f.mission("BackedOffStale").last_cleanup_nudge_ms, Some(t2));
    }

    #[test]
    fn has_urgent_work_requires_delimited_tokens_and_ignores_routine_substrings() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        person(&f, "Jarvis", "Lead fleet", Options::default());
        person(&f, "Worker", "Ship tasks", Options::default());
        let worker_id = testing::id_of("Worker");
        let overnight = NOON + 14 * HOUR; // 02:00 UTC

        // Routine words containing P0/P1/URGENT substrings must NOT count as urgent work.
        let benign = [
            ("Finish step1 migration", Some("Verify step1 output")),
            ("Review top10 accounts", Some("top10 list")),
            ("Fix http1 keepalive", None),
            ("Deploy app1 container", Some("check app1 logs")),
            ("Audit group1 permissions", None),
            ("Reconnect mcp1 bridge", Some("mcp1 endpoint")),
            ("Investigate p10 latency", Some("p00 baseline")),
            ("Fix backup_p1 script", Some("helper_p0_test")),
            ("Handle nonurgent backlog", Some("insurgent edge case")),
        ];
        {
            let db = f.history.db().unwrap();
            for (title, detail) in benign {
                let item = super::super::todos::Placement {
                    detail: detail.map(str::to_owned),
                    ..Default::default()
                }
                .into_item(title.into(), None, None);
                super::super::todos::create_one(&db, &worker_id, item, "user", overnight, None)
                    .unwrap()
                    .unwrap();
            }
            assert!(
                !has_urgent_work(&db).unwrap(),
                "substrings like step1/top10/http1/app1/group1/mcp1 must not trigger urgent override"
            );
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![overnight, testing::id_of("Jarvis")],
            )
            .unwrap();
        }
        assert_eq!(f.at(overnight, advance), 0, "overnight quiet hours must hold for benign substrings");
        assert_eq!(f.mission("Jarvis").next_ms, overnight + 5 * HOUR);

        // Genuine word-boundary P0/P1/URGENT tokens DO trigger urgent work.
        for (title, detail) in [
            ("[P0] DB down", None),
            ("Fix (P1): billing broken", None),
            ("Check incident", Some("Escalated P1-blocker in checkout")),
            ("URGENT: webhook failing", None),
        ] {
            let db = f.history.db().unwrap();
            let item = super::super::todos::Placement {
                detail: detail.map(str::to_owned),
                ..Default::default()
            }
            .into_item(title.into(), None, None);
            let created = super::super::todos::create_one(&db, &worker_id, item, "user", overnight, None)
                .unwrap()
                .unwrap();
            assert!(has_urgent_work(&db).unwrap(), "expected urgent match for ({title:?}, {detail:?})");
            db.execute("UPDATE bot_todos SET status='done' WHERE id=?1", [created.id]).unwrap();
            assert!(!has_urgent_work(&db).unwrap());
        }
    }

    #[test]
    fn over_budget_main_directed_worker_is_excluded_from_digest_and_all_quiet_until_utc_rollover() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let jarvis = f.bot("Jarvis");
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(
            &f,
            "Worker",
            "Run ads",
            Options { daily_budget_usd: Some(5.0), ..Options::default() },
        );
        let t0 = NOON + 48 * HOUR; // 12:00 UTC
        let today = day(t0);
        {
            let db = f.history.db().unwrap();
            db.execute(
                "UPDATE bot_missions SET spend_day=?1, spent_today_usd=5.0 WHERE bot=?2",
                params![today, testing::id_of("Worker")],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Stale campaign audit', 'queued', 'bot', ?2, ?2)",
                params![testing::id_of("Worker"), t0 - 30 * HOUR],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![t0, jarvis.id],
            )
            .unwrap();
        }

        // Same UTC day: wake_by_chief rejects and fleet_digest excludes the over-budget worker
        // from both eligible and cleanup_due so the 0-token all-quiet gate skips Jarvis.
        let err = f.at(t0, |ctx| wake_by_chief(ctx, &jarvis, "Worker", None, true, &[])).unwrap_err();
        assert!(err.contains("reached today's mission budget"), "{err}");
        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis.id, t0).unwrap();
        assert_eq!(digest.eligible_count, 0);
        assert_eq!(digest.cleanup_due_count, 0);
        let entry = digest.entries.iter().find(|e| e.bot == "Worker").unwrap();
        assert!(!entry.eligible && !entry.cleanup_due && entry.skip_recommended);
        assert_eq!(f.at(t0, advance), 0, "over-budget worker must not defeat 0-token all-quiet gate");
        let jarvis_mission_id = f.mission("Jarvis").id;
        assert_eq!(
            journal(&f.history.db().unwrap(), jarvis_mission_id, 10)
                .unwrap()
                .last()
                .unwrap()
                .kind,
            "skipped_all_quiet"
        );

        // Next UTC day (even before advance resets spend_day in DB): rollover restores eligibility & cleanup_due.
        let t_next = t0 + 24 * HOUR;
        let digest_next = fleet_digest(&f.history.db().unwrap(), &jarvis.id, t_next).unwrap();
        assert_eq!(digest_next.eligible_count, 1);
        assert_eq!(digest_next.cleanup_due_count, 1);
        let entry_next = digest_next.entries.iter().find(|e| e.bot == "Worker").unwrap();
        assert!(entry_next.eligible && entry_next.cleanup_due && !entry_next.skip_recommended);
        assert!(f.at(t_next, |ctx| wake_by_chief(ctx, &jarvis, "Worker", None, true, &[])).is_ok());
    }

    #[test]
    fn over_budget_main_directed_stays_active_and_resets_on_utc_rollover_without_self_waking() {
        let f = Fixture::new(&["Jarvis", "WorkerA", "WorkerB"]);
        let jarvis = f.bot("Jarvis");
        for name in ["WorkerA", "WorkerB"] {
            person(
                &f,
                name,
                "Execute tasks",
                Options { daily_budget_usd: Some(5.0), ..Options::default() },
            );
            f.history
                .db()
                .unwrap()
                .execute(
                    "UPDATE bot_missions SET spend_day=?1, spent_today_usd=5.0 WHERE bot=?2",
                    params![day(NOON), testing::id_of(name)],
                )
                .unwrap();
        }

        // Same UTC day: both stay active (pause=None), over budget, and neither wakes.
        assert!(!f.at(NOON + HOUR, |ctx| needs_capacity(ctx.db, ctx.now)));
        assert_eq!(f.at(NOON + HOUR, advance), 0);
        assert_eq!((f.mission("WorkerA").state.as_str(), f.mission("WorkerA").pause.as_deref()), ("active", None));
        let same_day_digest = fleet_digest(&f.history.db().unwrap(), &jarvis.id, NOON + HOUR).unwrap();
        assert!(same_day_digest.entries.iter().all(|e| e.over_budget && e.skip_recommended && !e.eligible));
        assert!(same_day_digest.text.contains("over_budget"), "{}", same_day_digest.text);

        // Next UTC day: WorkerA (wake_pending=0) resets spend without self-waking,
        // while WorkerB (wake_pending=1) starts its pending cycle.
        let tomorrow = NOON + 24 * HOUR;
        f.history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_missions SET wake_pending=1 WHERE bot=?1",
                [testing::id_of("WorkerB")],
            )
            .unwrap();
        assert!(f.at(tomorrow, |ctx| needs_capacity(ctx.db, ctx.now)));
        assert_eq!(f.at(tomorrow, advance), 1);

        let a = f.mission("WorkerA");
        assert_eq!((a.state.as_str(), a.pause.as_deref()), ("active", None));
        assert_eq!(a.spent_today_usd, 0.0);
        assert!(!a.running && a.cycle == 0, "main_directed without wake_pending must not auto-start a cycle");

        let b = f.mission("WorkerB");
        assert_eq!((b.state.as_str(), b.pause.as_deref()), ("active", None));
        assert!(b.running && b.cycle == 1, "main_directed with wake_pending=1 must start its pending cycle");

        // WorkerA is immediately wakeable by chief of staff and visible in fleet_digest.
        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis.id, tomorrow).unwrap();
        assert!(digest.entries.iter().any(|e| e.bot == "WorkerA" && e.eligible && !e.over_budget));
        assert!(f.at(tomorrow, |ctx| wake_by_chief(ctx, &jarvis, "WorkerA", Some("Continue work"), false, &[])).is_ok());
    }

    #[test]
    fn migration_v158_unpauses_missions_with_objective_and_stops_empty_paused_missions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.sqlite3");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.pragma_update(None, "foreign_keys", true).unwrap();
        for script in crate::history::migrations() {
            let ver = crate::history::declared_version(script).unwrap();
            if ver <= 157 {
                db.execute_batch(script).unwrap();
            }
        }
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, usize>(0)).unwrap(),
            157
        );
        db.execute_batch(
            "INSERT INTO bots (id,name,agent_name,main,template,model,instructions,takes_initiative,sleeping,created_ms,updated_ms)
             VALUES
               ('a-id','Alpha','Alpha',0,'codex','m','',1,0,1000,1000),
               ('b-id','Beta','Beta',0,'codex','m','',1,0,1000,1000),
               ('c-id','Gamma','Gamma',0,'codex','m','',1,0,1000,1000),
               ('d-id','Empty','Empty',0,'codex','m','',1,0,1000,1000),
               ('e-id','Stopped','Stopped',0,'codex','m','',1,0,1000,1000);
             INSERT INTO bot_missions (id,bot,objective,state,pause,interval_seconds,next_ms,missed,report_due_ms,created_ms,updated_ms)
             VALUES
               (1,'a-id','Ship Q4 growth','paused','person',14400,1000,2,900000,1000,1000),
               (2,'b-id','Monitor uptime','paused','silent',14400,1000,4,900000,1000,1000),
               (3,'c-id','Run campaigns','paused','budget',14400,1000,1,900000,1000,1000),
               (4,'d-id','  \n\t  ','paused','person',14400,1000,0,900000,1000,1000),
               (5,'e-id','Archived mission','stopped',NULL,14400,1000,0,900000,1000,1000);",
        )
        .unwrap();

        crate::history::migrate(&db, None).unwrap();
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, usize>(0)).unwrap(),
            crate::history::latest_version()
        );

        for (id, expected_obj) in [("a-id", "Ship Q4 growth"), ("b-id", "Monitor uptime"), ("c-id", "Run campaigns")] {
            let m = latest(&db, id, NOON).unwrap().unwrap();
            assert_eq!(m.state, "active", "{id} must be unpaused to active");
            assert_eq!(m.pause, None, "{id} pause must be cleared");
            assert_eq!(m.missed, 0, "{id} missed must be reset");
            assert_eq!(m.objective, expected_obj);
        }
        let empty = latest(&db, "d-id", NOON).unwrap().unwrap();
        assert_eq!((empty.state.as_str(), empty.pause.as_deref()), ("stopped", None));
        let stopped = latest(&db, "e-id", NOON).unwrap().unwrap();
        assert_eq!((stopped.state.as_str(), stopped.pause.as_deref()), ("stopped", None));
    }

    #[test]
    fn urgent_work_bypasses_all_quiet_skip_gate_day_and_night() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let jarvis_id = testing::id_of("Jarvis");
        let worker_id = testing::id_of("Worker");
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(&f, "Worker", "Ship tasks", Options::default());

        let day_t = NOON + 2 * HOUR; // 14:00 UTC (waking hours)
        let night_t = NOON + 14 * HOUR; // 02:00 UTC (overnight quiet hours)
        {
            let db = f.history.db().unwrap();
            // Back off Worker for 48h so fleet_digest has 0 eligible, 0 cleanup_due, 0 main todos.
            db.execute(
                "UPDATE bot_missions SET last_cycle_value='no_op', consecutive_low_value=2, backoff_until_ms=?1 WHERE bot=?2",
                params![NOON + 48 * HOUR, worker_id],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![day_t, jarvis_id],
            )
            .unwrap();
        }
        // Baseline: without urgent work, all-quiet skips Jarvis.
        assert_eq!(f.at(day_t, advance), 0);
        let jarvis_mission_id = f.mission("Jarvis").id;
        assert_eq!(
            journal(&f.history.db().unwrap(), jarvis_mission_id, 10)
                .unwrap()
                .last()
                .unwrap()
                .kind,
            "skipped_all_quiet"
        );

        // Add urgent P0 todo on backed-off Worker: digest STILL has 0 eligible / 0 main todos,
        // but has_urgent_work is true, so Jarvis MUST wake during waking hours!
        let worker_mission_id = f.mission("Worker").id;
        {
            let db = f.history.db().unwrap();
            let item = super::super::todos::Placement::default().into_item("[P0] Production outage".into(), None, None);
            super::super::todos::create_one(&db, &worker_id, item, "user", day_t, None)
                .unwrap()
                .unwrap();
            // Re-apply backoff (creating a todo clears backoff on that bot) and log a cycle at day_t
            // so the todo is not counted as `todos_new` after the cycle, testing the exact case
            // where all workers are ineligible in fleet_digest yet urgent work exists.
            db.execute(
                "INSERT INTO bot_mission_log (mission, cycle, kind, text, at_ms) VALUES (?1, 1, 'did', 'Checked', ?2)",
                params![worker_mission_id, day_t],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET backoff_until_ms=?1 WHERE bot=?2",
                params![NOON + 48 * HOUR, worker_id],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![day_t, jarvis_id],
            )
            .unwrap();
            let digest = fleet_digest(&db, &jarvis_id, day_t).unwrap();
            assert_eq!((digest.eligible_count, digest.cleanup_due_count, digest.main_ready_todos), (0, 0, 0));
            assert!(has_urgent_work(&db).unwrap());
        }
        assert_eq!(f.at(day_t, advance), 1, "urgent work must bypass all-quiet skip gate during waking hours");
        let (_, tok) = f.typed("Jarvis", day_t);
        f.replies(
            "Jarvis",
            day_t + MINUTE,
            &format!(r#"{{"cycle":"{tok}","outcome":"progress","value":"productive","did":"Triaged P0"}}"#),
        );

        // Overnight (02:00 UTC) with 0 eligible workers + urgent work: must bypass BOTH quiet hours and all-quiet!
        f.history
            .db()
            .unwrap()
            .execute("UPDATE bot_missions SET next_ms=?1 WHERE bot=?2", params![night_t, jarvis_id])
            .unwrap();
        assert!(!in_waking_hours(night_t, chrono_tz::UTC));
        assert_eq!(f.at(night_t, advance), 1, "urgent work must bypass both overnight quiet hours and all-quiet gate");
        assert!(f.mission("Jarvis").running);
    }

    #[test]
    fn gap1_new_delta_counters_formatting_and_instant_backoff_reset() {
        let f = Fixture::new(&["Jarvis", "Alpha", "Beta", "TellOnly"]);
        let jarvis_id = testing::id_of("Jarvis");
        let alpha_id = testing::id_of("Alpha");
        let beta_id = testing::id_of("Beta");
        let tell_id = testing::id_of("TellOnly");
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(&f, "Alpha", "Grow pipeline", Options::default());
        person(&f, "Beta", "Handle ops", Options::default());
        person(&f, "TellOnly", "Observe", Options::default());

        let t0 = NOON;
        let t_now = NOON + 4 * HOUR;
        let worker_mids: Vec<(i64, String)> = [("Alpha", &alpha_id), ("Beta", &beta_id), ("TellOnly", &tell_id)]
            .into_iter()
            .map(|(name, bid)| (f.mission(name).id, bid.clone()))
            .collect();
        let (_, _, ref alpha_term) = f.sessions[1];
        let (task_id, _) = f.history.start_task("core", alpha_term, "New human ping", None, false, &[]).unwrap();
        {
            let db = f.history.db().unwrap();
            // Record a previous cycle at t0 and put all 3 workers into 24h backoff.
            for (mid, _bid) in &worker_mids {
                db.execute(
                    "INSERT INTO bot_mission_log (mission, cycle, kind, text, at_ms) VALUES (?1, 1, 'did', 'Last cycle', ?2)",
                    params![mid, t0],
                )
                .unwrap();
                db.execute(
                    "UPDATE bot_missions SET last_cycle_value='no_op', consecutive_low_value=2, backoff_until_ms=?1 WHERE id=?2",
                    params![t_now + 24 * HOUR, mid],
                )
                .unwrap();
            }
            // Seed Alpha with all 5 delta types AFTER t0 (plus older noise <= t0 that must be ignored).
            db.execute(
                "INSERT INTO person_pending (bot, core_id, address, created_ms, task, prompt, state, created_at_ms)
                 VALUES (?1, 'core', ?2, ?3, ?4, 'New human ping', 'delivered', ?3)",
                params![alpha_id, &alpha_term.address, t0 + HOUR, task_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_work (id, started_by, owner, origin, chain, state, started_ms)
                 VALUES (900, ?1, ?2, 'bot', ?1, 'open', ?3)",
                params![jarvis_id, alpha_id, t0],
            )
            .unwrap();
            // 1 open inbound handoff + 1 inbound tell after t0, plus 1 old handoff before t0 (ignored).
            db.execute(
                "INSERT INTO bot_messages (work, kind, sender, receiver, text, state, sent_ms)
                 VALUES (900, 'handoff', ?1, ?2, 'Handle this', 'open', ?3),
                        (900, 'tell',    ?1, ?2, 'FYI update', 'sent', ?4),
                        (900, 'handoff', ?1, ?2, 'Old handoff', 'open', ?5)",
                params![jarvis_id, alpha_id, t0 + HOUR, t0 + 2 * HOUR, t0 - HOUR],
            )
            .unwrap();
            // 1 answered card after t0 (and 1 closed before t0 ignored).
            db.execute(
                "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms, closed_ms)
                 VALUES (?1, 'k1', 100, 0, 'choice', 'Approve?', ?2, 'answered', ?2, ?3),
                        (?1, 'k1', 101, 0, 'choice', 'Old?', ?4, 'answered', ?4, ?4)",
                params![alpha_id, t0, t0 + HOUR, t0 - HOUR],
            )
            .unwrap();
            // 1 trigger event after t0 (and 1 before t0 ignored).
            let trig_id: i64 = db
                .query_row(
                    "INSERT INTO triggers (name, owner_bot, source_kind, config_json, created_ms, updated_ms)
                     VALUES ('hook', ?1, 'webhook', '{}', ?2, ?2) RETURNING id",
                    params![alpha_id, t0 - HOUR],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, created_ms, updated_ms)
                 VALUES (?1, 'd-new', 'normal', 'New event', ?2, ?2),
                        (?1, 'd-old', 'normal', 'Old event', ?3, ?3)",
                params![trig_id, t0 + HOUR, t0 - HOUR],
            )
            .unwrap();
            // 2 new non-helper open todos after t0, plus 1 helper todo (ignored) and 1 old todo (ignored).
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'New todo 1', 'queued', 'bot', ?2, ?2),
                        (?1, 'New todo 2', 'in_progress', 'user', ?2, ?2),
                        (?1, 'Helper noise', 'queued', 'helper', ?2, ?2),
                        (?1, 'Old todo', 'queued', 'bot', ?3, ?3)",
                params![alpha_id, t0 + HOUR, t0 - HOUR],
            )
            .unwrap();
            // Seed TellOnly with ONLY a non-actionable `tell` after t0 (open_in == 0 -> must NOT reset backoff).
            db.execute(
                "INSERT INTO bot_messages (work, kind, sender, receiver, text, state, sent_ms)
                 VALUES (900, 'tell', ?1, ?2, 'FYI only', 'sent', ?3)",
                params![jarvis_id, tell_id, t0 + HOUR],
            )
            .unwrap();
        }

        // `fleet_digest` itself must remain strictly read-only (never mutating backoff in SQLite).
        let digest_before = fleet_digest(&f.history.db().unwrap(), &jarvis_id, t_now).unwrap();
        assert_eq!(
            f.mission("Alpha").consecutive_low_value,
            2,
            "fleet_digest must be read-only and not clear backoff"
        );
        assert!(f.mission("Alpha").backoff_until_ms.is_some());
        assert!(
            digest_before.text.contains("new:person=1,msgs=2(1open),cards_ans=1,trig=1,todos=2"),
            "{}",
            digest_before.text
        );

        // Running the tick/write path resets backoff ONLY for bots with actionable new deltas.
        let cleared = f.at(t_now, reset_backoff_for_new_deltas);
        assert_eq!(cleared, 1, "only Alpha had actionable new deltas");

        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis_id, t_now).unwrap();
        let alpha = digest.entries.iter().find(|e| e.bot == "Alpha").unwrap();
        assert_eq!(
            alpha.new_delta,
            NewDelta {
                person: 1,
                msgs: 2,
                open_in: 1,
                cards_ans: 1,
                trig: 1,
                todos_new: 2,
            }
        );
        assert!(alpha.eligible && !alpha.skip_recommended, "actionable new delta must reset backoff immediately");
        assert_eq!(f.mission("Alpha").consecutive_low_value, 0);
        assert_eq!(f.mission("Alpha").backoff_until_ms, None);
        assert!(
            digest.text.contains("new:person=1,msgs=2(1open),cards_ans=1,trig=1,todos=2"),
            "{}",
            digest.text
        );

        // Beta had no new arrivals -> stays backed off with skip_recommended(backoff:24h) and no `new:` tag.
        let beta = digest.entries.iter().find(|e| e.bot == "Beta").unwrap();
        assert_eq!(beta.new_delta, NewDelta::default());
        assert!(!beta.eligible && beta.skip_recommended);
        assert_eq!(beta.skip_reason.as_deref(), Some("backoff:24h"));
        assert!(digest.text.contains("skip_recommended(backoff:24h)"), "{}", digest.text);

        // TellOnly had only `tell` (`open_in == 0`) -> renders `new:msgs=1` but does NOT reset backoff!
        let tell = digest.entries.iter().find(|e| e.bot == "TellOnly").unwrap();
        assert_eq!(tell.new_delta.msgs, 1);
        assert_eq!(tell.new_delta.open_in, 0);
        assert!(!tell.eligible && tell.skip_recommended, "FYI tell alone must not clear backoff");
        assert_eq!(f.mission("TellOnly").consecutive_low_value, 2);
        assert!(digest.text.contains("new:msgs=1"), "{}", digest.text);
    }

    #[test]
    fn gap2_objective_value_guard_and_mission_rate_and_prompt() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let (jarvis, worker) = (f.bot("Jarvis"), f.bot("Worker"));
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(&f, "Worker", "Ship features", Options::default());

        let t0 = NOON;
        // 1. Worker reports outcome="no_progress" with value="productive" -> auto-downgraded to "no_op" (12h backoff).
        f.at(t0, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Check PR"), false, &[]))
            .unwrap();
        let (_, tok1) = f.typed("Worker", t0);
        f.at(t0 + MINUTE, |ctx| {
            report_direct(
                ctx,
                &worker,
                &format!(r#"{{"cycle":"{tok1}","outcome":"no_progress","value":"productive","did":"Status check only"}}"#),
            )
        })
        .unwrap();
        let m1 = f.mission("Worker");
        assert_eq!(m1.last_cycle_value, Some(CycleValue::NoOp));
        assert_eq!(m1.consecutive_low_value, 1);
        assert_eq!(m1.backoff_until_ms, Some(t0 + MINUTE + 12 * HOUR));

        // 2. Worker reports outcome="blocked" with value="productive" -> auto-downgraded to "blocked" (24h backoff).
        let t1 = t0 + 2 * HOUR;
        f.at(t1, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Retry"), false, &[]))
            .unwrap();
        let (_, tok2) = f.typed("Worker", t1);
        f.at(t1 + MINUTE, |ctx| {
            report_direct(
                ctx,
                &worker,
                &format!(r#"{{"cycle":"{tok2}","outcome":"blocked","value":"productive","did":"Still blocked","question":"Approve?"}}"#),
            )
        })
        .unwrap();
        let m2 = f.mission("Worker");
        assert_eq!(m2.last_cycle_value, Some(CycleValue::Blocked));
        assert_eq!(m2.consecutive_low_value, 2);
        assert_eq!(m2.backoff_until_ms, Some(t1 + MINUTE + 24 * HOUR));

        // 3. Cleanup wake (`cleanup=true`) where worker claims outcome="progress", value="productive"
        //    WITHOUT closing/reducing any non-helper todo -> auto-downgraded to "no_op" (72h backoff)!
        let t2 = t1 + 30 * HOUR;
        let stale_todo_id: i64 = f
            .history
            .db()
            .unwrap()
            .query_row(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Stale task', 'queued', 'bot', ?2, ?2) RETURNING id",
                params![worker.id, t2 - 30 * HOUR],
                |r| r.get(0),
            )
            .unwrap();
        f.at(t2, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Clean stale"), true, &[]))
            .unwrap();
        assert_eq!(f.mission("Worker").wake_at_ms, Some(t2));
        assert_eq!(f.mission("Worker").wake_open_todos, Some(1));
        assert_eq!(f.mission("Worker").wake_stale_todos, Some(1));
        let (_, tok3) = f.typed("Worker", t2);
        f.at(t2 + MINUTE, |ctx| {
            report_direct(
                ctx,
                &worker,
                &format!(r#"{{"cycle":"{tok3}","outcome":"progress","value":"productive","did":"Looked at todo list"}}"#),
            )
        })
        .unwrap();
        let m3 = f.mission("Worker");
        assert_eq!(m3.last_cycle_value, Some(CycleValue::NoOp));
        assert_eq!(m3.consecutive_low_value, 3);
        assert_eq!(m3.backoff_until_ms, Some(t2 + MINUTE + 72 * HOUR));

        // 4. Cleanup wake where worker ACTUALLY closes the stale todo -> stays "productive" and clears backoff!
        let t3 = t2 + 25 * HOUR;
        f.at(t3, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Close stale"), true, &[]))
            .unwrap();
        let (_, tok4) = f.typed("Worker", t3);
        f.history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_todos SET status='done', updated_ms=?2 WHERE id=?1",
                params![stale_todo_id, t3 + MINUTE],
            )
            .unwrap();
        f.at(t3 + 2 * MINUTE, |ctx| {
            report_direct(
                ctx,
                &worker,
                &format!(r#"{{"cycle":"{tok4}","outcome":"progress","value":"productive","did":"Closed stale task"}}"#),
            )
        })
        .unwrap();
        let m4 = f.mission("Worker");
        assert_eq!(m4.last_cycle_value, Some(CycleValue::Productive));
        assert_eq!(m4.consecutive_low_value, 0);
        assert_eq!(m4.backoff_until_ms, None);

        // 5. `mission_rate`: main-bot-only, zero worker tokens, applies 12h -> 24h backoff & logs `rate`.
        let denied = f.at(t3 + 5 * MINUTE, |ctx| {
            rate_by_chief(ctx, &worker, "Jarvis", "no_op", Some("nope"))
        });
        assert!(denied.is_err());
        let self_rate = f.at(t3 + 5 * MINUTE, |ctx| {
            rate_by_chief(ctx, &jarvis, "Jarvis", "no_op", Some("self"))
        });
        assert!(self_rate.is_err());

        let outbox_before: i64 = f
            .history
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM bot_outbox WHERE bot=?1", [&worker.id], |r| r.get(0))
            .unwrap();
        let cycle_before = f.mission("Worker").cycle;
        let rated1 = f
            .at(t3 + 10 * MINUTE, |ctx| {
                rate_by_chief(ctx, &jarvis, "Worker", "no_op", Some("Redundant status check"))
            })
            .unwrap();
        assert!(rated1.contains("0 worker tokens") && rated1.contains("Backoff set"), "{rated1}");
        let m5 = f.mission("Worker");
        assert_eq!(m5.cycle, cycle_before, "mission_rate must not increment worker cycle");
        assert_eq!(m5.last_cycle_value, Some(CycleValue::NoOp));
        assert_eq!(m5.consecutive_low_value, 1);
        assert_eq!(m5.backoff_until_ms, Some(t3 + 10 * MINUTE + 12 * HOUR));
        let outbox_after: i64 = f
            .history
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM bot_outbox WHERE bot=?1", [&worker.id], |r| r.get(0))
            .unwrap();
        assert_eq!(outbox_after, outbox_before, "mission_rate must dispatch 0 worker wakes");
        let log_last = journal(&f.history.db().unwrap(), m5.id, 5).unwrap().pop().unwrap();
        assert_eq!(log_last.kind, "rate");
        assert!(log_last.text.contains("Redundant status check"), "{}", log_last.text);

        // Second consecutive `mission_rate` escalates to 24h backoff, then `productive` clears it.
        f.at(t3 + 20 * MINUTE, |ctx| rate_by_chief(ctx, &jarvis, "Worker", "blocked", None))
            .unwrap();
        assert_eq!(f.mission("Worker").consecutive_low_value, 2);
        assert_eq!(f.mission("Worker").backoff_until_ms, Some(t3 + 20 * MINUTE + 24 * HOUR));
        f.at(t3 + 30 * MINUTE, |ctx| rate_by_chief(ctx, &jarvis, "Worker", "productive", Some("Verified real ship")))
            .unwrap();
        assert_eq!(f.mission("Worker").consecutive_low_value, 0);
        assert_eq!(f.mission("Worker").backoff_until_ms, None);

        // 6. Jarvis prompt includes explicit 0-wake guidance and `mission_rate`.
        let jarvis_mission = f.mission("Jarvis");
        let j_prompt = f
            .at(t3 + HOUR, |ctx| {
                jarvis_mission.request(ctx, &jarvis, "tok-j", REQUEST_BYTES)
            });
        assert!(j_prompt.contains("Waking 0 bots"), "{j_prompt}");
        assert!(j_prompt.contains("mission_rate(bot, 'no_op', reason)"), "{j_prompt}");
    }

    #[test]
    fn gap2_quiet_hours_in_person_tz_logs_skipped_quiet_hours_and_bypasses_on_urgent() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let jarvis_id = testing::id_of("Jarvis");
        let worker_id = testing::id_of("Worker");
        person(&f, "Jarvis", "Lead fleet", Options::default());
        person(&f, "Worker", "Run ops", Options::default());

        // Set person timezone to Asia/Bangkok (UTC+7).
        // 17:30 UTC == 00:30 ICT (inside 23:00–07:00 ICT quiet hours, even though 17:30 UTC is daytime!).
        let ict_0030 = NOON + 5 * HOUR + 30 * MINUTE;
        // 01:00 UTC next day == 08:00 ICT (waking hours in ICT).
        let ict_0800 = NOON + 13 * HOUR;
        let j_mid = f.mission("Jarvis").id;
        {
            let db = f.history.db().unwrap();
            db.execute(
                "INSERT INTO person_profile_history (timezone, updated_at) VALUES ('Asia/Bangkok', ?1)",
                [NOON],
            )
            .unwrap();
            // Seed Jarvis with a prior cycle at NOON and an OLD urgent trigger BEFORE NOON (must NOT wake Jarvis overnight!).
            db.execute(
                "INSERT INTO bot_mission_log (mission, cycle, kind, text, at_ms) VALUES (?1, 1, 'did', 'Day cycle', ?2)",
                params![j_mid, NOON],
            )
            .unwrap();
            let trig_id: i64 = db
                .query_row(
                    "INSERT INTO triggers (name, owner_bot, source_kind, config_json, created_ms, updated_ms)
                     VALUES ('prod-alert', ?1, 'webhook', '{}', ?2, ?2) RETURNING id",
                    params![worker_id, NOON - 2 * HOUR],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute(
                "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, created_ms, updated_ms)
                 VALUES (?1, 'old-alert', 'urgent', 'Old resolved incident', ?2, ?2)",
                params![trig_id, NOON - HOUR],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![ict_0030, jarvis_id],
            )
            .unwrap();
        }

        // At 00:30 ICT (17:30 UTC), quiet hours skip Jarvis with 0 tokens, log `skipped_quiet_hours`,
        // and advance next_ms to 07:00 ICT (00:00 UTC next day = NOON + 12h).
        assert_eq!(f.at(ict_0030, advance), 0);
        assert!(!f.mission("Jarvis").running);
        assert!(pending(&f.history).is_empty());
        assert_eq!(f.mission("Jarvis").next_ms, NOON + 12 * HOUR);
        let j_log = journal(&f.history.db().unwrap(), j_mid, 10).unwrap();
        assert_eq!(j_log.last().unwrap().kind, "skipped_quiet_hours");
        assert!(j_log.last().unwrap().text.contains("Asia/Bangkok"), "{}", j_log.last().unwrap().text);

        // Now fire a NEW urgent trigger AFTER Jarvis's last cycle (at 00:45 ICT) -> bypasses quiet hours!
        let ict_0045 = ict_0030 + 15 * MINUTE;
        {
            let db = f.history.db().unwrap();
            let trig_id: i64 = db
                .query_row("SELECT id FROM triggers WHERE name='prod-alert'", [], |r| r.get(0))
                .unwrap();
            db.execute(
                "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, created_ms, updated_ms)
                 VALUES (?1, 'new-alert', 'urgent', 'Checkout down', ?2, ?2)",
                params![trig_id, ict_0045 - MINUTE],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![ict_0045, jarvis_id],
            )
            .unwrap();
        }
        assert_eq!(f.at(ict_0045, advance), 1, "new urgent trigger must bypass ICT quiet hours");
        let (_, tok) = f.typed("Jarvis", ict_0045);
        f.replies(
            "Jarvis",
            ict_0045 + MINUTE,
            &format!(r#"{{"cycle":"{tok}","outcome":"progress","value":"productive","did":"Handled alert"}}"#),
        );

        // Verify waking hours (08:00 ICT) wakes normally without quiet-hours skip.
        f.history
            .db()
            .unwrap()
            .execute("UPDATE bot_missions SET next_ms=?1 WHERE bot=?2", params![ict_0800, jarvis_id])
            .unwrap();
        assert_eq!(f.at(ict_0800, advance), 1);
    }

    #[test]
    fn gap3_untruncated_awake_digest_collapsed_sleeping_and_non_helper_in_review_cleanup() {
        let mut names = vec!["Jarvis".to_owned()];
        for i in 1..=12 {
            names.push(format!("Awake{i:02}"));
        }
        names.push("SleeperA".to_owned());
        names.push("SleeperB".to_owned());
        names.push("SleeperPinged".to_owned());
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let f = Fixture::new(&refs);
        let jarvis_id = testing::id_of("Jarvis");
        person(&f, "Jarvis", "Coordinate team", Options::default());
        for name in &refs[1..] {
            person(&f, name, "Worker mission", Options::default());
        }

        let now = NOON + 72 * HOUR;
        let sleeper_bots: Vec<Bot> = ["SleeperA", "SleeperB", "SleeperPinged"]
            .into_iter()
            .map(|s| f.bot(s))
            .collect();
        let pinged_id = testing::id_of("SleeperPinged");
        let pinged_idx = refs.iter().position(|&n| n == "SleeperPinged").unwrap();
        let (_, _, ref pinged_term) = f.sessions[pinged_idx];
        let (task_id, _) = f.history.start_task("core", pinged_term, "Wake up urgent", None, false, &[]).unwrap();
        {
            let db = f.history.db().unwrap();
            // Put SleeperA, SleeperB, SleeperPinged to sleep.
            for bot in &sleeper_bots {
                testing::set_sleeping(&db, bot, true, now - HOUR).unwrap();
            }
            // Give SleeperPinged a new human message so ONLY SleeperPinged is expanded.
            db.execute(
                "INSERT INTO person_pending (bot, core_id, address, created_ms, task, prompt, state, created_at_ms)
                 VALUES (?1, 'core', ?2, ?3, ?4, 'Wake up urgent', 'pending', ?3)",
                params![pinged_id, &pinged_term.address, now - 10 * MINUTE, task_id],
            )
            .unwrap();

            // Awake10: 50 legacy source='helper' in_review rows (must be ignored!) + 2 genuine bot in_review rows,
            // one >48h old (52h) with 0 open cards -> rev:2(stale:52h) + cleanup_due!
            let a10 = testing::id_of("Awake10");
            for i in 0..50 {
                db.execute(
                    "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                     VALUES (?1, ?2, 'in_review', 'helper', ?3, ?3)",
                    params![a10, format!("Helper remnant {i}"), now - 100 * HOUR],
                )
                .unwrap();
            }
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Orphan review 1', 'in_review', 'bot', ?2, ?2),
                        (?1, 'Fresh review 2',  'in_review', 'user', ?3, ?3)",
                params![a10, now - 52 * HOUR, now - 2 * HOUR],
            )
            .unwrap();

            // Awake11: >48h bot in_review todo WITH an open person card -> rev:1 (NOT orphaned, NOT cleanup_due),
            // tagged skip_recommended(waiting_card).
            let a11 = testing::id_of("Awake11");
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Card-backed review', 'in_review', 'bot', ?2, ?2)",
                params![a11, now - 60 * HOUR],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms)
                 VALUES (?1, 'k11', 200, 0, 'choice', 'Sign off?', ?2, 'open', ?2)",
                params![a11, now - 60 * HOUR],
            )
            .unwrap();

            // Awake12: backed off 12h -> skip_recommended(backoff:12h).
            let a12 = testing::id_of("Awake12");
            db.execute(
                "UPDATE bot_missions SET last_cycle_value='no_op', consecutive_low_value=1, backoff_until_ms=?1 WHERE bot=?2",
                params![now + 12 * HOUR, a12],
            )
            .unwrap();
        }

        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis_id, now).unwrap();
        assert!(digest.text.len() < 3072, "digest must stay <3 KB, got {}", digest.text.len());
        // ALL 12 awake bots must be present (no 7-bot cutoff!).
        for i in 1..=12 {
            let name = format!("Awake{i:02}");
            assert!(
                digest.text.contains(&format!("- {name} |")),
                "missing awake bot {name} in digest:\n{}",
                digest.text
            );
        }
        // Every bot line is <= 160 chars.
        for line in digest.text.lines().filter(|l| l.starts_with("- ")) {
            assert!(
                line.chars().count() <= FLEET_DIGEST_LINE_MAX_CHARS,
                "digest line exceeded 160 chars ({}): {line}",
                line.chars().count()
            );
        }
        // Sleeping bots collapsed to 1 footer line, except SleeperPinged which has a new human message!
        assert!(
            digest.text.contains("12 awake, 3 sleeping (1 expanded)"),
            "header must count all sleeping bots including expanded sleepers:\n{}",
            digest.text
        );
        assert!(
            digest.text.contains("Sleeping (2): SleeperA, SleeperB"),
            "expected collapsed sleeping footer:\n{}",
            digest.text
        );
        assert!(
            !digest.text.contains("- SleeperA |") && !digest.text.contains("- SleeperB |"),
            "normal sleepers must not render full rows:\n{}",
            digest.text
        );
        assert!(
            digest.text.contains("- SleeperPinged | skip_recommended(sleeping)") && digest.text.contains("new:person=1"),
            "pinged sleeper must be expanded:\n{}",
            digest.text
        );
        // Awake10 counts only non-helper in_review (2, not 52), marks cleanup_due, and sorts #1!
        let a10_entry = digest.entries.iter().find(|e| e.bot == "Awake10").unwrap();
        assert_eq!(a10_entry.in_review_todos, 2);
        assert_eq!(a10_entry.orphaned_in_review_hours, Some(52.0));
        assert!(a10_entry.cleanup_due && a10_entry.eligible);
        assert_eq!(digest.entries[0].bot, "Awake10", "cleanup_due bot must sort first");
        assert!(digest.text.contains("rev:2(stale:52h)"), "{}", digest.text);
        // Awake11 has open card -> rev:1, NOT cleanup_due, tagged skip_recommended(waiting_card).
        let a11_entry = digest.entries.iter().find(|e| e.bot == "Awake11").unwrap();
        assert_eq!(a11_entry.in_review_todos, 1);
        assert_eq!(a11_entry.orphaned_in_review_hours, None);
        assert!(!a11_entry.cleanup_due && a11_entry.skip_recommended);
        assert!(digest.text.contains("skip_recommended(waiting_card)"), "{}", digest.text);
        // Awake12 tagged skip_recommended(backoff:12h).
        assert!(digest.text.contains("skip_recommended(backoff:12h)"), "{}", digest.text);
    }

    #[test]
    fn review32_resolved_and_suppressed_triggers_and_non_answered_cards() {
        let f = Fixture::new(&["Jarvis", "AwakeWorker", "SleeperWorker"]);
        let jarvis_id = testing::id_of("Jarvis");
        let awake_id = testing::id_of("AwakeWorker");
        let sleeper_id = testing::id_of("SleeperWorker");
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(&f, "AwakeWorker", "Handle ops", Options::default());
        person(&f, "SleeperWorker", "Standby", Options::default());

        let t0 = NOON;
        let day_t = NOON + 2 * HOUR; // 14:00 UTC (waking hours)
        let night_t = NOON + 14 * HOUR; // 02:00 UTC (quiet hours)
        let sleeper_bot = f.bot("SleeperWorker");
        let awake_mid = f.mission("AwakeWorker").id;
        let (awake_trig_id, sleeper_trig_id): (i64, i64);
        {
            let db = f.history.db().unwrap();
            testing::set_sleeping(&db, &sleeper_bot, true, t0).unwrap();
            db.execute(
                "INSERT INTO bot_mission_log (mission, cycle, kind, text, at_ms) VALUES (?1, 1, 'did', 'Prior cycle', ?2)",
                params![awake_mid, t0],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET last_cycle_value='no_op', consecutive_low_value=2, backoff_until_ms=?1, updated_ms=?2 WHERE id=?3",
                params![NOON + 48 * HOUR, t0, awake_mid],
            )
            .unwrap();
            awake_trig_id = db
                .query_row(
                    "INSERT INTO triggers (name, owner_bot, source_kind, config_json, created_ms, updated_ms)
                     VALUES ('awake-hook', ?1, 'webhook', '{}', ?2, ?2) RETURNING id",
                    params![awake_id, t0],
                    |r| r.get(0),
                )
                .unwrap();
            sleeper_trig_id = db
                .query_row(
                    "INSERT INTO triggers (name, owner_bot, source_kind, config_json, created_ms, updated_ms)
                     VALUES ('sleeper-hook', ?1, 'webhook', '{}', ?2, ?2) RETURNING id",
                    params![sleeper_id, t0],
                    |r| r.get(0),
                )
                .unwrap();
            // Insert terminal/resolved urgent triggers + suppressed normal trigger on AwakeWorker,
            // and terminal urgent triggers on SleeperWorker. None may wake quiet hours, disable
            // all-quiet skip, expand SleeperWorker, or reset backoff!
            for (idx, state) in ["remediated", "failed", "escalated", "suppressed", "ignored", "dropped"]
                .iter()
                .enumerate()
            {
                db.execute(
                    "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, state, created_ms, updated_ms)
                     VALUES (?1, ?2, 'urgent', 'Historical incident', ?3, ?4, ?4)",
                    params![awake_trig_id, format!("a-{idx}"), state, t0 + HOUR],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, state, created_ms, updated_ms)
                     VALUES (?1, ?2, 'urgent', 'Historical sleeper incident', ?3, ?4, ?4)",
                    params![sleeper_trig_id, format!("s-{idx}"), state, t0 + HOUR],
                )
                .unwrap();
            }
            // Also add a suppressed normal trigger and withdrawn/out_of_date closed cards on AwakeWorker.
            db.execute(
                "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, state, created_ms, updated_ms)
                 VALUES (?1, 'supp-norm', 'normal', 'Suppressed', 'suppressed', ?2, ?2)",
                params![awake_trig_id, t0 + HOUR],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms, closed_ms)
                 VALUES (?1, 'k1', 300, 0, 'choice', 'Withdrawn?', ?2, 'withdrawn', ?2, ?3),
                        (?1, 'k1', 301, 0, 'choice', 'Out of date?', ?2, 'out_of_date', ?2, ?3)",
                params![awake_id, t0, t0 + HOUR],
            )
            .unwrap();

            assert!(!has_urgent_work(&db).unwrap(), "terminal triggers must not count as urgent work");
            assert!(
                !has_urgent_work_since(&db, Some(t0)).unwrap(),
                "terminal triggers must not override overnight quiet hours"
            );
            assert!(
                !has_critical_trigger_since(&db, &sleeper_id, t0).unwrap(),
                "terminal triggers must not expand sleeping bots"
            );

            // Suppressed/ignored/dropped triggers & withdrawn/out_of_date cards must NOT appear in delta.
            // (The 3 non-suppressed historical events remediated/failed/escalated still count in `trig`
            // only if created after t0; verify suppressed/withdrawn/out_of_date specifically with a fresh watermark.)
            let fresh_t = t0 + 90 * MINUTE;
            db.execute(
                "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, state, created_ms, updated_ms)
                 VALUES (?1, 'supp-only', 'normal', 'Suppressed only', 'suppressed', ?2, ?2)",
                params![awake_trig_id, fresh_t + MINUTE],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms, closed_ms)
                 VALUES (?1, 'k2', 302, 0, 'choice', 'Withdrawn 2?', ?2, 'withdrawn', ?2, ?3),
                        (?1, 'k2', 303, 0, 'choice', 'Out of date 2?', ?2, 'out_of_date', ?2, ?3)",
                params![awake_id, fresh_t, fresh_t + MINUTE],
            )
            .unwrap();
            let d = new_delta_for_bot(&db, &awake_id, fresh_t).unwrap();
            assert_eq!(d.trig, 0, "suppressed trigger must not count in new:trig");
            assert_eq!(d.cards_ans, 0, "withdrawn/expired cards must not count in new:cards_ans");
            assert!(!d.is_actionable());

            // Neither does an urgent event kept for a paused trigger: it starts no turn until the trigger runs again.
            db.execute(
                "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, state, outcome_summary, created_ms, updated_ms)
                 VALUES (?1, 'kept-crit', 'urgent', 'Kept while paused', 'dispatched', ?3, ?2, ?2)",
                params![awake_trig_id, fresh_t + MINUTE, crate::triggers::PAUSED],
            )
            .unwrap();
            assert_eq!(new_delta_for_bot(&db, &awake_id, fresh_t).unwrap().trig, 0);
            assert!(!has_critical_trigger_since(&db, &awake_id, fresh_t).unwrap());
            assert!(!has_urgent_work(&db).unwrap());

            // Advance watermark to fresh_t so AwakeWorker stays backed off despite suppressed trigger & withdrawn cards.
            db.execute(
                "UPDATE bot_missions SET updated_ms=?1 WHERE bot=?2",
                params![fresh_t, awake_id],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![day_t, jarvis_id],
            )
            .unwrap();
        }

        // Daytime all-quiet gate MUST skip Jarvis (terminal urgent triggers did not disable it,
        // and suppressed trigger / withdrawn cards did not reset AwakeWorker's backoff).
        assert_eq!(f.at(day_t, advance), 0);
        assert_eq!(f.mission("AwakeWorker").consecutive_low_value, 2);
        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis_id, day_t).unwrap();
        assert!(
            !digest.text.contains("- SleeperWorker |"),
            "terminal urgent triggers must not expand SleeperWorker:\n{}",
            digest.text
        );

        // Overnight quiet hours MUST also skip Jarvis.
        f.history
            .db()
            .unwrap()
            .execute("UPDATE bot_missions SET next_ms=?1 WHERE bot=?2", params![night_t, jarvis_id])
            .unwrap();
        assert_eq!(f.at(night_t, advance), 0);

        // Now insert an active `dispatched` urgent trigger on SleeperWorker and an `answered` card on AwakeWorker.
        {
            let db = f.history.db().unwrap();
            db.execute(
                "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, state, created_ms, updated_ms)
                 VALUES (?1, 'live-crit', 'urgent', 'Live outage', 'dispatched', ?2, ?2)",
                params![sleeper_trig_id, night_t + MINUTE],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_cards (bot, launch_key, reply, card, kind, question, posted_ms, state, created_ms, closed_ms)
                 VALUES (?1, 'k3', 304, 0, 'choice', 'Proceed?', ?2, 'answered', ?2, ?3)",
                params![awake_id, night_t, night_t + MINUTE],
            )
            .unwrap();
            assert!(has_critical_trigger_since(&db, &sleeper_id, t0).unwrap());
            let d = new_delta_for_bot(&db, &awake_id, t0 + 90 * MINUTE).unwrap();
            assert_eq!(d.cards_ans, 1);
            assert!(d.is_actionable());
        }
        assert_eq!(f.at(night_t + 2 * MINUTE, reset_backoff_for_new_deltas), 1);
        assert_eq!(f.mission("AwakeWorker").consecutive_low_value, 0);
        assert_eq!(f.mission("AwakeWorker").backoff_until_ms, None);

        // Active `dispatched` urgent trigger on AwakeWorker overrides quiet hours / all-quiet gate.
        {
            let db = f.history.db().unwrap();
            db.execute(
                "INSERT INTO trigger_events (trigger_id, dedupe_key, severity, summary, state, created_ms, updated_ms)
                 VALUES (?1, 'live-awake-crit', 'urgent', 'Live awake outage', 'dispatched', ?2, ?2)",
                params![awake_trig_id, night_t + 2 * MINUTE],
            )
            .unwrap();
            assert!(has_urgent_work(&db).unwrap());
            assert!(has_urgent_work_since(&db, Some(night_t)).unwrap());
        }
    }

    #[test]
    fn review32_didless_cycle_backoff_watermark_rate_updated_ms_and_readonly_digest() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let (jarvis, worker_id) = (f.bot("Jarvis"), testing::id_of("Worker"));
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(&f, "Worker", "Run checks", Options::default());

        let t0 = NOON;
        let t_pre = t0 + 10 * MINUTE;
        let t_report = t0 + HOUR;
        let (_, _, ref worker_term) = f.sessions[1];
        let (task_pre, _) = f.history.start_task("core", worker_term, "Old human ping", None, false, &[]).unwrap();
        let (task_new, _) = f.history.start_task("core", worker_term, "Fresh human ping", None, false, &[]).unwrap();

        // Start a Worker cycle via self_timer (no `signal` log row) so a `did`-less report leaves
        // `last_cycle_ms == None`.
        {
            let db = f.history.db().unwrap();
            db.execute(
                "UPDATE bot_missions SET wake_mode='self_timer', next_ms=?1 WHERE bot=?2",
                params![t0, worker_id],
            )
            .unwrap();
            db.execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![t0 + 24 * HOUR, jarvis.id],
            )
            .unwrap();
        }
        assert_eq!(f.at(t0, advance), 1);
        let (_, tok) = f.typed("Worker", t0);

        // Pre-existing arrival BEFORE the worker's `did`-less report.
        f.history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO person_pending (bot, core_id, address, created_ms, task, prompt, state, created_at_ms)
                 VALUES (?1, 'core', ?2, ?3, ?4, 'Old human ping', 'delivered', ?3)",
                params![worker_id, &worker_term.address, t_pre, task_pre],
            )
            .unwrap();

        // Worker settles via prose JSON with a control-only `did` that `clean()` strips to None ->
        // `log("did")` is skipped, leaving `last_cycle_ms == None` while setting backoff!
        f.replies(
            "Worker",
            t_report,
            &format!(r#"{{"cycle":"{tok}","outcome":"no_progress","value":"no_op","did":"\u0007"}}"#),
        );
        let m = f.mission("Worker");
        assert_eq!(last_cycle_ms(&f.history.db().unwrap(), m.id).unwrap(), None);
        assert_eq!(m.consecutive_low_value, 1);
        assert_eq!(m.backoff_until_ms, Some(t_report + 8 * HOUR));
        assert_eq!(m.updated_ms, t_report);

        // Pre-existing arrival at `t_pre < t_report` must NOT wipe the newly-set backoff!
        assert_eq!(f.at(t_report + 5 * MINUTE, reset_backoff_for_new_deltas), 0);
        assert_eq!(f.mission("Worker").consecutive_low_value, 1);
        assert_eq!(f.mission("Worker").backoff_until_ms, Some(t_report + 8 * HOUR));

        // `rate_by_chief` must update `mission.updated_ms = ctx.now` and advance backoff watermark.
        let t_rate = t_report + 20 * MINUTE;
        f.at(t_rate, |ctx| rate_by_chief(ctx, &jarvis, "Worker", "blocked", Some("Still stuck")))
            .unwrap();
        let m_rated = f.mission("Worker");
        assert_eq!(m_rated.updated_ms, t_rate);
        assert_eq!(m_rated.consecutive_low_value, 2);
        assert_eq!(m_rated.backoff_until_ms, Some(t_rate + 12 * HOUR));

        // Now a genuinely NEW arrival AFTER `t_rate`.
        let t_fresh = t_rate + 10 * MINUTE;
        f.history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO person_pending (bot, core_id, address, created_ms, task, prompt, state, created_at_ms)
                 VALUES (?1, 'core', ?2, ?3, ?4, 'Fresh human ping', 'delivered', ?3)",
                params![worker_id, &worker_term.address, t_fresh, task_new],
            )
            .unwrap();

        // Calling `fleet_digest` alone must NOT mutate SQLite backoff state!
        let _ro_digest = fleet_digest(&f.history.db().unwrap(), &jarvis.id, t_fresh + MINUTE).unwrap();
        assert_eq!(f.mission("Worker").consecutive_low_value, 2);
        assert!(f.mission("Worker").backoff_until_ms.is_some());

        // Calling `advance()` on Jarvis's heartbeat runs `reset_backoff_for_new_deltas`, clearing backoff cleanly.
        f.history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_missions SET next_ms=?1 WHERE bot=?2",
                params![t_fresh + 2 * MINUTE, jarvis.id],
            )
            .unwrap();
        let _ = f.at(t_fresh + 2 * MINUTE, advance);
        assert_eq!(f.mission("Worker").consecutive_low_value, 0);
        assert_eq!(f.mission("Worker").backoff_until_ms, None);
    }

    #[test]
    fn review32_digest_tier_preserves_structured_tags_and_header_counts_expanded_sleepers() {
        let f = Fixture::new(&["Jarvis", "BusyBot", "SleeperCollapsed", "SleeperExpanded"]);
        let jarvis_id = testing::id_of("Jarvis");
        let busy_id = testing::id_of("BusyBot");
        let expanded_id = testing::id_of("SleeperExpanded");
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(&f, "BusyBot", "Ship releases", Options::default());
        person(&f, "SleeperCollapsed", "Standby A", Options::default());
        person(&f, "SleeperExpanded", "Standby B", Options::default());

        let now = NOON + 72 * HOUR;
        let collapsed_bot = f.bot("SleeperCollapsed");
        let expanded_bot = f.bot("SleeperExpanded");
        let (_, _, ref busy_term) = f.sessions[1];
        let (_, _, ref expanded_term) = f.sessions[3];
        let (busy_task, _) = f.history.start_task("core", busy_term, "Need update", None, false, &[]).unwrap();
        let (exp_task, _) = f.history.start_task("core", expanded_term, "Wake sleeper", None, false, &[]).unwrap();
        {
            let db = f.history.db().unwrap();
            testing::set_sleeping(&db, &collapsed_bot, true, now - HOUR).unwrap();
            testing::set_sleeping(&db, &expanded_bot, true, now - HOUR).unwrap();
            // Wake SleeperExpanded via a new human message.
            db.execute(
                "INSERT INTO person_pending (bot, core_id, address, created_ms, task, prompt, state, created_at_ms)
                 VALUES (?1, 'core', ?2, ?3, ?4, 'Wake sleeper', 'pending', ?3)",
                params![expanded_id, &expanded_term.address, now - 5 * MINUTE, exp_task],
            )
            .unwrap();
            // Load BusyBot with long free-text titles + next_step AND structured tags (rev, new, missed, stale)
            // so tier 1 `(24, 24, 32)` exceeds 160 chars and MUST drop titles via tighter tiers instead of
            // truncating structured tags at 160 chars!
            db.execute(
                "UPDATE bot_missions SET missed=2, next_step=?1 WHERE bot=?2",
                params!["Finish very long next step description that overflows tier one easily", busy_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Very long ready todo title exceeding twenty four chars', 'queued', 'bot', ?2, ?2),
                        (?1, 'Very long stale todo title exceeding twenty four chars', 'in_progress', 'bot', ?3, ?3),
                        (?1, 'Orphaned review item', 'in_review', 'bot', ?3, ?3)",
                params![busy_id, now - HOUR, now - 52 * HOUR],
            )
            .unwrap();
            db.execute(
                "INSERT INTO person_pending (bot, core_id, address, created_ms, task, prompt, state, created_at_ms)
                 VALUES (?1, 'core', ?2, ?3, ?4, 'Need update', 'pending', ?3)",
                params![busy_id, &busy_term.address, now - 10 * MINUTE, busy_task],
            )
            .unwrap();
        }

        let digest = fleet_digest(&f.history.db().unwrap(), &jarvis_id, now).unwrap();
        // Header must reflect total sleeping (1 collapsed + 1 expanded = 2 sleeping; 1 + 2 = 3 bots).
        assert!(
            digest.text.contains("1 awake, 2 sleeping (1 expanded)"),
            "expected accurate awake + sleeping header:\n{}",
            digest.text
        );
        let busy_line = digest
            .text
            .lines()
            .find(|l| l.starts_with("- BusyBot |"))
            .expect("BusyBot line missing");
        assert!(
            busy_line.chars().count() <= FLEET_DIGEST_LINE_MAX_CHARS,
            "BusyBot line exceeded 160 chars ({}): {busy_line}",
            busy_line.chars().count()
        );
        // Structured tags MUST survive compact-tier downgrade!
        assert!(busy_line.contains("rev:1(stale:52h)"), "lost rev tag: {busy_line}");
        assert!(busy_line.contains("new:person=1"), "lost new tag: {busy_line}");
        assert!(busy_line.contains("missed:2"), "lost missed tag: {busy_line}");
        assert!(busy_line.contains("stale:1(52.0h"), "lost stale tag: {busy_line}");

        // Edge case: when ALL sleeping bots are expanded (0 collapsed), header must still report sleeping count.
        testing::set_sleeping(&f.history.db().unwrap(), &collapsed_bot, false, now).unwrap();
        let digest2 = fleet_digest(&f.history.db().unwrap(), &jarvis_id, now).unwrap();
        assert!(
            digest2.text.contains("2 awake, 1 sleeping (1 expanded)"),
            "header must still report expanded sleeper when collapsed_sleeping is empty:\n{}",
            digest2.text
        );
    }

    #[test]
    fn review32_cleanup_value_guard_allows_reopened_in_review_and_rejects_new_backlog() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let (jarvis, worker) = (f.bot("Jarvis"), f.bot("Worker"));
        person(&f, "Jarvis", "Coordinate fleet", Options::default());
        person(&f, "Worker", "Ship features", Options::default());

        let t0 = NOON;
        let orphan_id: i64 = f
            .history
            .db()
            .unwrap()
            .query_row(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Orphaned review task', 'in_review', 'bot', ?2, ?2) RETURNING id",
                params![worker.id, t0 - 60 * HOUR],
                |r| r.get(0),
            )
            .unwrap();

        // 1. Cleanup wake where worker ONLY creates a brand-new queued todo (avoiding cleanup of orphan)
        //    -> must STILL be downgraded to `no_op`!
        f.at(t0, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Audit in_review"), true, &[]))
            .unwrap();
        let (_, tok1) = f.typed("Worker", t0);
        f.history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Brand new backlog item', 'queued', 'bot', ?2, ?2)",
                params![worker.id, t0 + MINUTE],
            )
            .unwrap();
        f.at(t0 + 2 * MINUTE, |ctx| {
            report_direct(
                ctx,
                &worker,
                &format!(r#"{{"cycle":"{tok1}","outcome":"progress","value":"productive","did":"Added new todo"}}"#),
            )
        })
        .unwrap();
        assert_eq!(f.mission("Worker").last_cycle_value, Some(CycleValue::NoOp));
        assert_eq!(f.mission("Worker").consecutive_low_value, 1);

        // 2. Cleanup wake where worker reopens the orphaned `in_review` todo to `in_progress`
        //    -> legitimate cleanup progress! Must stay `productive` and clear backoff.
        let t1 = t0 + 25 * HOUR;
        f.at(t1, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Reopen orphan"), true, &[]))
            .unwrap();
        let (_, tok2) = f.typed("Worker", t1);
        super::super::todos::transition(
            &f.history.db().unwrap(),
            &worker.id,
            orphan_id,
            "in_progress",
            Some("Reopened after audit"),
            None,
            t1 + MINUTE,
        )
        .unwrap()
        .unwrap();
        f.at(t1 + 2 * MINUTE, |ctx| {
            report_direct(
                ctx,
                &worker,
                &format!(r#"{{"cycle":"{tok2}","outcome":"progress","value":"productive","did":"Reopened orphaned in_review todo"}}"#),
            )
        })
        .unwrap();
        assert_eq!(f.mission("Worker").last_cycle_value, Some(CycleValue::Productive));
        assert_eq!(f.mission("Worker").consecutive_low_value, 0);
        assert_eq!(f.mission("Worker").backoff_until_ms, None);

        // 3. Also verify reopening an orphaned `in_review` todo to `queued` counts as productive.
        let t2 = t1 + 25 * HOUR;
        let orphan2_id: i64 = f
            .history
            .db()
            .unwrap()
            .query_row(
                "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms)
                 VALUES (?1, 'Second orphan', 'in_review', 'bot', ?2, ?2) RETURNING id",
                params![worker.id, t2 - 60 * HOUR],
                |r| r.get(0),
            )
            .unwrap();
        f.at(t2, |ctx| wake_by_chief(ctx, &jarvis, "Worker", Some("Requeue orphan"), true, &[]))
            .unwrap();
        let (_, tok3) = f.typed("Worker", t2);
        super::super::todos::transition(
            &f.history.db().unwrap(),
            &worker.id,
            orphan2_id,
            "queued",
            Some("Needs follow-up"),
            None,
            t2 + MINUTE,
        )
        .unwrap()
        .unwrap();
        f.at(t2 + 2 * MINUTE, |ctx| {
            report_direct(
                ctx,
                &worker,
                &format!(r#"{{"cycle":"{tok3}","outcome":"progress","value":"productive","did":"Requeued orphaned in_review todo"}}"#),
            )
        })
        .unwrap();
        assert_eq!(f.mission("Worker").last_cycle_value, Some(CycleValue::Productive));
    }

    #[test]
    fn unanswered_helpers_query_plan_never_scans_journal_or_helpers() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let db = f.history.db().unwrap();
        let plan: Vec<String> = db
            .prepare(&format!("EXPLAIN QUERY PLAN {UNANSWERED_HELPERS_SQL}"))
            .unwrap()
            .query_map(params!["bot-1", "Worker"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!plan.is_empty());
        for step in &plan {
            for forbidden in ["SCAN j", "SCAN p", "SCAN h", "SCAN journal", "SCAN helpers"] {
                assert!(
                    !step.starts_with(forbidden),
                    "unanswered_helpers must stay index-backed, got `{step}` in plan: {plan:?}"
                );
            }
        }
    }

    #[test]
    fn unanswered_helpers_matches_agent_and_parent_bot_deduplicated() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let worker = f.bot("Worker");
        let db = f.history.db().unwrap();

        // Parent launch owned by Worker agent.
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key)
             VALUES (100, 'c', 'a', 1, ?1, 'task', 'sent', 'parent', 1000, 'parent-k1')",
            params![worker.agent_name],
        )
        .unwrap();
        // Another parent launch with a different agent (so match relies on parent_bot_id).
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key)
             VALUES (101, 'c', 'a', 2, 'OldName', 'task', 'sent', 'parent2', 1001, 'parent-k2')",
            [],
        )
        .unwrap();

        // Helper 200 matches BOTH p.agent and j.parent_bot_id -> must be deduplicated to 1 row.
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key, parent_bot_id)
             VALUES (200, 'c', 'h1', 10, 'h1', 'task', 'pending', 'work', 1010, 'hk-both', ?1)",
            params![worker.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model) VALUES (200, 'parent-k1', 'h1', 'medium', 't', 'm')",
            [],
        )
        .unwrap();

        // Helper 201 matches only via parent_bot_id.
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key, parent_bot_id)
             VALUES (201, 'c', 'h2', 11, 'h2', 'task', 'sent', 'work', 1011, 'hk-botid', ?1)",
            params![worker.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model) VALUES (201, 'parent-k2', 'h2', 'medium', 't', 'm')",
            [],
        )
        .unwrap();

        // Helper 202 has state = 'not_sent' -> excluded.
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key, parent_bot_id)
             VALUES (202, 'c', 'h3', 12, 'h3', 'task', 'not_sent', 'work', 1012, 'hk-notsent', ?1)",
            params![worker.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model) VALUES (202, 'parent-k1', 'h3', 'medium', 't', 'm')",
            [],
        )
        .unwrap();

        // Helper 203 has terminal bot_todos row -> excluded.
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key, parent_bot_id)
             VALUES (203, 'c', 'h4', 13, 'h4', 'task', 'sent', 'work', 1013, 'hk-done', ?1)",
            params![worker.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model) VALUES (203, 'parent-k1', 'h4', 'medium', 't', 'm')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_todos (bot, title, status, source, created_ms, updated_ms, helper_launch)
             VALUES (?1, 'done helper', 'done', 'helper', 1013, 1014, 203)",
            params![worker.id],
        )
        .unwrap();

        // Helper 204 has a reply -> excluded.
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, launch_key, parent_bot_id)
             VALUES (204, 'c', 'h5', 14, 'h5', 'task', 'sent', 'work', 1014, 'hk-replied', ?1)",
            params![worker.id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model) VALUES (204, 'parent-k1', 'h5', 'medium', 't', 'm')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, core_id, address, created_ms, agent, kind, state, text, at_ms, reply_for)
             VALUES (205, 'c', 'h5', 14, 'h5', 'reply', 'sent', 'answer', 1015, 'hk-replied')",
            [],
        )
        .unwrap();

        let mut got = unanswered_helpers(&db, &worker.id, &worker.agent_name).unwrap();
        got.sort();
        assert_eq!(
            got,
            vec![
                (Some("hk-both".to_owned()), true),
                (Some("hk-botid".to_owned()), false),
            ]
        );
    }

    #[test]
    fn mission_outbox_and_person_pending_queries_use_covering_indexes() {
        let f = Fixture::new(&["Jarvis", "Worker"]);
        let db = f.history.db().unwrap();
        let explain = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> Vec<String> {
            db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(args, |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };

        let p1 = explain(
            "SELECT max(created_ms) FROM bot_outbox WHERE mission=?1 AND state IN ('typed','typing','pending')",
            &[&1i64],
        );
        assert!(
            p1.iter().any(|s| s.contains("bot_outbox_by_mission")),
            "last_cycle_start_ms must use bot_outbox_by_mission, got {p1:?}"
        );

        let p2 = explain(
            "SELECT max(coalesce(typed_ms, created_ms)) FROM bot_outbox WHERE mission=?1 AND state IN ('typed','typing','pending')",
            &[&1i64],
        );
        assert!(
            p2.iter().any(|s| s.contains("bot_outbox_by_mission")),
            "last_wake_ms outbox query must use bot_outbox_by_mission, got {p2:?}"
        );

        let p3 = explain(
            "SELECT count(*) FROM person_pending WHERE bot = ?1 AND created_at_ms > ?2",
            &[&"bot-1", &0i64],
        );
        assert!(
            p3.iter().any(|s| s.contains("person_pending_by_bot_created")),
            "new_delta_for_bot person_pending query must use person_pending_by_bot_created, got {p3:?}"
        );
    }
}
