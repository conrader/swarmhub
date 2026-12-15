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
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

const OBJECTIVE_CHARS: usize = 2_000;
const TEXT_CHARS: usize = 800;
/// A cycle every four hours when nobody chose a rhythm.
pub(crate) const DEFAULT_INTERVAL: i64 = 4 * 3_600;
const MIN_INTERVAL: i64 = 900;
const MAX_INTERVAL: i64 = 7 * 86_400;
const MAX_BUDGET_USD: f64 = 10_000.0;
/// A cycle that was typed and has no reply after this long is missed; its late report still counts.
const CYCLE_MS: i64 = 2 * 3_600_000;
/// Missed cycles in a row after which the mission pauses: the agent does not work.
const MISSED_PAUSE: i64 = 3;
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
/// A cycle is typed as one task: Core takes at most 16 KB.
pub(super) const REQUEST_BYTES: usize = crate::core::MAX_TASK_BYTES - 1;
/// Enough for the short cycle that fetches its context via MCP.
pub(super) const MIN_REQUEST_BYTES: usize = 512;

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
    /// `did`, `learned`, `note`, `question`, `missed`, `signal` or `changed`.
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
    /// `active`, `paused` or `stopped`.
    pub state: String,
    /// Why it is paused: `person`, `budget` (until tomorrow) or `silent` (its agent gave no results).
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
}

const MISSION: &str = "id,bot,objective,state,pause,interval_seconds,daily_budget_usd,cycle,next_ms,attempt,late_attempt,outbox,tries,reporting,stalls,missed,detail,next_step,spend_day,spent_today_usd,last_spend_usd,report_due_ms,changed_ms,created_ms,updated_ms,format_retried";

fn read_mission(row: &Row<'_>) -> rusqlite::Result<Mission> {
    let attempt: Option<String> = row.get(9)?;
    let reporting: i64 = row.get(13)?;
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
        metrics: Vec::new(),
    })
}

fn save(ctx: &Ctx<'_>, mission: &Mission) -> rusqlite::Result<()> {
    ctx.db.execute(
        "UPDATE bot_missions SET objective=?2,state=?3,pause=?4,interval_seconds=?5,daily_budget_usd=?6,cycle=?7,
                next_ms=?8,attempt=?9,late_attempt=?10,outbox=?11,tries=?12,reporting=?13,stalls=?14,missed=?15,
                detail=?16,next_step=?17,spend_day=?18,spent_today_usd=?19,last_spend_usd=?20,report_due_ms=?21,
                changed_ms=?22,updated_ms=?23,format_retried=?24 WHERE id=?1",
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
            mission.format_retried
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

fn metrics(db: &rusqlite::Connection, mission: i64, now: i64) -> rusqlite::Result<Vec<Metric>> {
    let rows: Vec<(String, String, f64, i64)> = db
        .prepare_cached("SELECT name,unit,value,at_ms FROM bot_mission_metrics WHERE mission=?1 ORDER BY id")?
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
    fn format_request(token: &str) -> String {
        format!(r#"Reply with ONLY the one-line JSON report for this cycle ({{"cycle":"{token}","outcome":"…","did":"…"}}). Report the work already done."#)
    }

    /// What is typed into the bot's agent for the cycle with this token.
    fn request(&self, ctx: &Ctx<'_>, bot: &Bot, token: &str, budget: usize) -> rusqlite::Result<String> {
        let db = ctx.db;
        let mut text = format!(
            "[Mission cycle {}, from SwarmHub] Your standing mission: {}\n\
             (The person did not write this now. A mission is a lasting direction, not a task that ends: SwarmHub brings you back to it every {}, around the clock. This is one cycle.)\n",
            self.cycle,
            self.objective,
            every(self.interval_seconds)
        );
        if bot.main {
            text.push_str(
                "You are the person's chief of staff. Your cycle is about the whole team, not specialist work: do not do what a specialist bot owns.\n\
                 This cycle: 1) answer open mission questions that are yours to decide with a tell to that bot, and collect the ones only the person can decide into one batch for him; \
                 2) for a mission that stalls, misses cycles or is paused, find out why and unblock or redirect its bot; \
                 3) settle overlap or conflict between missions, and set or change a bot's mission (MCP `mission_set` with `bot`) when the person's interest calls for it; \
                 4) pass on what arrived (mail, WhatsApp, events, numbers) to the bot whose mission it serves.\n",
            );
        } else {
            text.push_str(
                "This cycle: 1) read what changed since the last one: your mission journal below, new messages and what arrived for you (mail, WhatsApp, events, numbers you can read); \
                 2) choose the most valuable authorized action toward the mission and do it now, the largest useful one; \
                 3) record what you learned.\n",
            );
        }
        text.push_str(&format!(
            "Your standing rules say what needs the person's yes. An approval applies only to its stated action. Never retry or substitute a denied action. Do not wait idle for an answer: work on something else for the mission meanwhile.\n\
             End your reply with one JSON line for this cycle (or call the `mission_report` MCP tool):\n\
             {{\"cycle\":\"{token}\",\"outcome\":\"progress|no_progress|blocked\",\"did\":\"what you did and its concrete result\",\"next\":\"what the next cycle should start with\",\"learned\":\"optional: a fact or decision worth keeping\",\"question\":\"only when blocked: the one decision you need\",\"metrics\":[{{\"name\":\"GitHub stars\",\"value\":14,\"unit\":\"stars\"}}]}}\n\
             progress needs a concrete new result; requests, handoffs and status checks alone are no_progress. blocked means a decision is needed: ask once in `question` and still do other work. Report the numbers the mission is judged by in `metrics`, under the same names every cycle.\n\
             Keep durable facts, decisions and rulings with MCP `mission_note`: a later session of yours remembers only what the journal holds.\n{}",
            super::notes::STILL_WAITING
        ));
        if self.stalls >= STALL_REVIEW {
            text.push_str(&format!(
                "\nThe last {} cycles brought nothing new. Before acting, review the approach: name what has not worked, choose a different one, and put that decision in `learned`.",
                self.stalls
            ));
        }
        if self.reporting {
            text.push_str(if bot.main {
                "\nThe weekly report is due. Before the JSON line, write the person one report for the whole team: per mission what moved (its numbers now and a week ago), what is stuck, and the decisions you need from him."
            } else {
                "\nThe weekly report is due. Before the JSON line, write a short report: what moved, the numbers now and a week ago, what you will try next, and anything you need."
            });
        }
        if let Some(budget) = self.daily_budget_usd {
            text.push_str(&format!("\nDaily budget: ${:.2} of ${budget:.2} spent today.", self.spent_today_usd));
        }
        let metrics = metrics(db, self.id, ctx.now)?;
        if !metrics.is_empty() {
            text.push_str("\nMetrics so far:");
            for metric in &metrics {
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
        if text.len() > budget {
            // The objective or metrics alone can take thousands of UTF-8 bytes.
            return Ok(format!(
                "[Mission cycle {}, from SwarmHub] Read `mission_status` for your direction, journal and numbers{}. Follow your standing rules, do the next authorized action and call `mission_report` with cycle \"{token}\", outcome and did.{}{} {}",
                self.cycle, if bot.main { " and `mission_board` for the team" } else { "" },
                if self.reporting { " Write the weekly report for the person." } else { "" },
                if self.stalls >= STALL_REVIEW { " Review the stalled approach first." } else { "" },
                super::notes::STILL_WAITING_SHORT
            ));
        }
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
        // The journal and the board share what the fixed part leaves of one task.
        let room = budget - text.len();
        let board_room = if bot.main { BOARD_CHARS.min(room / 2) } else { 0 };
        let mut left = JOURNAL_CHARS.min(room - board_room);
        let mut section = |text: &mut String, title: &str, entries: Vec<Entry>| {
            if left <= title.len() { return; }
            left -= title.len();
            let mut lines = Vec::new();
            // Newest first while the room lasts, then shown oldest first.
            for entry in entries {
                let line = format!("\n- [cycle {}, {}] {}: {}", entry.cycle, notes::clock(entry.at_ms, ctx.zone), entry.kind, entry.text);
                if line.len() > left {
                    break;
                }
                left -= line.len();
                lines.push(line);
            }
            if !lines.is_empty() {
                text.push_str(title);
                lines.iter().rev().for_each(|line| text.push_str(line));
            }
        };
        section(&mut text, "\nWhat you learned and decided (keep using it):", kept);
        section(&mut text, "\nRecent cycles:", recent);
        let heading = "\nMission board (every other bot's mission):\n";
        if board_room >= heading.len() + 60 {
            text.push_str(heading);
            text.push_str(&board(db, Some(&bot.id), board_room - heading.len() - 60)?);
        }
        Ok(text)
    }

    /// A cycle brought no report. After a few in a row the mission pauses: its agent does not work.
    fn miss(&mut self, ctx: &Ctx<'_>, why: &str) -> rusqlite::Result<()> {
        self.missed += 1;
        self.attempt = None;
        self.detail = why.chars().take(TEXT_CHARS).collect();
        self.next_ms = ctx.now + self.interval_seconds * 1_000;
        log(ctx, self, "missed", why)?;
        if self.missed >= MISSED_PAUSE && self.state == "active" {
            self.state = "paused".into();
            self.pause = Some("silent".into());
            let name = notes::line(&super::name_of(ctx.db, &self.bot));
            told(
                ctx,
                self,
                &format!("Mission paused: {} cycles in a row brought no result. {why} Resume it when {name}'s agent works again.", self.missed),
                true,
            )?;
            tell_chief(
                ctx,
                &self.bot,
                &format!("mission:{}:silent:{}", self.id, self.cycle),
                &format!("The mission of the bot {name} paused: {} cycles in a row brought no result. Read {name}'s terminal for what its agent is doing or waiting on.", self.missed),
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
        self.detail = did;
        self.next_step = report.next.as_deref().and_then(|next| clean(next, TEXT_CHARS)).unwrap_or_default();
        self.next_ms = ctx.now + self.interval_seconds * 1_000;
        if self.reporting {
            self.report_due_ms = ctx.now + REPORT_MS;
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
    if let Some(interval) = options.interval_seconds
        && !(MIN_INTERVAL..=MAX_INTERVAL).contains(&interval)
    {
        return Err("Set a rhythm between 15 minutes and 7 days.".into());
    }
    if let Some(budget) = options.daily_budget_usd
        && (!budget.is_finite() || budget <= 0.0 || budget > MAX_BUDGET_USD)
    {
        return Err(format!("Set a daily budget above $0 and at most ${MAX_BUDGET_USD:.0}."));
    }
    Ok(objective.to_owned())
}

/// Sets the bot's mission, or changes the one it has: the journal and the metrics stay. The person sets the
/// rhythm and the budget; a bot changes only the direction, says why, and the person is told.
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
    let name = notes::line(&bot.name);
    if bot.sleeping && !matches!(author, Author::Person) {
        return Ok(Err("This bot is sleeping until woken.".into()));
    }
    if !matches!(author, Author::Person) && !bot.takes_initiative
        || matches!(author, Author::Chief(chief, _) if !chief.takes_initiative)
    {
        return Ok(Err("Takes initiative is off. Only the person can set this mission.".into()));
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
                if let Some(interval) = options.interval_seconds {
                    // A shorter rhythm brings the next cycle forward.
                    mission.next_ms = mission.next_ms.min(ctx.now + interval * 1_000);
                    mission.interval_seconds = interval;
                }
                if options.no_budget {
                    mission.daily_budget_usd = None;
                } else if options.daily_budget_usd.is_some() {
                    mission.daily_budget_usd = options.daily_budget_usd;
                }
                if mission.pause.as_deref() == Some("budget")
                    && mission.daily_budget_usd.is_none_or(|budget| mission.spent_today_usd < budget)
                {
                    mission.state = "active".into();
                    mission.pause = None;
                }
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
            let id: i64 = ctx.db.query_row(
                "INSERT INTO bot_missions (bot,objective,interval_seconds,daily_budget_usd,next_ms,report_due_ms,changed_ms,created_ms,updated_ms)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?5,?5) RETURNING id",
                params![
                    bot.id,
                    objective,
                    interval,
                    if options.no_budget { None } else { options.daily_budget_usd },
                    ctx.now,
                    ctx.now + REPORT_MS,
                    by.as_ref().map(|_| ctx.now)
                ],
                |row| row.get(0),
            )?;
            let mission = one(ctx.db, id)?.expect("the mission was just saved");
            if let Some(who) = &by {
                log(ctx, &mission, "changed", &format!("Mission set by {who}. Reason: {reason}"))?;
                told(
                    ctx,
                    &mission,
                    &format!("{who} set {name}'s mission: {} Reason: {reason} {name} works on it every {}. Change or stop it in the mission panel.", plans::one_line(&objective, 400), every(interval)),
                    true,
                )?;
            }
            id
        }
    };
    Ok(Ok(one(ctx.db, id)?.expect("the mission exists")))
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

/// The person pauses the mission. A cycle its agent is already working on is not interrupted.
pub(crate) fn pause(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<Option<Mission>> {
    let Some(mut mission) = live(ctx.db, bot)?.filter(|mission| mission.pause.as_deref() != Some("person")) else {
        return Ok(None);
    };
    drop_pending(ctx, mission.id)?;
    mission.state = "paused".into();
    mission.pause = Some("person".into());
    save(ctx, &mission)?;
    one(ctx.db, mission.id)
}

/// A paused mission goes on with its next cycle now.
pub(crate) fn resume(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<Option<Mission>> {
    let Some(mut mission) = live(ctx.db, bot)?.filter(|mission| mission.state == "paused") else {
        return Ok(None);
    };
    mission.missed = 0;
    if mission.spend_day.as_deref() != Some(&day(ctx.now)) {
        mission.spend_day = Some(day(ctx.now));
        mission.spent_today_usd = 0.0;
    }
    if mission.daily_budget_usd.is_some_and(|budget| mission.spent_today_usd >= budget) {
        mission.pause = Some("budget".into());
        save(ctx, &mission)?;
        return one(ctx.db, mission.id);
    }
    mission.state = "active".into();
    mission.pause = None;
    mission.next_ms = ctx.now;
    save(ctx, &mission)?;
    one(ctx.db, mission.id)
}

/// The next cycle of an active mission is due now.
pub(crate) fn run_now(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<Option<Mission>> {
    let Some(mut mission) = live(ctx.db, bot)?.filter(|mission| mission.state == "active" && mission.attempt.is_none()) else {
        return Ok(None);
    };
    mission.next_ms = ctx.now;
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
    mission.detail = "Stopped by you.".into();
    save(ctx, &mission)?;
    one(ctx.db, mission.id)
}

/// One cutover per workspace, in the same transaction as admission. Within each collision group,
/// never advance a deadline or reschedule a running, suspended or over-budget cycle.
fn spread_four_hour_missions(ctx: &Ctx<'_>) -> rusqlite::Result<()> {
    if ctx.db.execute("INSERT OR IGNORE INTO bot_state(key,value) VALUES('mission_spread_v1',?1)", [ctx.now])? == 0 {
        return Ok(());
    }
    let rows = ctx.db.prepare_cached(
        "SELECT m.id,m.next_ms FROM bot_missions m JOIN bots b ON b.id=m.bot
         WHERE m.state='active' AND m.attempt IS NULL AND m.interval_seconds=?1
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
           AND ((m.state='active' AND m.next_ms<=?1) OR (m.state='paused' AND m.pause='budget'
                AND (m.spend_day IS NOT ?2 OR m.spent_today_usd<m.daily_budget_usd)))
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
             WHERE attempt IS NULL AND NOT EXISTS(SELECT 1 FROM bots WHERE id=bot_missions.bot AND (NOT takes_initiative OR sleeping) AND removed_ms IS NULL)
             AND ((state='active' AND next_ms<=?1) OR (state='paused' AND pause='budget' AND spent_today_usd < daily_budget_usd))
             ORDER BY next_ms,id LIMIT 64"
        ))?
        .query_map([ctx.now], read_mission)?
        .collect::<Result<_, _>>()?;
    // Consume this sample at most once, but still process removals and budget pauses for the rest.
    let mut sample = if !due.is_empty() && admission_open(ctx.db, ctx.now)? { agents } else { None };
    let mut admitted = 0;
    for mut mission in due {
        let Some(bot) = super::one(ctx.db, &mission.bot)? else {
            mission.state = "stopped".into();
            mission.pause = None;
            mission.detail = "The bot was removed.".into();
            save(ctx, &mission)?;
            continue;
        };
        if mission.state == "paused" {
            // Paused for the day's budget: a new day starts with a new one.
            mission.state = "active".into();
            mission.pause = None;
            mission.next_ms = mission.next_ms.min(ctx.now);
        }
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
            mission.state = "paused".into();
            mission.pause = Some("budget".into());
            save(ctx, &mission)?;
            told(
                ctx,
                &mission,
                &format!("Mission paused until tomorrow: today's budget is used (${:.2} of ${budget:.2}).", mission.spent_today_usd),
                false,
            )?;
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
        return Ok(Err("Send cycle, outcome (progress, no_progress or blocked) and did; next, learned, question and metrics are optional.".into()));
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
    Ok(Ok(format!(
        "Recorded the report for mission cycle {}. The next cycle is due {}.",
        mission.cycle,
        notes::clock(mission.next_ms, ctx.zone)
    )))
}

/// The bot keeps a fact or decision in its mission's journal.
pub(crate) fn note(ctx: &Ctx<'_>, bot: &Bot, text: &str) -> rusqlite::Result<Result<String, String>> {
    let Some(mission) = live(ctx.db, &bot.id)? else {
        return Ok(Err("This bot has no mission to keep a note for.".into()));
    };
    if clean(text, TEXT_CHARS).is_none() {
        return Ok(Err(format!("Give the note in plain text of at most {TEXT_CHARS} characters.")));
    }
    log(ctx, &mission, "note", text)?;
    Ok(Ok("Kept in the mission journal. Every later cycle reads it.".into()))
}

/// A bot sets or changes a mission: its own, or as chief of staff another bot's.
pub(crate) fn set_by_bot(
    ctx: &Ctx<'_>,
    bot: &Bot,
    objective: &str,
    reason: &str,
    target: Option<&str>,
) -> rusqlite::Result<Result<String, String>> {
    let other = match target.map(str::trim).filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case(&bot.name)) {
        None => None,
        Some(_) if !bot.main => {
            return Ok(Err("Only the chief of staff (the main bot) sets another bot's mission. Suggest it to that bot or to the main bot.".into()));
        }
        Some(name) => {
            let found = super::all(ctx.db)?.into_iter().find(|other| other.name.eq_ignore_ascii_case(name));
            match found {
                Some(other) => Some(other),
                None => return Ok(Err(format!("There is no bot named {}.", notes::line(name)))),
            }
        }
    };
    let set = match &other {
        Some(other) => set(ctx, other, objective, &Options::default(), Author::Chief(bot, reason))?,
        None => set(ctx, bot, objective, &Options::default(), Author::Bot(reason))?,
    };
    Ok(set.map(|mission| {
        format!(
            "The mission of {} is now: {} The person was told. Cycles come every {}.",
            notes::line(&other.as_ref().map_or(bot.name.clone(), |other| other.name.clone())),
            mission.objective,
            every(mission.interval_seconds)
        )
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
pub(crate) fn board(db: &rusqlite::Connection, except: Option<&str>, limit: usize) -> rusqlite::Result<String> {
    let missions: Vec<Mission> = db
        .prepare_cached(&format!("SELECT {MISSION} FROM bot_missions WHERE state IN ('active','paused') ORDER BY id"))?
        .query_map([], read_mission)?
        .collect::<Result<_, _>>()?;
    let mut lines: Vec<String> = Vec::new();
    let others: Vec<&Mission> = missions.iter().filter(|mission| Some(mission.bot.as_str()) != except).collect();
    let mut used = 0;
    for (at, mission) in others.iter().enumerate() {
        let name = notes::line(&super::name_of(db, &mission.bot));
        let state = match (mission.state.as_str(), mission.pause.as_deref()) {
            ("paused", Some(why)) => format!("paused ({why})"),
            (state, _) => state.to_owned(),
        };
        let mut line = format!(
            "- {name} [{state}, cycle {}, every {}]: {}",
            mission.cycle,
            every(mission.interval_seconds),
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
        Some(mission) => format!(
            "\n- Your standing mission: {} SwarmHub brings you back to it every {} (a mission cycle). Keep durable facts and decisions with MCP `mission_note`; `mission_status` shows the journal. If the person's interest calls for a different direction, change it with `mission_set` and say why: he is told.",
            plans::one_line(&mission.objective, 600),
            every(mission.interval_seconds)
        ),
        None => "\n- You have no standing mission. A mission is a lasting direction you work on in cycles around the clock; unlike a goal it does not end. When the person gives you one, record it with MCP `mission_set` (objective, reason).".into(),
    };
    if bot.main {
        line.push_str("\n- You are the person's chief of staff: the other bots' mission questions and stalled missions come to you first. `mission_board` shows every bot's mission. Answer what is yours to decide, bring the person only what he must decide, in one batch, and set or change a bot's mission with `mission_set` when his interest calls for it.");
    }
    Ok(line)
}

/// Human-readable summary of a bot's mission, for MCP `mission_status`.
pub(crate) fn status_text(ctx: &Ctx<'_>, bot: &Bot) -> rusqlite::Result<String> {
    let stale = super::playbooks::stale_status(ctx.db, &bot.id, ctx.now)?;
    let Some(mission) = latest(ctx.db, &bot.id, ctx.now)? else {
        return Ok(if stale.is_empty() { "This bot has no mission.".into() } else { format!("This bot has no mission.\n{stale}") });
    };
    let mut lines = vec![format!(
        "Mission #{} · state: {}{} · cycle {} · every {} · next cycle {}",
        mission.id,
        mission.state,
        mission.pause.as_deref().map_or(String::new(), |why| format!(" ({why})")),
        mission.cycle,
        every(mission.interval_seconds),
        notes::clock(mission.next_ms, ctx.zone)
    )];
    if !stale.is_empty() { lines.push(stale); }
    lines.push(format!("Objective: {}", mission.objective));
    if let Some(budget) = mission.daily_budget_usd {
        lines.push(format!("Daily budget: ${:.2} of ${budget:.2} spent today", mission.spent_today_usd));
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
            Self { _scratch: scratch, history, set: Settings::default(), sessions }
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

    #[test]
    fn four_hour_cutover_spreads_future_collisions_once_without_wakes() {
        let names = ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L"];
        let f = Fixture::new(&names);
        for name in names {
            person(&f, name, "Check sources", Options::default());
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
            let mission = person(&f, name, "Check sources", Options::default());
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
    fn cutover_excludes_sleeping_disabled_paused_and_over_budget_missions() {
        let f = Fixture::new(&["Owner", "Sleeping", "Disabled", "Paused", "Spent"]);
        for name in ["Owner", "Sleeping", "Disabled", "Paused", "Spent"] {
            person(&f, name, "Check sources", Options::default());
        }
        let sleeping = f.bot("Sleeping");
        f.at(NOON, |ctx| {
            testing::set_sleeping(ctx.db, &sleeping, true, ctx.now)?;
            ctx.db.execute("UPDATE bots SET takes_initiative=0 WHERE id=?1", [testing::id_of("Disabled")])?;
            pause(ctx, &testing::id_of("Paused"))?;
            ctx.db.execute("UPDATE bot_missions SET spend_day=?1,daily_budget_usd=1,spent_today_usd=1 WHERE bot=?2",
                params![day(ctx.now), testing::id_of("Spent")])?;
            Ok(())
        });
        assert_eq!(f.at(NOON, advance), 1);
        assert!(f.mission("Owner").running);
        for name in ["Sleeping", "Disabled", "Paused", "Spent"] {
            let held = f.mission(name);
            assert_eq!((held.next_ms, held.cycle, held.running), (NOON, 0, false));
        }
        assert_eq!(f.mission("Spent").pause.as_deref(), Some("budget"));
        assert!(!f.at(NOON + MINUTE, |ctx| needs_capacity(ctx.db, ctx.now)));
    }

    #[test]
    fn eight_due_missions_stagger_and_each_runs_once() {
        let names = ["A", "B", "C", "D", "E", "F", "G", "H"];
        let f = Fixture::new(&names);
        for name in names {
            person(&f, name, "Check sources", Options::default());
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
            person(&f, name, "Check sources", Options::default());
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
        person(&f, "Growth", "Monitor counts", Options::default());
        let metrics = r#","metrics":[{"name":"checks","value":12}]"#;
        for (n, tool) in [false, true].into_iter().enumerate() {
            let now = NOON + n as i64 * 10 * HOUR;
            f.cycle("Growth", now, "no_progress", "Nothing new", r#","metrics":[{"name":" ","value":0}]"#);
            assert_eq!(f.mission("Growth").stalls, 1);
            if tool {
                assert_eq!(f.at(now + 5 * HOUR, advance), 1);
                let (_, token) = f.typed("Growth", now + 5 * HOUR);
                let report = format!(r#"{{"cycle":"{token}","outcome":"no_progress","did":"Measured"{metrics}}}"#);
                f.at(now + 5 * HOUR, |ctx| report_direct(ctx, &bot, &report)).unwrap();
                f.replies("Growth", now + 5 * HOUR + MINUTE, "Measured.");
            } else {
                f.cycle("Growth", now + 5 * HOUR, "no_progress", "Measured", metrics);
            }
            assert_eq!(f.mission("Growth").stalls, 0);
        }
        f.cycle("Growth", NOON + 20 * HOUR, "failed", "Check failed", metrics);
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
        person(&f, "Growth", "Make the app known", Options::default());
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
        assert_eq!(f.at(NOON + 2 * MINUTE, advance), 1);
        let (text, _) = f.typed("Jarvis", NOON + 2 * MINUTE);
        assert!(text.contains("You are the person's chief of staff"), "{text}");
        assert!(text.contains("- Growth [active, cycle 1, every 4 hours]: Make the app known Last: Drafted the Product Hunt page Open question: May I launch on Product Hunt this Tuesday?"), "{text}");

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
    fn missed_cycles_pause_the_mission_and_a_late_report_still_counts() {
        let f = Fixture::new(&["Growth"]);
        person(&f, "Growth", "Make the app known", Options { interval_seconds: Some(3 * 3_600), ..Options::default() });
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

        // Three cycles in a row without a result: the agent does not work, and the person is alerted.
        let mut now = NOON + 6 * HOUR;
        for _ in 0..3 {
            assert_eq!(f.at(now, advance), 1);
            f.typed("Growth", now);
            assert_eq!(f.at(now + 2 * HOUR, overdue), 1);
            now += 6 * HOUR;
        }
        let paused = f.mission("Growth");
        assert_eq!((paused.state.as_str(), paused.pause.as_deref()), ("paused", Some("silent")));
        let told = lines(&f.history, "Growth", "notice").last().unwrap().clone();
        assert!(told.1.starts_with("Mission paused: 3 cycles in a row brought no result.") && told.2, "{}", told.1);
        assert_eq!(f.at(now, advance), 0);
        let bot = f.bot("Growth");
        assert_eq!(f.at(now, |ctx| resume(ctx, &bot.id)).unwrap().state, "active");
        assert_eq!(f.at(now, advance), 1);
    }

    #[test]
    fn the_person_pauses_edits_and_stops_and_bad_input_is_refused() {
        let f = Fixture::new(&["Growth"]);
        let bot = f.bot("Growth");
        let refuse = |objective: &str, options: Options| f.at(NOON, |ctx| set(ctx, &bot, objective, &options, Author::Person)).unwrap_err();
        assert!(refuse(" ", Options::default()).starts_with("Give the mission in plain text"));
        assert_eq!(refuse("x", Options { interval_seconds: Some(60), ..Options::default() }), "Set a rhythm between 15 minutes and 7 days.");
        assert!(refuse("x", Options { daily_budget_usd: Some(0.0), ..Options::default() }).starts_with("Set a daily budget above $0"));

        let set = person(&f, "Growth", "Make the app known", Options { daily_budget_usd: Some(5.0), ..Options::default() });
        f.cycle("Growth", NOON, "progress", "Listed the repo", "");
        let edited = f.at(NOON + HOUR, |ctx| set_(ctx, &bot, "Make the app known in Poland", Options { interval_seconds: Some(1_800), no_budget: true, ..Options::default() }));
        assert_eq!((edited.id, edited.interval_seconds, edited.daily_budget_usd, edited.cycle), (set.id, 1_800, None, 1));
        assert_eq!(edited.next_ms, NOON + HOUR + 1_800_000, "a shorter rhythm brings the next cycle forward");
        assert_eq!(f.at(NOON + HOUR, |ctx| pause(ctx, &bot.id)).unwrap().pause.as_deref(), Some("person"));
        assert_eq!(f.at(NOON + 3 * HOUR, advance), 0);
        assert!(f.at(NOON + 3 * HOUR, |ctx| run_now(ctx, &bot.id)).is_none(), "a paused mission is resumed, not run");
        f.at(NOON + 3 * HOUR, |ctx| resume(ctx, &bot.id)).unwrap();
        assert_eq!(f.at(NOON + 3 * HOUR, advance), 1);
        let stopped = f.at(NOON + 3 * HOUR, |ctx| stop(ctx, &bot.id)).unwrap();
        assert_eq!((stopped.state.as_str(), stopped.running), ("stopped", false));
        assert!(pending(&f.history).is_empty(), "the waiting cycle is not typed");
        assert_eq!(f.at(NOON + 9 * HOUR, advance), 0);
        // A new mission after a stopped one starts its own journal.
        assert_ne!(person(&f, "Growth", "Sell the app", Options::default()).id, set.id);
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
        let whole = board(&f.history.db().unwrap(), Some(&jarvis.id), usize::MAX).unwrap();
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
            let prefix = notes::instructed(&"x".repeat(1000), &format!("{note}\n\n"));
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
    fn utc_rollover_counts_reports_while_paused_on_the_day_received() {
        let f = Fixture::new(&["Growth"]);
        let launch = &f.sessions[0].1;
        person(&f, "Growth", "Check sources", Options { daily_budget_usd: Some(5.0), ..Options::default() });
        let midnight = (NOON / BOT_CHANGE_MS + 1) * BOT_CHANGE_MS;
        usage(&f, launch, "one", 5.0, midnight - 2 * MINUTE);
        assert_eq!(f.at(midnight - 2 * MINUTE, advance), 0);
        usage(&f, launch, "one", 9.0, midnight - MINUTE);
        assert_eq!(f.mission("Growth").spent_today_usd, 9.0);
        usage(&f, launch, "one", 9.5, midnight);
        assert_eq!(f.at(midnight, advance), 1);
        assert_eq!(f.mission("Growth").spent_today_usd, 0.5);
    }

    #[test]
    fn resume_preserves_the_daily_cap_until_raised_or_a_new_day() {
        let f = Fixture::new(&["Growth"]);
        let bot = f.bot("Growth");
        person(&f, "Growth", "Check sources", Options { daily_budget_usd: Some(2.0), ..Options::default() });
        usage(&f, &f.sessions[0].1, "one", 2.0, NOON);
        assert_eq!(f.at(NOON, advance), 0);
        let notices = lines(&f.history, "Growth", "notice").len();
        f.history.db().unwrap().execute("UPDATE bot_missions SET pause='silent',missed=?1 WHERE bot=?2",
            params![MISSED_PAUSE, bot.id]).unwrap();
        let held = f.at(NOON, |ctx| resume(ctx, &bot.id)).unwrap();
        assert_eq!(held.missed, 0);
        assert_eq!(held.pause.as_deref(), Some("budget"));
        assert_eq!(f.at(NOON, advance), 0);
        assert_eq!(lines(&f.history, "Growth", "notice").len(), notices);
        let active = person(&f, "Growth", "Check sources", Options { daily_budget_usd: Some(3.0), ..Options::default() });
        assert_eq!(active.state, "active");
        assert_eq!(f.at(NOON, advance), 1);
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
        person(&f, "Growth", "Check claims", Options::default());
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
}
