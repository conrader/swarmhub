//! An agent started before its first task, so that the first message goes to a running agent.
//!
//! `POST /api/agents` with `"warm": true` and no `task` starts the template's program and types nothing. The
//! launch is recorded like any other (profile, model, projects, results folder, labels), so the session has its
//! history, its event stream and its place in `/api/workspace` from the start. Its launch row holds no text and
//! stays out of the conversation until the first message arrives, which then becomes that row.
//!
//! What a launch with a task would have typed around the task (standing instructions, the notes about results and
//! projects) is kept here and goes with the first task that reaches the agent, by whichever route: a message, a
//! group task, a routine.
//!
//! Until the program has reported its status once, the agent is not ready: Core would type into whatever it is
//! showing. A task sent before that waits here and is typed when the agent is ready. A message is accepted at
//! once and typed later (`queued`); a group task or a routine holds its caller. Either is given up with the kind
//! `not_ready` if the program has not reported in time. An agent that is never written to is ended after
//! `SWARMHUB_WARM_IDLE_MINUTES`.

use crate::{
    Workspace,
    dispatch::TurnTransport,
    core::{self, Delivery, Failure, Terminal},
    history::{History, StoreError, now},
};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::{Instant, sleep};

/// The note a launch that collects results gives its agent.
pub(crate) const RESULTS_HINT: &str = "To share a finished file, move it into the folder named by the SWARMHUB_RESULTS environment variable after writing it. SwarmHub will add it to this conversation.";
/// The rows a person reads. Left out wherever a conversation is listed: rows of agents that wait for their first
/// message, and turns that told the person nothing (`bots::quiet_turns`). Both sides compare the journal's id
/// alone, which SQLite does in the index, before it reads the row.
pub(crate) const SHOWN: &str =
    "journal.id NOT IN (SELECT launch FROM warm_launches WHERE first_task_ms IS NULL)
     AND journal.id NOT IN (SELECT id FROM quiet_turns)";
/// What a refused task says its reason is, in `kind`.
pub(crate) const NOT_READY: &str = "not_ready";

/// How long after its start a warm agent may take to report, in seconds: `SWARMHUB_WARM_START_WAIT`, within
/// these bounds. A queued message waits that long at most. On a server whose disk is busy, Codex has taken
/// more than three minutes to report; Core gives a launch's first task 60 seconds.
const START_WAIT: &str = "SWARMHUB_WARM_START_WAIT";
const START_WAIT_SECONDS: u64 = 300;
const START_WAIT_BOUNDS: std::ops::RangeInclusive<u64> = 30..=1800;
/// A caller that is held meanwhile (a group task, a routine) waits no longer than this after the agent's start.
const HELD_WAIT: Duration = Duration::from_secs(75);
/// Bounded wait for an Antigravity bot's Browser Box MCP tool registration after `agy` reports idle.
/// A server that is starting a Browser Box at the same time has taken more than 15 seconds to register it.
const MCP_READY_WAIT: Duration = Duration::from_secs(30);
/// Settle window after `tools/list` completes on the relay if `agy` reuses cached schemas without rewriting mtimes.
const MCP_LISTED_SETTLE: Duration = Duration::from_millis(400);
/// A registration that took this long is logged.
const MCP_SLOW: Duration = Duration::from_secs(5);

/// Who waits for a warm agent to be ready.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Wait {
    /// The caller, which is answered once the task is typed.
    Held,
    /// Nobody: the caller was told that the task is queued.
    Queued,
    BotMessage { task: i64 },
    Background { queued: bool },
    Outbox { id: i64, task: i64 },
}
impl Wait {
    pub(crate) fn before_write(self, w: &Workspace, agent: &Terminal) -> Result<(), Failure> {
        self.check_delivery(&w.history, agent)?;
        if let Self::BotMessage { task } = self {
            if agent.launch_key().is_none_or(|key| w.approvals.waits_on(key).unwrap_or(true)) {
                return Err(not_ready());
            }
            let db = w.history.db().map_err(|_| not_ready())?;
            // Every message typed with this one crosses the write boundary with it: after a crash none of them is
            // taken for untyped and sent again.
            if db.execute("UPDATE person_pending SET dispatch_ms=?2 WHERE state='delivering'
                    AND (task=?1 OR task IN (SELECT task FROM person_turn_members WHERE lead=?1))
                    AND EXISTS (SELECT 1 FROM person_pending lead WHERE lead.task=?1 AND lead.state='delivering')",
                rusqlite::params![task,crate::history::now()]).unwrap_or(0) == 0 { return Err(not_ready()); }
        }
        Ok(())
    }

    pub(crate) fn check_delivery(self, history: &History, agent: &Terminal) -> Result<(), Failure> {
        if let Self::BotMessage { task } = self {
            let current = history.reader().and_then(|db| db.query_row(
                "SELECT EXISTS(SELECT 1 FROM person_pending p JOIN bots b ON b.id=p.bot
                 JOIN journal j ON j.id=p.task WHERE p.task=?1 AND p.state='delivering'
                   AND b.removed_ms IS NULL AND NOT b.sleeping AND j.state='pending'
                   AND j.address=?2 AND j.created_ms=?3)",
                rusqlite::params![task,agent.address,agent.created_ms], |r| r.get::<_,bool>(0)));
            if !current.unwrap_or(false) { return Err(not_ready()); }
        }
        match self {
            Self::Background { .. } => crate::bots::desk::check_background(history, agent, None)?,
            Self::Outbox { id, .. } => crate::bots::desk::check_background(history, agent, Some(id))?,
            _ => {}
        }
        if matches!(self, Self::Background { .. }) {
            let db = history.db().map_err(|_| Failure::Input("Could not read the bot state."))?;
            let sleeping = db.query_row("SELECT b.sleeping FROM journal j JOIN bots b ON b.id=j.parent_bot_id
                WHERE j.launch_key=?1 AND b.removed_ms IS NULL", [agent.launch_key()], |row| row.get::<_, bool>(0))
                .optional().and_then(|owner| match owner {
                    Some(sleeping) => Ok(sleeping),
                    None => Ok(crate::bots::of_agent(&db, agent.display_name())?.is_some_and(|bot| bot.sleeping)),
                }).map_err(|_| Failure::Input("Could not read the bot state."))?;
            if sleeping {
                return Err(Failure::Input(SLEEPING));
            }
        }
        self.check_outbox(history)
    }

    pub(crate) fn check_outbox(self, history: &History) -> Result<(), Failure> {
        if let Self::Outbox { id, task } = self {
            let ready = history.db().is_ok_and(|db| {
                crate::bots::todos::delivery_ready(&db, id).unwrap_or(false) && db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM bot_outbox o JOIN bots b ON b.id=o.bot
                     LEFT JOIN helper_followups f ON f.outbox=o.id
                     WHERE o.id=?1 AND o.task=?2 AND o.state='typing' AND o.give_up_ms>?3
                       AND b.removed_ms IS NULL AND NOT b.sleeping AND coalesce(f.cancelled,0)=0
                       AND CASE WHEN o.cause='checkin' THEN b.takes_initiative ELSE b.takes_messages OR f.task IS NOT NULL END
                       AND (o.cause='outcome' OR NOT EXISTS (
                           SELECT 1 FROM bot_work WHERE id=o.work AND state='stopped')))",
                    params![id, task, now()],
                    |row| row.get::<_, bool>(0),
                ).unwrap_or(false)
            });
            if !ready {
                return Err(Failure::Input("The pending delivery is no longer available."));
            }
        }
        Ok(())
    }
}
/// After how many minutes without any task a warm agent is ended: `SWARMHUB_WARM_IDLE_MINUTES`. `0` keeps it.
const IDLE: &str = "SWARMHUB_WARM_IDLE_MINUTES";
const IDLE_MINUTES: u64 = 30;
const IDLE_MOST: u64 = 7 * 24 * 60;
const SWEEP: Duration = Duration::from_secs(60);
const LOOK: Duration = Duration::from_millis(200);
pub(crate) const SLEEPING: &str = "This bot is sleeping until woken.";

/// One warm delivery or one sweep per launch at a time: two first tasks must not both carry the instructions,
/// and an agent must not be ended while its first task is on the way.
static GATES: std::sync::Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>> =
    std::sync::Mutex::new(BTreeMap::new());

fn gate(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut gates = GATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if gates.len() >= 256 {
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    }
    gates.entry(key.to_owned()).or_default().clone()
}

fn start_wait(asked: Option<&str>, wait: Wait) -> Duration {
    let seconds = asked
        .and_then(|seconds| seconds.trim().parse::<u64>().ok())
        .map_or(START_WAIT_SECONDS, |seconds| {
            seconds.clamp(*START_WAIT_BOUNDS.start(), *START_WAIT_BOUNDS.end())
        });
    match wait {
        Wait::Queued | Wait::BotMessage { .. } | Wait::Outbox { .. } | Wait::Background { queued: true } => Duration::from_secs(seconds),
        Wait::Held | Wait::Background { queued: false } => HELD_WAIT.min(Duration::from_secs(seconds)),
    }
}

/// The idle limit in milliseconds, or `None` when warm agents are kept.
fn idle_limit(asked: Option<&str>) -> Option<i64> {
    let minutes = asked
        .and_then(|minutes| minutes.trim().parse::<u64>().ok())
        .map_or(IDLE_MINUTES, |minutes| minutes.min(IDLE_MOST));
    (minutes > 0).then_some((minutes * 60_000) as i64)
}

fn idle_limit_now() -> Option<i64> {
    idle_limit(std::env::var(IDLE).ok().as_deref())
}

/// A hint that starts like this is a note of several lines (`bots`): it goes after everything else, on lines of
/// its own, and is left out of a first task that has no room for it.
pub(crate) const NOTE_LEAD: &str = "[SwarmHub notes";

/// The first task as the agent reads it: the task, with the standing instructions and the workspace's notes.
pub(crate) fn first_message(
    task: &str,
    instructions: &str,
    hints: &[&str],
) -> Result<String, Failure> {
    let (notes, hints): (Vec<&str>, Vec<&str>) =
        hints.iter().partition(|hint| hint.starts_with(NOTE_LEAD));
    let plain = with_hints(task, instructions, &hints)?;
    if notes.is_empty() {
        return Ok(plain);
    }
    let noted = if instructions.is_empty() {
        let message = format!("{plain}\n\n{}", notes.join("\n\n"));
        core::validate_task(&message).map(|()| message)
    } else {
        let all: Vec<&str> = hints.iter().chain(&notes).copied().collect();
        crate::profiles::launch_message(task, &format!("{instructions}\n\n{}", all.join("\n\n")))
    };
    Ok(noted.unwrap_or(plain))
}

/// Keep the action on the first physical line even when a warm launch wraps
/// its standing instructions and task in JSON.
pub(crate) fn first_outbox_message(task: &str, instructions: &str, hints: &[&str]) -> Result<String, Failure> {
    if let Some((accept, body)) = task.split_once('\n').filter(|(line,_)| line.starts_with("FIRST run: ")) {
        let body = first_message(body, instructions, hints)?;
        let prompt = format!("{accept}\n{body}");
        core::validate_task(&prompt)?;
        Ok(prompt)
    } else {
        first_message(task, instructions, hints)
    }
}

/// Composes a first-turn prompt with static `instructions` + `hints` untouched, appending volatile
/// per-launch context (`[SwarmHub current state]`) cleanly at the tail of Turn 1. If appending
/// would exceed the task byte budget, leaves out the starter offers first (`bots::starter`), then falls back to
/// the prompt without the dynamic block.
pub(crate) fn first_message_with_dynamic(
    task: &str,
    instructions: &str,
    hints: &[&str],
    dynamic: Option<&str>,
    outbox: bool,
) -> Result<String, Failure> {
    let build = |body: &str| {
        if outbox {
            first_outbox_message(body, instructions, hints)
        } else {
            first_message(body, instructions, hints)
        }
    };
    let Some(dynamic) = dynamic.filter(|d| !d.is_empty()) else {
        return build(task);
    };
    let smaller = |base: String| match crate::bots::starter::without_offers(dynamic) {
        Some(less) if !less.is_empty() => first_message_with_dynamic(task, instructions, hints, Some(&less), outbox),
        _ => Ok(base),
    };
    if instructions.is_empty() {
        let base = build(task)?;
        let combined = crate::bots::notes::append_dynamic(&base, dynamic);
        return if core::validate_task(&combined).is_ok() { Ok(combined) } else { smaller(base) };
    }
    let base = build(task)?;
    let tailed = crate::bots::notes::append_dynamic(task, dynamic);
    match build(&tailed) {
        Ok(message) if !base.contains(NOTE_LEAD) || message.contains(NOTE_LEAD) => Ok(message),
        _ => smaller(base),
    }
}

/// Composes a Turn-1 prompt with a matched playbook / Standing Rules prefix, dropping `dynamic`
/// (and if still needed, conditional playbooks) before ever dropping Standing Rules or `preserve_lead`.
pub(crate) fn first_message_with_playbook(
    task: &str,
    playbook: &str,
    instructions: &str,
    hints: &[&str],
    dynamic: Option<&str>,
    outbox: bool,
    preserve_lead: &str,
) -> Result<String, Failure> {
    let base = first_message_with_dynamic(task, instructions, hints, dynamic, outbox)?;
    if playbook.is_empty() {
        return Ok(base);
    }
    let keep_lead = |msg: &str| !base.contains(preserve_lead) || msg.contains(preserve_lead);
    let try_prefix = |prefix: &str| -> Option<String> {
        let matched = if outbox {
            if let Some((accept, body)) =
                task.split_once('\n').filter(|(line, _)| line.starts_with("FIRST run: "))
            {
                format!("{accept}\n{prefix}{body}")
            } else {
                format!("{prefix}{task}")
            }
        } else {
            format!("{prefix}{task}")
        };
        first_message_with_dynamic(&matched, instructions, hints, dynamic, outbox)
            .ok()
            .filter(|msg| keep_lead(msg))
            .or_else(|| {
                dynamic.filter(|d| !d.is_empty()).and_then(|_| {
                    first_message_with_dynamic(&matched, instructions, hints, None, outbox)
                        .ok()
                        .filter(|msg| keep_lead(msg))
                })
            })
    };
    if let Some(msg) = try_prefix(playbook) {
        return Ok(msg);
    }
    if let Some(standing) = crate::bots::playbooks::standing_rules_only(playbook)
        && standing.len() < playbook.len()
        && let Some(msg) = try_prefix(standing)
    {
        return Ok(msg);
    }
    Ok(base)
}

fn with_hints(task: &str, instructions: &str, hints: &[&str]) -> Result<String, Failure> {
    if hints.is_empty() {
        return crate::profiles::launch_message(task, instructions);
    }
    if instructions.is_empty() {
        let message = format!("{task} | {}", hints.join(" "));
        core::validate_task(&message).map_err(|_| {
            Failure::Input(if hints.contains(&RESULTS_HINT) {
                "Leave a little room in the first task for the results folder instructions."
            } else {
                "Leave a little room in the first task for the note about this agent's projects."
            })
        })?;
        return Ok(message);
    }
    crate::profiles::launch_message(task, &format!("{instructions}\n\n{}", hints.join("\n\n")))
}

/// Records a launch without a task. `None` when a session for this profile is already starting.
pub(crate) fn start(
    history: &History,
    core_id: &str,
    name: &str,
    profile: Option<i64>,
    runtime: &str,
    instructions: &str,
    hints: &[&str],
) -> Result<Option<(i64, String)>, StoreError> {
    record_start(history, core_id, name, profile, runtime, instructions, hints, false)
}

/// `start` for a launch that only the session holder may start (`sessions::bound::mark_holder_only`).
pub(crate) fn start_in_holder(
    history: &History,
    core_id: &str,
    name: &str,
    profile: Option<i64>,
    runtime: &str,
    instructions: &str,
    hints: &[&str],
) -> Result<Option<(i64, String)>, StoreError> {
    record_start(history, core_id, name, profile, runtime, instructions, hints, true)
}

#[allow(clippy::too_many_arguments)]
fn record_start(
    history: &History,
    core_id: &str,
    name: &str,
    profile: Option<i64>,
    runtime: &str,
    instructions: &str,
    hints: &[&str],
    holder_only: bool,
) -> Result<Option<(i64, String)>, StoreError> {
    let hints = serde_json::to_string(hints).map_err(|_| StoreError)?;
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if crate::bots::of_agent(&tx, name)?.is_some_and(|bot| bot.sleeping) {
        return Ok(None);
    }
    let at = now();
    let launch: Option<(i64, String)> = tx
        .query_row(
            "INSERT INTO journal (launch_key, core_id, agent, kind, state, text, at_ms, profile_id, launch_runtime, launch_instructions)
             SELECT lower(hex(randomblob(16))), ?1, ?2, 'task', 'pending', '', ?3, ?4, ?5, NULLIF(?6,'')
             WHERE ?4 IS NULL OR NOT EXISTS (
                SELECT 1 FROM journal WHERE profile_id=?4 AND core_id=?1 AND state='pending'
                   AND launch_key IS NOT NULL
             )
             RETURNING id, launch_key",
            params![core_id, name, at, profile, runtime, instructions],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((id, key)) = &launch {
        tx.execute(
            "INSERT INTO warm_launches (launch, started_ms, instructions, hints) VALUES (?1, ?2, ?3, ?4)",
            params![id, at, instructions, hints],
        )?;
        if holder_only {
            crate::sessions::bound::mark_holder_only(&tx, key)?;
        }
    }
    tx.commit()?;
    Ok(launch)
}

/// Makes a session's first message its launch row, as it would be had the agent started with it. `None` when
/// the session did not start warm, already has its first message, or has other rows by now (a reply to
/// something typed in its terminal): the message is then recorded as a row of its own.
pub(crate) fn take_first_task(
    tx: &rusqlite::Connection,
    core_id: &str,
    agent: &Terminal,
    task: &str,
    at: i64,
) -> rusqlite::Result<Option<i64>> {
    let launch: Option<i64> = tx
        .query_row(
            "UPDATE journal SET text=?4, at_ms=?5, state='pending', detail=NULL
             WHERE id=(SELECT w.launch FROM warm_launches w JOIN journal j ON j.id=w.launch
                       WHERE j.core_id=?1 AND j.address=?2 AND j.created_ms=?3 AND w.first_task_ms IS NULL)
               AND state!='pending'
               AND NOT EXISTS (SELECT 1 FROM journal other
                               WHERE other.core_id=?1 AND other.address=?2 AND other.created_ms=?3
                                 AND other.id!=journal.id)
             RETURNING id",
            params![core_id, agent.address, agent.created_ms, task, at],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(launch) = launch {
        tx.execute(
            "UPDATE warm_launches SET first_task_ms=?2 WHERE launch=?1",
            params![launch, at],
        )?;
    }
    Ok(launch)
}

/// What still has to go with the first task of the session with this launch key.
struct Waiting {
    launch: i64,
    instructions: String,
    hints: Vec<String>,
}

fn waiting(history: &History, key: &str) -> Result<Option<Waiting>, StoreError> {
    let found: Option<(i64, String, String)> = history
        .db()?
        .query_row(
            "SELECT w.launch, w.instructions, w.hints FROM warm_launches w JOIN journal j ON j.id=w.launch
             WHERE j.launch_key=?1 AND w.delivered_ms IS NULL",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(found.map(|(launch, instructions, hints)| Waiting {
        launch,
        instructions,
        hints: serde_json::from_str(&hints).unwrap_or_default(),
    }))
}

/// Include the same saved instructions, JSON escaping and hints that the first send will apply.
pub(crate) fn task_fits(history: &History, key: &str, task: &str) -> Result<bool, StoreError> {
    fits_first_message(history, key, task, true)
}

pub(crate) fn person_task_fits(history: &History, key: &str, task: &str) -> Result<bool, StoreError> {
    fits_first_message(history, key, task, false)
}

fn fits_first_message(history: &History, key: &str, task: &str, outbox: bool) -> Result<bool, StoreError> {
    if core::validate_task(task).is_err() {
        return Ok(false);
    }
    let Some(waiting) = waiting(history, key)? else { return Ok(true); };
    let hints: Vec<_> = waiting.hints.iter().map(String::as_str).collect();
    Ok(first_message_with_dynamic(task, &waiting.instructions, &hints, None, outbox)
        .is_ok_and(|message| core::validate_task(&message).is_ok()))
}

fn mark(history: &History, launch: i64, column: &str) -> Result<(), StoreError> {
    history.db()?.execute(
        &format!("UPDATE warm_launches SET {column}=coalesce({column},?2) WHERE launch=?1"),
        params![launch, now()],
    )?;
    Ok(())
}

/// How far an agent's start has come, as `/api/workspace`, the event stream and the answer to a launch say it.
#[derive(Serialize, Default, Debug, PartialEq)]
pub(crate) struct Start {
    /// A task sent now is typed at once. `false` for a blocked terminal or a warm program that has not reported yet.
    pub(crate) ready: bool,
    /// Started without a task, and none has reached it yet.
    pub(crate) warm: bool,
    /// When the workspace ends this warm agent unless a task is sent first.
    #[serde(skip_serializing_if = "Option::is_none")]
    warm_ends_ms: Option<i64>,
}

impl Start {
    pub(crate) fn of(history: &History, terminal: &Terminal) -> Self {
        if terminal.require_live().is_err() {
            return Self::default();
        }
        let waits: Option<(i64, bool)> = terminal.launch_key().and_then(|key| {
            history
                .reader()
                .ok()?
                .query_row(
                    "SELECT w.started_ms, w.tried_ms IS NULL FROM warm_launches w JOIN journal j ON j.id=w.launch
                     WHERE j.launch_key=?1 AND w.delivered_ms IS NULL",
                    [key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .ok()?
        });
        let blocked = terminal.status.as_ref().is_some_and(|s| s.state == "blocked");
        match waits {
            None => Self {
                ready: !blocked,
                ..Self::default()
            },
            Some((started, untried)) => Self {
                ready: !blocked && reported(history, terminal),
                warm: true,
                warm_ends_ms: idle_limit_now()
                    .filter(|_| untried)
                    .map(|limit| started.saturating_add(limit)),
            },
        }
    }
}

fn not_ready() -> Failure {
    Failure::Rejected(
        NOT_READY.into(),
        "This agent is still starting and has not said that it is ready, so the task was not sent. Open its terminal: it may be waiting at a prompt.".into(),
    )
}

/// Whether a task for this agent would have to wait: it started warm, has had no task, and has not reported.
pub(crate) fn starting(history: &History, agent: &Terminal) -> bool {
    let start = Start::of(history, agent);
    start.warm && !start.ready && !agent.status.as_ref().is_some_and(|s| s.state == "blocked")
}

/// OpenCode advertises readiness by binding its launch-specific API endpoint.
fn reported(history: &History, agent: &Terminal) -> bool {
    if agent.uses_opencode_api() { return crate::opencode_agent::follow_up::ready(history.file(), agent); }
    if let Ok(Some(direct)) = crate::dispatch::structured::route(history, agent, None) {
        return direct.endpoint(agent).is_ok();
    }
    agent.reported()
}

/// The log line for a wait on the Browser Box tools. The start's own limit can end it before `limit`.
fn mcp_wait_line(registered: bool, waited: Duration, limit: Duration) -> String {
    let (server, waited, limit) = (crate::browser_box::SERVER, waited.as_millis(), limit.as_millis());
    if registered {
        format!("Warm start: {server} MCP tools registered after {waited} ms.")
    } else {
        format!("Warm start: {server} MCP tool registration timed out after {waited} ms (limit {limit} ms); delivering Turn 1 anyway.")
    }
}

async fn ready(w: &Workspace, agent: &Terminal, wait: Wait) -> Result<Terminal, Failure> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    ready_with_mcp_timeout(w, agent, wait, MCP_READY_WAIT, home.as_deref()).await
}

async fn ready_with_mcp_timeout(
    w: &Workspace,
    agent: &Terminal,
    wait: Wait,
    mcp_timeout: Duration,
    home: Option<&std::path::Path>,
) -> Result<Terminal, Failure> {
    let budget = start_wait(std::env::var(START_WAIT).ok().as_deref(), wait);
    let age = Duration::from_millis((now().max(0) as u64).saturating_sub(agent.created_ms));
    let until = Instant::now() + budget.saturating_sub(age);
    let mut mcp_since: Option<Instant> = None;
    let mut listed_at: Option<Instant> = None;
    let mut prev_fresh_count: usize = 0;
    loop {
        if matches!(wait, Wait::Background { .. } | Wait::Outbox { .. }) {
            wait.check_delivery(&w.history, agent)?;
        }
        let current = w.refresh_agent(agent).await?;
        if current.launch_key() != agent.launch_key() {
            return Err(Failure::Missing);
        }
        current.require_live()?;
        if reported(&w.history, &current) {
            if !crate::antigravity_agent::browser_mcp_expected(&w.history, &current) {
                return Ok(current);
            }
            let since = *mcp_since.get_or_insert_with(Instant::now);
            let listed = current
                .launch_key()
                .is_some_and(|key| w.browser_boxes.mcp_tools_listed(key));
            let fresh = home.map_or(0, |h| {
                crate::antigravity_agent::mcp_cache_fresh_count(
                    &crate::antigravity_agent::account_home(w.history.file(), current.template.as_deref(), h),
                    crate::browser_box::SERVER,
                    current.created_ms,
                )
            });
            if listed {
                let first_listed = *listed_at.get_or_insert_with(Instant::now);
                if (fresh > 0 && fresh == prev_fresh_count)
                    || first_listed.elapsed() >= MCP_LISTED_SETTLE
                {
                    if since.elapsed() >= MCP_SLOW {
                        eprintln!("{}", mcp_wait_line(true, since.elapsed(), mcp_timeout));
                    }
                    return Ok(current);
                }
            }
            prev_fresh_count = fresh;
            if Instant::now() >= (since + mcp_timeout).min(until) {
                if !listed && fresh == 0 {
                    eprintln!("{}", mcp_wait_line(false, since.elapsed(), mcp_timeout));
                }
                return Ok(current);
            }
        } else if Instant::now() >= until {
            return Err(not_ready());
        }
        sleep(LOOK).await;
    }
}

fn is_helper_launch(history: &History, key: &str) -> bool {
    history
        .reader()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM helpers h JOIN journal j ON j.id=h.launch WHERE j.launch_key=?1)",
                [key],
                |row| row.get(0),
            )
            .ok()
        })
        .unwrap_or(false)
}

fn person_playbook(history: &History, key: &str, record: Option<i64>) -> Option<String> {
    let record = record?;
    let db = history.db().ok()?;
    let crate::bots::Who::Bot(bot) = crate::bots::of_launch(&db, key).ok()? else { return None };
    let task: String = db.query_row(
        "SELECT text FROM journal WHERE id=?1 AND kind='task' AND (task_origin='user' OR detail='steer')",
        [record], |row| row.get(0),
    ).ok()?;
    crate::bots::playbooks::match_turn(&db, &bot.id, &task, &[]).ok().filter(|text| !text.is_empty())
}

/// Keep the first-task envelope and readiness check across terminal and structured API delivery.
pub(crate) async fn send_with_riders(
    w: &Workspace,
    agent: &Terminal,
    prompt: String,
    group: Option<crate::group_preview::Binding>,
    record: Option<i64>,
    wait: Wait,
    riders: Vec<i64>,
) -> Result<Delivery, Failure> {
    crate::bot_agent_settings::delivery(w, agent, None, None)?;
    let Some(key) = agent.launch_key() else {
        return send_prompt(w, agent, prompt, group, None, record, wait, riders).await;
    };
    let lookup =
        |_| Failure::Input("The workspace could not read this session. The task was not sent.");
    let playbook = person_playbook(&w.history, key, record);
    let without_envelope = |mut prompt: String| {
        if let Some(playbook) = &playbook {
            crate::bots::playbooks::prepend(&mut prompt, playbook, 0);
        }
        prompt
    };
    if waiting(&w.history, key).map_err(lookup)?.is_none() {
        return send_prompt(w, agent, without_envelope(prompt), group, None, record, wait, riders).await;
    }
    let gate = gate(key);
    let _one = gate.lock().await;
    // Another task may have been the first while this one waited its turn.
    let Some(waiting) = waiting(&w.history, key).map_err(lookup)? else {
        return send_prompt(w, agent, without_envelope(prompt), group, None, record, wait, riders).await;
    };
    core::validate_task(&prompt)?;
    let hints: Vec<&str> = waiting.hints.iter().map(String::as_str).collect();
    let tracked_ids = crate::bots::todo_autotrack::extract_tracked_todo_ids(&prompt);
    let dynamic = (!is_helper_launch(&w.history, key)
        && !prompt.contains(crate::bots::notes::DYNAMIC_LEAD)
        && !prompt.contains(crate::bots::todo_autotrack::BOOT_TODOS_LEAD))
        .then(|| {
            crate::bots::launch_dynamic_note_excluding(w, agent.display_name(), &tracked_ids, record)
                .ok()
                .flatten()
        })
        .flatten();
    let prompt = first_message_with_playbook(
        &prompt,
        playbook.as_deref().unwrap_or(""),
        &waiting.instructions,
        &hints,
        dynamic.as_deref(),
        matches!(wait, Wait::Outbox { .. }),
        NOTE_LEAD,
    )?;
    let agent = ready(w, agent, wait).await?;
    // From here on the agent may have been written to, so it is never ended for being idle.
    mark(&w.history, waiting.launch, "tried_ms").map_err(lookup)?;
    send_prompt(w, &agent, prompt, group, Some(waiting.launch), record, wait, riders).await
}

/// Whether a recovery write is permitted for this delivery wait mode.
///
/// Outbox attempts and queued messages require a still-authorized attempt and no pending approval.
/// A queued message is never pasted a second time.
/// Pressing Enter (`has_input == true`) is allowed; pasting a second time (`has_input == false`)
/// is only allowed when an active Antigravity transcript probe proves no `USER_INPUT` arrived.
fn allow_recovery_write(
    wait: Wait,
    delivery_ok: bool,
    no_pending_approval: bool,
    has_input: bool,
    has_probe: bool,
    observed: bool,
) -> bool {
    let queued = matches!(wait, Wait::BotMessage { .. });
    if !delivery_ok || (queued && !has_input) {
        return false;
    }
    if !queued && !matches!(wait, Wait::Outbox { .. }) {
        return true;
    }
    if !no_pending_approval {
        return false;
    }
    has_input || (has_probe && !observed)
}

/// What a failed send comes to. Core can lose its answer after it typed the text (a timeout, a session that is
/// ended meanwhile). Antigravity's transcript then still shows whether the agent took it. Anything else stays the
/// error it was: the text is never typed a second time on a guess.
pub(crate) async fn settle_lost_send(
    history: &History,
    probe: Option<&crate::antigravity_agent::Dispatch>,
    error: Failure,
) -> Result<Delivery, Failure> {
    let uncertain = matches!(crate::delivery_failure(&error).0, crate::history::State::Unconfirmed);
    if uncertain
        && let Some(probe) = probe
        && probe.observed_late(history).await
    {
        return Ok(Delivery { started: Some(true), ..Delivery::default() });
    }
    Err(error)
}

async fn send_prompt(
    w: &Workspace,
    agent: &Terminal,
    prompt: String,
    group: Option<crate::group_preview::Binding>,
    warm_launch: Option<i64>,
    record: Option<i64>,
    wait: Wait,
    riders: Vec<i64>,
) -> Result<Delivery, Failure> {
    let guard_state = if matches!(wait, Wait::BotMessage { .. })
        && agent.status.as_ref().is_some_and(|s| s.state == "idle") { Some("idle") } else { None };
    let prompt = crate::bots::with_live_todos_for_task(
        &w.history,
        agent.display_name(),
        record,
        prompt,
    );
    if let Some(role) = crate::bot_agent_settings::delivery(w, agent, None, None)? {
        let crate::person_profile::Prompt { text, shown } =
            crate::person_profile::prompt(&w.history, agent.display_name(), prompt)?;
        wait.before_write(w, agent)?;
        let delivery = w.core.send_reviewed(&role, agent, &text, guard_state).await?;
        if let Some(launch) = warm_launch
            && delivery.started != Some(false)
        {
            mark(&w.history, launch, "delivered_ms").map_err(|_| Failure::Uncertain)?;
        }
        if delivery.blocked_window.is_none() {
            shown.delivered(&w.history);
        }
        return Ok(delivery);
    }
    if agent.uses_opencode_api() {
        let delivery = w.send_opencode(agent, prompt, group, wait).await?;
        if let Some(launch) = warm_launch {
            mark(&w.history, launch, "delivered_ms").map_err(|_| Failure::Uncertain)?;
        }
        return Ok(delivery);
    }
    if let Some(mut direct) = crate::dispatch::structured::route(&w.history, agent, record)? {
        if let Wait::Outbox { id, task } = wait {
            direct.task = Some(task);
            direct.outbox = Some(id);
        } else {
            direct.riders = riders;
        }
        let crate::person_profile::Prompt { text, shown } =
            crate::person_profile::prompt(&w.history, agent.display_name(), prompt)?;
        wait.before_write(w, agent)?;
        let sent = direct.submit(agent, &text, guard_state).await?;
        if let Some(launch) = warm_launch {
            mark(&w.history, launch, "delivered_ms").map_err(|_| Failure::Uncertain)?;
        }
        shown.delivered(&w.history);
        return Ok(sent.delivery);
    }
    if crate::antigravity_agent::artifact_footer(agent)
        || crate::antigravity_agent::working(agent)
    {
        crate::antigravity_agent::recover_footer(w, agent).await;
    }
    let crate::person_profile::Prompt { text: typed, shown } =
        crate::person_profile::prompt(&w.history, agent.display_name(), prompt.clone())?;
    let settling_until = warm_launch.map(|_| Instant::now() + Duration::from_secs(10));
    loop {
        wait.before_write(w, agent)?;
        let probe = crate::antigravity_agent::Dispatch::begin(&w.history, agent, record, &typed);
        match w.core.submit(agent, &typed, guard_state).await {
            Ok(sent) => {
                let turn = sent.turn.unwrap_or(agent.turn());
                let observed = || probe.as_ref().is_some_and(|p| p.observed(&w.history));
                let mut outcome = w.core.recover_send(agent, &typed, &prompt, sent, observed, |has_input| {
                    let delivery_ok = wait.check_delivery(&w.history, agent).is_ok();
                    let no_pending_approval = agent
                        .launch_key()
                        .is_some_and(|key| matches!(w.approvals.waits_on(key), Ok(false)));
                    allow_recovery_write(
                        wait,
                        delivery_ok,
                        no_pending_approval,
                        has_input,
                        probe.is_some(),
                        observed(),
                    )
                }).await;
                if let Ok(delivery) = &mut outcome
                    && delivery.started == Some(false) && observed()
                {
                    delivery.started = Some(true);
                }
                if let Some(launch) = warm_launch
                    && outcome.as_ref().is_ok_and(|delivery| delivery.started != Some(false))
                {
                    let _ = mark(&w.history, launch, "delivered_ms");
                }
                if outcome.as_ref().is_ok_and(|d| d.blocked_window.is_none()) {
                    shown.delivered(&w.history);
                }
                if let Some(record) = record
                    && outcome.as_ref().is_ok_and(|d| d.started == Some(false) && d.blocked_window.is_none())
                {
                    crate::bots::unstarted::follow(&w.history, agent, turn, record);
                }
                return outcome;
            }
            Err(error)
                if error.output_unsettled()
                    && settling_until.is_some_and(|until| Instant::now() < until) =>
            {
                sleep(LOOK).await;
            }
            Err(error) => {
                let settled = settle_lost_send(&w.history, probe.as_ref(), error).await;
                // Not typed, or not known to be: the next task carries the instructions again.
                if settled.is_ok() {
                    if let Some(launch) = warm_launch {
                        let _ = mark(&w.history, launch, "delivered_ms");
                    }
                    shown.delivered(&w.history);
                }
                return settled;
            }
        }
    }
}

/// Sends a guarded completion, with the same first-message envelope used for a warm launch.
pub(crate) async fn send_completion(
    w: &Workspace, core: &str, agent: &Terminal, key: &str, record: i64, prompt: String,
) -> Result<Delivery, Failure> {
    let gate = gate(key);
    let _one = gate.lock().await;
    let lookup = |_| Failure::Input("The workspace could not read this session. The task was not sent.");
    Wait::Background { queued: false }.check_delivery(&w.history, agent)?;
    let reviewed = crate::bot_agent_settings::delivery(w, agent, Some(core), None)?;
    let waiting = waiting(&w.history, key).map_err(lookup)?;
    let prompt = if let Some(waiting) = &waiting {
        let hints: Vec<&str> = waiting.hints.iter().map(String::as_str).collect();
        let tracked_ids = crate::bots::todo_autotrack::extract_tracked_todo_ids(&prompt);
        let dynamic = (!is_helper_launch(&w.history, key)
            && !prompt.contains(crate::bots::notes::DYNAMIC_LEAD)
            && !prompt.contains(crate::bots::todo_autotrack::BOOT_TODOS_LEAD))
            .then(|| {
                crate::bots::launch_dynamic_note_excluding(
                    w,
                    agent.display_name(),
                    &tracked_ids,
                    Some(record),
                )
                .ok()
                .flatten()
            })
            .flatten();
        let text = first_message_with_dynamic(
            &prompt,
            &waiting.instructions,
            &hints,
            dynamic.as_deref(),
            false,
        )?;
        let ended: bool = w.history.db().and_then(|db| Ok(db.query_row(
            "SELECT ended_ms IS NOT NULL FROM warm_launches WHERE launch=?1",
            [waiting.launch], |row| row.get(0),
        )?)).map_err(lookup)?;
        if ended {
            return Err(Failure::Missing);
        }
        mark(&w.history, waiting.launch, "tried_ms").map_err(lookup)?;
        text
    } else {
        prompt
    };
    let prompt = crate::bots::with_live_todos_for_task(
        &w.history,
        agent.display_name(),
        Some(record),
        prompt,
    );
    let crate::person_profile::Prompt { text: prompt, shown } =
        crate::person_profile::prompt(&w.history, agent.display_name(), prompt)?;
    Wait::Background { queued: false }.before_write(w, agent)?;
    if agent.is_holder() {
        // A reviewed role is checked by Core when it types.
        if reviewed.is_some() {
            return Err(Failure::Input(crate::bot_agent_settings::ROLE_UNAVAILABLE));
        }
        // Core cannot type into it. Without a structured transport nothing is sent.
        let direct = crate::dispatch::structured::route(&w.history, agent, Some(record))?
            .ok_or(Failure::Input(crate::HOLDER_UNSTRUCTURED))?;
        let sent = direct.submit(agent, &prompt, Some("idle")).await?;
        shown.delivered(&w.history);
        if let Some(waiting) = waiting {
            let _ = mark(&w.history, waiting.launch, "delivered_ms");
        }
        return Ok(sent.delivery);
    }
    let probe = crate::antigravity_agent::Dispatch::begin(&w.history, agent, Some(record), &prompt);
    let mut delivery = if let Some(role) = reviewed {
        w.core.send_reviewed(&role, agent, &prompt, Some("idle")).await?
    } else {
        w.core.send_completion(core, agent, prompt).await?
    };
    if delivery.blocked_window.is_none() {
        shown.delivered(&w.history);
    }
    if delivery.started == Some(false) && probe.is_some_and(|p| p.observed(&w.history)) {
        delivery.started = Some(true);
    }
    if let Some(waiting) = waiting
        && delivery.started != Some(false)
    {
        let _ = mark(&w.history, waiting.launch, "delivered_ms");
    }
    Ok(delivery)
}

/// Ends warm agents nobody wrote to within the idle limit.
pub(crate) fn start_sweeping(w: Workspace) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Some(limit) = idle_limit_now() {
                let _ = end_idle(&w, limit).await;
            }
        }
    });
}

struct Idle {
    launch: i64,
    key: String,
    core: String,
    address: String,
    created: u64,
}

/// Warm launches that started before `before` and that nothing was typed into through the workspace, and no
/// reply was saved for.
fn idle(history: &History, before: i64) -> Result<Vec<Idle>, StoreError> {
    let db = history.db()?;
    let mut rows = db.prepare(
        "SELECT w.launch, j.launch_key, j.core_id, j.address, j.created_ms
         FROM warm_launches w JOIN journal j ON j.id=w.launch
         WHERE w.tried_ms IS NULL AND w.delivered_ms IS NULL AND w.ended_ms IS NULL AND w.first_task_ms IS NULL
           AND w.started_ms<?1 AND j.address IS NOT NULL AND j.created_ms IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM routine_transfers t JOIN routines r ON r.id=t.routine
               WHERE r.core=j.core_id AND r.address=j.address AND r.created_ms=j.created_ms
               AND (t.phase IN ('held','staged','suspended') OR r.state!='archived'))
           AND NOT EXISTS (SELECT 1 FROM journal reply WHERE reply.reply_for=j.launch_key)
         ORDER BY w.launch LIMIT 64",
    )?;
    Ok(rows
        .query_map([before], |row| {
            Ok(Idle {
                launch: row.get(0)?,
                key: row.get(1)?,
                core: row.get(2)?,
                address: row.get(3)?,
                created: row.get(4)?,
            })
        })?
        .collect::<Result<_, _>>()?)
}

/// Whether the program is as it started: no turn has begun in it, by whatever route. Starting counts as a
/// turn for some programs (Codex reports `working` while it loads), so one finished turn is allowed. A turn
/// someone typed in the terminal is the second, and its saved reply rules the agent out besides (`idle`).
fn untouched(agent: &Terminal) -> bool {
    agent.turn() <= 1
        && agent
            .status
            .as_ref()
            .is_none_or(|status| !matches!(status.state.as_str(), "working" | "blocked"))
}

/// Marks `ended_ms` on open warm launches belonging to a previous Core so they do not stay open forever. A session
/// in the holder outlives the Core it was launched under, so its launch stays open.
fn end_stale_core_launches(history: &History, current_core_id: &str) -> Result<usize, StoreError> {
    Ok(history.db()?.execute(
        "UPDATE warm_launches SET ended_ms = ?1
         WHERE ended_ms IS NULL
           AND launch IN (SELECT j.id FROM journal j WHERE j.core_id != ?2
               AND NOT EXISTS (SELECT 1 FROM session_launches s WHERE s.backend='holder' AND s.launch_key=j.launch_key))",
        params![now(), current_core_id],
    )?)
}

async fn end_idle(w: &Workspace, limit: i64) -> Result<(), Failure> {
    let lookup = |_| Failure::Uncertain;
    let mut on_core = false;
    for launch in idle(&w.history, now() - limit).map_err(lookup)? {
        if crate::sessions::is_holder_session(&w.history, &launch.address, launch.created).await {
            end_if_idle(w, launch, limit).await?;
        } else {
            on_core = true;
        }
    }
    // Asked only when there is something to end there: an idle workspace does not call Core every minute.
    if !on_core {
        return Ok(());
    }
    let hello = w.core.identify().await?;
    end_stale_core_launches(&w.history, &hello.core.id).map_err(lookup)?;
    for launch in idle(&w.history, now() - limit).map_err(lookup)? {
        // An agent on another Core cannot be asked about here; stale-core rows were already marked ended above.
        if launch.core == hello.core.id
            && !crate::sessions::is_holder_session(&w.history, &launch.address, launch.created).await
        {
            end_if_idle(w, launch, limit).await?;
        }
    }
    Ok(())
}

async fn end_if_idle(w: &Workspace, launch: Idle, limit: i64) -> Result<(), Failure> {
    let lookup = |_| Failure::Uncertain;
    let gate = gate(&launch.key);
    let _one = gate.lock().await;
    // A first task may have set out while this sweep waited for its turn.
    if !idle(&w.history, now() - limit)
        .map_err(lookup)?
        .iter()
        .any(|still| still.launch == launch.launch)
    {
        return Ok(());
    }
    let column = match w.agent(&launch.address, launch.created).await {
        Ok(agent)
            if agent.launch_key() == Some(launch.key.as_str())
                && agent.require_live().is_ok() =>
        {
            let agent = w.with_turn_status(agent);
            if !untouched(&agent) {
                // Someone used its terminal: it has had a task, so it stays.
                "tried_ms"
            } else if w.end_agent(&agent).await.is_ok() {
                "ended_ms"
            } else {
                return Ok(());
            }
        }
        // It ended on its own, or Core no longer has it.
        Ok(_) | Err(Failure::Missing) => "ended_ms",
        Err(Failure::Rejected(kind, _)) if kind == "not_found" => "ended_ms",
        // Core is busy or away: ask again at the next sweep.
        Err(_) => return Ok(()),
    };
    mark(&w.history, launch.launch, column).map_err(lookup)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTRUCTIONS: &str = "Answer in one line.";
    const PROJECTS: &str = "You may work on these projects on other machines: site (on web).";

    #[test]
    fn todo_wake_rechecks_initiative_and_current_work_before_typing() {
        let (_dir, history) = crate::bots::testing::journal(&["Infra"]);
        crate::bots::todos::create(&history.db().unwrap(), "infra-id", "Ready", "queued", "bot", None, 1)
            .unwrap().unwrap();
        assert_eq!(crate::bots::testing::at(&history, now(), &Default::default(), crate::bots::todos::advance), 1);
        let id = history.db().unwrap().query_row(
            "UPDATE bot_outbox SET task=10,state='typing' RETURNING id", [], |r| r.get(0),
        ).unwrap();
        let wake = Wait::Outbox { id, task: 10 };
        assert!(wake.check_outbox(&history).is_ok());
        history.db().unwrap().execute("UPDATE bots SET takes_initiative=0", []).unwrap();
        assert!(wake.check_outbox(&history).is_err());
        history.db().unwrap().execute_batch("UPDATE bots SET takes_initiative=1; UPDATE bot_todos SET status='done'").unwrap();
        assert!(wake.check_outbox(&history).is_err());
    }

    #[test]
    fn a_retry_checks_its_own_attempt_and_can_deliver_a_stopped_exchanges_outcome() {
        let (_dir, history) = crate::bots::testing::journal(&["Infra"]);
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO bot_work(id,started_by,owner,origin,chain,started_ms)
                 VALUES(1,'infra-id','infra-id','person','[]',0);
                 INSERT INTO bot_outbox(id,bot,text,cause,work,state,created_ms,give_up_ms,task)
                 VALUES(1,'infra-id','question','message',1,'typing',0,9223372036854775807,10),
                       (2,'infra-id','result','outcome',1,'typing',0,9223372036854775807,20);"
            ).unwrap();
        }
        let first = Wait::Outbox { id: 1, task: 10 };
        let outcome = Wait::Outbox { id: 2, task: 20 };
        assert!(first.check_outbox(&history).is_ok());
        history.db().unwrap().execute("UPDATE bot_outbox SET task=11 WHERE id=1", []).unwrap();
        let retry = Wait::Outbox { id: 1, task: 11 };
        assert!(first.check_outbox(&history).is_err());
        assert!(retry.check_outbox(&history).is_ok());
        history.db().unwrap().execute("UPDATE bot_work SET state='stopped' WHERE id=1", []).unwrap();
        assert!(retry.check_outbox(&history).is_err());
        assert!(outcome.check_outbox(&history).is_ok());
        history.db().unwrap().execute("UPDATE bot_outbox SET give_up_ms=0 WHERE id=2", []).unwrap();
        assert!(outcome.check_outbox(&history).is_err());
    }

    fn terminal(address: &str, key: &str, reported: bool, turn: u64) -> Terminal {
        serde_json::from_value(serde_json::json!({
            "address":address,"name":"bot","state":"live","status":null,"template":"fixture",
            "created_ms":42,"exit_code":null,"reason":null,"first_message":null,
            "reported":reported,"turn":turn,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }))
        .unwrap()
    }

    fn started(history: &History, hints: &[&str]) -> (i64, String, Terminal) {
        let (launch, key) = start(history, "core", "bot", None, "{}", INSTRUCTIONS, hints)
            .unwrap()
            .unwrap();
        let agent = terminal("t7", &key, false, 0);
        history
            .finish(launch, crate::history::State::Sent, None, Some(&agent))
            .unwrap();
        (launch, key, agent)
    }

    fn texts(history: &History) -> Vec<(i64, String)> {
        let page = history.page("core", "t7", 42, None).unwrap();
        serde_json::to_value(&page.items)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["id"].as_i64().unwrap(),
                    item["text"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn a_warm_launch_stays_out_of_the_conversation_until_its_first_message_becomes_its_row() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (launch, key, agent) = started(&history, &[]);
        // The session exists: replies, the live reply and the event stream find it by its launch.
        assert_eq!(
            crate::live_reply::launch_key(&history, "core", "t7", 42).unwrap(),
            Some(key.clone())
        );
        assert!(texts(&history).is_empty());
        assert!(history.conversations().unwrap().is_empty());
        assert_eq!(
            Start::of(&history, &agent),
            Start {
                ready: false,
                warm: true,
                warm_ends_ms: Start::of(&history, &agent).warm_ends_ms
            }
        );
        assert!(starting(&history, &agent));
        assert!(Start::of(&history, &terminal("t7", &key, true, 0)).ready);
        assert!(!starting(&history, &terminal("t7", &key, true, 0)));

        let (first, _) = history
            .start_task("core", &agent, "hi", None, false, &[])
            .unwrap();
        assert_eq!(first, launch, "the first message is the launch row");
        assert_eq!(texts(&history), vec![(launch, "hi".to_owned())]);
        history
            .finish(first, crate::history::State::Sent, None, None)
            .unwrap();
        // The next message is a row of its own, and a reply is saved for the same launch.
        let (second, _) = history
            .start_task("core", &agent, "and again", None, false, &[])
            .unwrap();
        assert!(second > launch);
        assert!(
            crate::history::publish_reply(history.file(), &key, "Codex", "Hello.", None).unwrap()
        );
        assert_eq!(texts(&history).len(), 3);
        assert_eq!(history.conversations().unwrap().len(), 1);
    }

    #[test]
    fn a_reply_before_the_first_message_keeps_the_order_it_was_written_in() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (launch, key, agent) = started(&history, &[]);
        // Someone typed into the agent's terminal, and its hook saved the answer.
        assert!(
            crate::history::publish_reply(history.file(), &key, "Codex", "Typed.", None).unwrap()
        );
        let (first, _) = history
            .start_task("core", &agent, "hi", None, false, &[])
            .unwrap();
        assert!(first > launch);
        let shown = texts(&history);
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].1, "Typed.");
        assert_eq!(shown[1], (first, "hi".to_owned()));
        // That agent has had a turn, so it is not one to end for being idle.
        assert!(idle(&history, i64::MAX).unwrap().is_empty());
    }

    #[test]
    fn the_first_task_carries_what_a_launch_with_a_task_types_and_only_the_first() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (launch, key, _) = started(&history, &[RESULTS_HINT, PROJECTS]);
        let kept = waiting(&history, &key).unwrap().unwrap();
        let hints: Vec<&str> = kept.hints.iter().map(String::as_str).collect();
        assert_eq!(hints, [RESULTS_HINT, PROJECTS]);
        assert_eq!(
            first_message("hi", &kept.instructions, &hints).unwrap(),
            first_message("hi", INSTRUCTIONS, &[RESULTS_HINT, PROJECTS]).unwrap()
        );
        let typed = first_message("hi", INSTRUCTIONS, &[RESULTS_HINT, PROJECTS]).unwrap();
        assert!(typed.contains("standing_instructions") && typed.contains("SWARMHUB_RESULTS"));
        assert!(typed.contains(PROJECTS) && typed.contains(r#""current_task":"hi""#));
        assert_eq!(first_message("hi", "", &[]).unwrap(), "hi");
        assert_eq!(
            first_message("hi", "", &[PROJECTS]).unwrap(),
            format!("hi | {PROJECTS}")
        );
        assert!(first_message(&"x".repeat(16_380), "", &[PROJECTS]).is_err());
        // A note for a bot goes last, on its own lines, and is left out when it does not fit.
        let note =
            format!("{NOTE_LEAD} for the bot \"Infra\"] Offer first.\n- Ask before deleting.");
        assert_eq!(
            first_message("hi", "", &[PROJECTS, &note]).unwrap(),
            format!("hi | {PROJECTS}\n\n{note}")
        );
        assert_eq!(
            first_message("hi", "", &[&note]).unwrap(),
            format!("hi\n\n{note}")
        );
        let both = first_message("hi", INSTRUCTIONS, &[PROJECTS, &note]).unwrap();
        assert!(
            both.contains("Offer first.") && both.contains(PROJECTS) && both.contains(INSTRUCTIONS)
        );
        let long = "x".repeat(16_380);
        assert_eq!(first_message(&long, "", &[&note]).unwrap(), long);
        let long = "x".repeat(16_200);
        assert_eq!(
            first_message(&long, INSTRUCTIONS, &[&note]).unwrap(),
            first_message(&long, INSTRUCTIONS, &[]).unwrap()
        );

        mark(&history, launch, "tried_ms").unwrap();
        assert!(
            waiting(&history, &key).unwrap().is_some(),
            "not confirmed yet"
        );
        mark(&history, launch, "delivered_ms").unwrap();
        assert!(waiting(&history, &key).unwrap().is_none());
        let agent = terminal("t7", &key, true, 1);
        assert_eq!(
            Start::of(&history, &agent),
            Start {
                ready: true,
                warm: false,
                warm_ends_ms: None
            }
        );
        // An agent that did not start warm is ready as soon as it runs, whatever it reports.
        let (_, other) = history
            .start_launch("core", "other", "Read this", None, "{}", "")
            .unwrap()
            .unwrap();
        assert!(Start::of(&history, &terminal("t8", &other, false, 0)).ready);
    }

    #[test]
    fn only_an_agent_nobody_wrote_to_is_ended_and_the_limits_stay_within_bounds() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (launch, key, agent) = started(&history, &[]);
        assert!(idle(&history, 0).unwrap().is_empty(), "not old enough");
        let due = idle(&history, i64::MAX).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(
            (
                due[0].launch,
                due[0].key.as_str(),
                due[0].address.as_str(),
                due[0].created
            ),
            (launch, key.as_str(), "t7", 42)
        );
        assert!(untouched(&agent));
        assert!(
            untouched(&terminal("t7", &key, true, 1)),
            "Codex's own start"
        );
        assert!(!untouched(&terminal("t7", &key, true, 2)));
        let working: Terminal = serde_json::from_value(serde_json::json!({
            "address":"t7","name":"bot","state":"live","status":{"state":"working"},"template":"fixture",
            "created_ms":42,"exit_code":null,"reason":null,"first_message":null,"reported":true,"turn":0,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }))
        .unwrap();
        assert!(!untouched(&working));
        // A task on its way, even one Core never confirmed, keeps the agent.
        mark(&history, launch, "tried_ms").unwrap();
        assert!(idle(&history, i64::MAX).unwrap().is_empty());
        assert!(Start::of(&history, &agent).warm_ends_ms.is_none());

        assert_eq!(idle_limit(None), Some(30 * 60_000));
        assert_eq!(idle_limit(Some("0")), None);
        assert_eq!(idle_limit(Some(" 5 ")), Some(5 * 60_000));
        assert_eq!(idle_limit(Some("soon")), Some(30 * 60_000));
        assert_eq!(start_wait(None, Wait::Queued), Duration::from_secs(300));
        assert_eq!(start_wait(Some("1"), Wait::Queued), Duration::from_secs(30));
        assert_eq!(
            start_wait(Some("9000"), Wait::Queued),
            Duration::from_secs(1800)
        );
        // A caller that is held is not kept for minutes.
        assert_eq!(start_wait(None, Wait::Held), HELD_WAIT);
        assert_eq!(start_wait(Some("40"), Wait::Held), Duration::from_secs(40));
    }

    #[test]
    fn outbox_recovery_allows_single_guarded_retry_only_with_unobserved_probe() {
        let outbox = Wait::Outbox { id: 1, task: 10 };
        // Antigravity outbox: bare composer + active probe + !observed + authorized + no approval -> allowed.
        assert!(allow_recovery_write(outbox, true, true, false, true, false));
        // Transcript observed USER_INPUT -> vetoed.
        assert!(!allow_recovery_write(outbox, true, true, false, true, true));
        // Non-Antigravity outbox (no transcript probe) with bare composer -> vetoed (never repastes).
        assert!(!allow_recovery_write(outbox, true, true, false, false, false));
        // Visible composer input (Enter only) -> allowed even without a probe.
        assert!(allow_recovery_write(outbox, true, true, true, false, false));
        // Gated by wait.check_delivery and !approvals.waits_on.
        assert!(!allow_recovery_write(outbox, false, true, false, true, false));
        assert!(!allow_recovery_write(outbox, true, false, false, true, false));
        assert!(!allow_recovery_write(outbox, true, false, true, true, false));
        // A queued message gets the Enter its paste lost under the same rules, and is never pasted again.
        let queued = Wait::BotMessage { task: 10 };
        assert!(allow_recovery_write(queued, true, true, true, false, false));
        assert!(!allow_recovery_write(queued, true, true, false, true, false));
        assert!(!allow_recovery_write(queued, false, true, true, false, false));
        assert!(!allow_recovery_write(queued, true, false, true, false, false));
        // Other waits remain gated only by delivery_ok.
        assert!(allow_recovery_write(Wait::Queued, true, false, false, false, false));
        assert!(!allow_recovery_write(Wait::Queued, false, true, true, true, false));
    }

    #[tokio::test]
    async fn an_idle_warm_session_in_the_holder_ends_without_core() {
        use crate::sessions::bound::testing;
        let desk = crate::staging_tests::desk().await;
        let history = &desk.w.history;
        // Launched under an earlier Core, which the session outlives.
        let (launch, key) =
            start(history, "earlier-core", "bot", None, "{}", INSTRUCTIONS, &[]).unwrap().unwrap();
        let agent = testing::start(&desk, launch, &key, "bot").await;
        assert_eq!(end_stale_core_launches(history, "core").unwrap(), 0);

        // A limit in the future: the launch counts as idle at once.
        end_idle(&desk.w, -60_000).await.unwrap();
        let ended: bool = history
            .db()
            .unwrap()
            .query_row("SELECT ended_ms IS NOT NULL FROM warm_launches WHERE launch=?1", [launch], |r| r.get(0))
            .unwrap();
        assert!(ended);
        assert!(matches!(desk.w.agent(&agent.address, agent.created_ms).await, Err(Failure::Missing)));
        assert!(testing::core_calls(&desk).is_empty());
        desk.close().await;
    }

    #[test]
    fn stale_core_warm_launches_are_marked_ended() {
        let scratch = tempfile::tempdir().unwrap();
        let history = History::open_at(&scratch.path().join("workspace")).unwrap();
        let (old_launch, _old_key, _old_agent) = started(&history, &[]);
        let (cur_launch, cur_key) =
            start(&history, "new-core", "bot", None, "{}", INSTRUCTIONS, &[])
                .unwrap()
                .unwrap();
        let cur_agent = terminal("t8", &cur_key, false, 0);
        history
            .finish(cur_launch, crate::history::State::Sent, None, Some(&cur_agent))
            .unwrap();

        let ended = end_stale_core_launches(&history, "new-core").unwrap();
        assert_eq!(ended, 1);

        let db = history.db().unwrap();
        let old_ended: Option<i64> = db
            .query_row("SELECT ended_ms FROM warm_launches WHERE launch=?1", [old_launch], |r| r.get(0))
            .unwrap();
        let cur_ended: Option<i64> = db
            .query_row("SELECT ended_ms FROM warm_launches WHERE launch=?1", [cur_launch], |r| r.get(0))
            .unwrap();
        assert!(old_ended.is_some());
        assert!(cur_ended.is_none());
        drop(db);
        assert_eq!(idle(&history, i64::MAX).unwrap().len(), 1);
    }

    async fn mock_core_workspace(
        history: &History,
        socket: std::path::PathBuf,
        agent: serde_json::Value,
    ) -> Workspace {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let agent = agent.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let result = match req["method"].as_str().unwrap_or("") {
                            "hello" => serde_json::json!({
                                "generation": 1,
                                "version": "test",
                                "core": {"id": "core"},
                                "methods": ["terminal.get"]
                            }),
                            "terminal.get" => agent.clone(),
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                        let _ = write.write_all(resp.as_bytes()).await;
                        let _ = write.write_all(b"\n").await;
                    }
                });
            }
        });
        Workspace {
            core: crate::core::Core(socket),
            worker_core: None,
            history: history.clone(),
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: crate::approvals::Desk::default(),
            drafts: crate::live_reply::Drafts::default(),
            connected_files: None,
            drive_access: crate::drive_access::Desk::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            browser_boxes: Default::default(),
            port: 0,
            token: "test-token".into(),
        }
    }

    fn antigravity_terminal(address: &str, key: &str, created_ms: u64) -> Terminal {
        serde_json::from_value(serde_json::json!({
            "address": address,
            "name": "Jarvis",
            "state": "live",
            "status": {"state": "idle", "app": "antigravity", "msg": ""},
            "template": crate::runtimes::ANTIGRAVITY_TEMPLATE,
            "created_ms": created_ms,
            "exit_code": null,
            "reason": null,
            "first_message": null,
            "reported": true,
            "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        }))
        .unwrap()
    }

    #[test]
    fn the_browser_tools_get_thirty_seconds_and_the_log_says_how_long_they_took() {
        assert_eq!(MCP_READY_WAIT, Duration::from_secs(30));
        // Most of a held caller's time stays for the agent's own start.
        assert!(MCP_READY_WAIT * 2 < HELD_WAIT);
        assert_eq!(
            mcp_wait_line(false, Duration::from_millis(30_120), MCP_READY_WAIT),
            "Warm start: swarmhub_browser MCP tool registration timed out after 30120 ms (limit 30000 ms); delivering Turn 1 anyway."
        );
        assert_eq!(
            mcp_wait_line(true, Duration::from_millis(18_450), MCP_READY_WAIT),
            "Warm start: swarmhub_browser MCP tools registered after 18450 ms."
        );
    }

    #[tokio::test]
    async fn mcp_readiness_gate_waits_for_browser_mcp_before_turn_one() {
        let (scratch, history) = crate::bots::testing::journal(&["Jarvis"]);
        let home = scratch.path().join("home");
        let mcp_dir = home.join(".gemini/antigravity-cli/mcp/swarmhub_browser");
        std::fs::create_dir_all(&mcp_dir).unwrap();

        let bots = crate::bots::all(&history.db().unwrap()).unwrap();
        let jarvis_agent = &bots.iter().find(|b| b.name == "Jarvis").unwrap().agent_name;

        let (_launch, key) = start(
            &history,
            "core",
            jarvis_agent,
            None,
            r#"{"harness":"Antigravity CLI"}"#,
            INSTRUCTIONS,
            &[],
        )
        .unwrap()
        .unwrap();
        let created_ms = now().max(1) as u64;
        let agent = antigravity_terminal("t7", &key, created_ms);
        let agent_json = serde_json::json!({
            "address": "t7",
            "name": "Jarvis",
            "state": "live",
            "status": {"state": "idle", "app": "antigravity", "msg": ""},
            "template": crate::runtimes::ANTIGRAVITY_TEMPLATE,
            "created_ms": created_ms,
            "exit_code": null,
            "reason": null,
            "first_message": null,
            "reported": true,
            "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": key}
        });
        let w = mock_core_workspace(&history, scratch.path().join("core.sock"), agent_json).await;

        let mcp_dir_writer = mcp_dir.clone();
        let boxes = w.browser_boxes.clone();
        let listed_key = key.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(150)).await;
            boxes.mark_mcp_tools_listed(&listed_key);
            std::fs::write(mcp_dir_writer.join("browser_click.json"), "{}").unwrap();
        });

        let started_at = Instant::now();
        let ready = ready_with_mcp_timeout(
            &w,
            &agent,
            Wait::Held,
            Duration::from_secs(5),
            Some(&home),
        )
        .await
        .unwrap();
        assert_eq!(ready.address, "t7");
        let elapsed = started_at.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(2),
            "expected gate to wait for MCP registration (~350ms) and return promptly, got {elapsed:?}",
        );
    }

    #[tokio::test]
    async fn mcp_readiness_gate_bounds_timeout_when_mcp_fails_and_skips_non_browser_bots() {
        let (scratch, history) = crate::bots::testing::journal(&["Jarvis", "Coder"]);
        let home = scratch.path().join("home");
        std::fs::create_dir_all(&home).unwrap();

        let bots = crate::bots::all(&history.db().unwrap()).unwrap();
        let coder_agent = &bots.iter().find(|b| b.name == "Coder").unwrap().agent_name;
        let jarvis_agent = &bots.iter().find(|b| b.name == "Jarvis").unwrap().agent_name;

        // 1. Non-browser Antigravity bot ("Coder", since Jarvis holds Browser Box) skips the gate immediately.
        let (_coder_launch, coder_key) = start(
            &history,
            "core",
            coder_agent,
            None,
            r#"{"harness":"Antigravity CLI"}"#,
            INSTRUCTIONS,
            &[],
        )
        .unwrap()
        .unwrap();
        let created_ms = now().max(1) as u64;
        let coder = antigravity_terminal("t8", &coder_key, created_ms);
        let coder_json = serde_json::json!({
            "address": "t8",
            "name": "Coder",
            "state": "live",
            "status": {"state": "idle", "app": "antigravity", "msg": ""},
            "template": crate::runtimes::ANTIGRAVITY_TEMPLATE,
            "created_ms": created_ms,
            "exit_code": null,
            "reason": null,
            "first_message": null,
            "reported": true,
            "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": coder_key}
        });
        let w_coder =
            mock_core_workspace(&history, scratch.path().join("coder.sock"), coder_json).await;
        let started_coder = Instant::now();
        ready_with_mcp_timeout(
            &w_coder,
            &coder,
            Wait::Held,
            Duration::from_secs(5),
            Some(&home),
        )
        .await
        .unwrap();
        assert!(
            started_coder.elapsed() < Duration::from_millis(200),
            "non-browser bot should not stall on MCP gate",
        );

        // 2. Browser-holder Antigravity bot whose MCP server never registers bounds timeout cleanly.
        let (_jarvis_launch, jarvis_key) = start(
            &history,
            "core",
            jarvis_agent,
            None,
            r#"{"harness":"Antigravity CLI"}"#,
            INSTRUCTIONS,
            &[],
        )
        .unwrap()
        .unwrap();
        let jarvis = antigravity_terminal("t7", &jarvis_key, created_ms);
        let jarvis_json = serde_json::json!({
            "address": "t7",
            "name": "Jarvis",
            "state": "live",
            "status": {"state": "idle", "app": "antigravity", "msg": ""},
            "template": crate::runtimes::ANTIGRAVITY_TEMPLATE,
            "created_ms": created_ms,
            "exit_code": null,
            "reason": null,
            "first_message": null,
            "reported": true,
            "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": jarvis_key}
        });
        let w_jarvis =
            mock_core_workspace(&history, scratch.path().join("jarvis.sock"), jarvis_json).await;
        let started_jarvis = Instant::now();
        ready_with_mcp_timeout(
            &w_jarvis,
            &jarvis,
            Wait::Held,
            Duration::from_millis(300),
            Some(&home),
        )
        .await
        .unwrap();
        let elapsed = started_jarvis.elapsed();
        assert!(
            elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(2),
            "expected bounded MCP timeout (~300ms), got {elapsed:?}",
        );

        // 3. Successful relay tools/list with unchanged cache mtimes (fresh == 0) still releases promptly.
        let boxes_unchanged = w_jarvis.browser_boxes.clone();
        let key_unchanged = jarvis_key.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(100)).await;
            boxes_unchanged.mark_mcp_tools_listed(&key_unchanged);
        });
        let started_unchanged = Instant::now();
        ready_with_mcp_timeout(
            &w_jarvis,
            &jarvis,
            Wait::Held,
            Duration::from_secs(5),
            Some(&home),
        )
        .await
        .unwrap();
        let elapsed_unchanged = started_unchanged.elapsed();
        assert!(
            elapsed_unchanged >= Duration::from_millis(400)
                && elapsed_unchanged < Duration::from_secs(2),
            "expected prompt release after tools/list with unchanged cache, got {elapsed_unchanged:?}",
        );
    }

    #[test]
    fn turn_one_cap_preserves_standing_rules_over_dynamic_note() {
        let instructions = format!("Bot standing instructions. {}", "i".repeat(3_500));
        let standing_notes = format!("{NOTE_LEAD} for the bot \"Operator\"] {}", "n".repeat(6_500));
        let dynamic = format!("{} {}", crate::bots::notes::DYNAMIC_LEAD, "d".repeat(4_800));
        let standing_rules = format!(
            "{}\n### 2FA routing (two-factor)\n{}\n{}\n\n",
            crate::bots::playbooks::STANDING_RULES_LEAD,
            "Always route 2FA codes via Vault. ".repeat(60),
            crate::bots::playbooks::STANDING_RULES_END,
        );
        let task = "Check the invoice portal.";

        // Without Standing Rules, instructions + standing_notes + dynamic fits within 16 KiB.
        let base = first_message_with_dynamic(
            task,
            &instructions,
            &[standing_notes.as_str()],
            Some(dynamic.as_str()),
            false,
        )
        .unwrap();
        assert!(base.contains(NOTE_LEAD));
        assert!(base.contains(crate::bots::notes::DYNAMIC_LEAD));

        // With Standing Rules + dynamic, total would exceed 16 KiB. Turn-1 composition must
        // drop dynamic_note first so Standing Rules and NOTE_LEAD both survive!
        let composed = first_message_with_playbook(
            task,
            &standing_rules,
            &instructions,
            &[standing_notes.as_str()],
            Some(dynamic.as_str()),
            false,
            NOTE_LEAD,
        )
        .unwrap();
        assert!(core::validate_task(&composed).is_ok());
        assert!(composed.contains(crate::bots::playbooks::STANDING_RULES_LEAD), "{composed}");
        assert!(composed.contains("Always route 2FA codes via Vault."), "{composed}");
        assert!(composed.contains(NOTE_LEAD), "{composed}");
        assert!(!composed.contains(crate::bots::notes::DYNAMIC_LEAD), "dynamic_note should be dropped first");

        // Also when Standing Rules + conditional playbook exceeds 16 KiB even without dynamic_note,
        // conditional playbook is dropped while Standing Rules survive.
        let big_conditional = format!(
            "[Matched Playbook: big-cond | verified 2026-04-01]\n{}\n\n",
            "c".repeat(4_500),
        );
        let combined_prefix = format!("{standing_rules}{big_conditional}");
        let composed_standing_only = first_message_with_playbook(
            task,
            &combined_prefix,
            &instructions,
            &[standing_notes.as_str()],
            Some(dynamic.as_str()),
            false,
            NOTE_LEAD,
        )
        .unwrap();
        assert!(core::validate_task(&composed_standing_only).is_ok());
        assert!(composed_standing_only.contains(crate::bots::playbooks::STANDING_RULES_LEAD));
        assert!(composed_standing_only.contains(NOTE_LEAD));
        assert!(!composed_standing_only.contains("[Matched Playbook: big-cond"));
    }

    #[test]
    fn turn_one_outbox_drops_large_dynamic_before_standing_rules() {
        let instructions = format!("Bot standing instructions. {}", "i".repeat(3_500));
        let standing_notes = format!("{NOTE_LEAD} for the bot \"Operator\"] {}", "n".repeat(6_500));
        let dynamic = format!("{} {}", crate::bots::notes::DYNAMIC_LEAD, "d".repeat(4_800));
        let standing_rules = format!(
            "{}\n### 2FA routing (two-factor)\n{}\n{}\n\n",
            crate::bots::playbooks::STANDING_RULES_LEAD,
            "Always route 2FA codes via Vault. ".repeat(60),
            crate::bots::playbooks::STANDING_RULES_END,
        );
        let outbox_task = "FIRST run: swarmhub-herdr bot accept 77\n[Message from the bot Jarvis, passed on by SwarmHub] handoff #77\nInspect the billing portal.";

        let base = first_message_with_dynamic(
            outbox_task,
            &instructions,
            &[standing_notes.as_str()],
            Some(dynamic.as_str()),
            true,
        )
        .unwrap();
        assert!(base.starts_with("FIRST run: swarmhub-herdr bot accept 77\n"));
        assert!(base.contains(NOTE_LEAD));
        assert!(base.contains(crate::bots::notes::DYNAMIC_LEAD));

        let composed = first_message_with_playbook(
            outbox_task,
            &standing_rules,
            &instructions,
            &[standing_notes.as_str()],
            Some(dynamic.as_str()),
            true,
            NOTE_LEAD,
        )
        .unwrap();
        assert!(core::validate_task(&composed).is_ok());
        assert!(composed.starts_with("FIRST run: swarmhub-herdr bot accept 77\n"), "{composed}");
        assert!(composed.contains(crate::bots::playbooks::STANDING_RULES_LEAD), "{composed}");
        assert!(composed.contains("Always route 2FA codes via Vault."), "{composed}");
        assert!(composed.contains(NOTE_LEAD), "{composed}");
        assert!(
            !composed.contains(crate::bots::notes::DYNAMIC_LEAD),
            "dynamic_note must be dropped before Standing Rules on outbox=true",
        );

        // Also when instructions are empty and outbox=true with a large dynamic block,
        // dynamic is still dropped before Standing Rules while keeping NOTE_LEAD.
        let big_notes = format!("{NOTE_LEAD} for the bot \"Operator\"] {}", "n".repeat(9_800));
        let no_inst = first_message_with_playbook(
            outbox_task,
            &standing_rules,
            "",
            &[big_notes.as_str()],
            Some(dynamic.as_str()),
            true,
            NOTE_LEAD,
        )
        .unwrap();
        assert!(core::validate_task(&no_inst).is_ok());
        assert!(no_inst.starts_with("FIRST run: swarmhub-herdr bot accept 77\n"), "{no_inst}");
        assert!(no_inst.contains(crate::bots::playbooks::STANDING_RULES_LEAD), "{no_inst}");
        assert!(no_inst.contains(NOTE_LEAD), "{no_inst}");
        assert!(
            !no_inst.contains(crate::bots::notes::DYNAMIC_LEAD),
            "dynamic_note must be dropped before Standing Rules when instructions are empty",
        );
    }

    #[test]
    fn person_playbook_matches_queued_steer_rows_at_dequeue_time() {
        let (_scratch, history) = crate::bots::testing::journal(&["Operator"]);
        let bot = crate::bots::testing::bot(&history, "Operator");
        let launch_key = "steer-launch-key";
        let steer_id: i64 = {
            let db = history.db().unwrap();
            db.execute(
                "INSERT INTO journal (launch_key, core_id, address, created_ms, agent, kind, state, text, at_ms)
                 VALUES (?1, 'core-1', 't-1', 100, ?2, 'task', 'sent', 'initial', 100)",
                params![launch_key, bot.agent_name],
            )
            .unwrap();
            db.execute(
                "INSERT INTO bot_playbooks (bot_id, slug, title, triggers_json, priority, body_md, verified_at_ms, stale_after_d, enabled, version)
                 VALUES (?1, 'always-vault', 'Always Vault', '{\"always\":true}', 80, 'Check Vault first.', 0, 14, 1, 1)",
                [&bot.id],
            )
            .unwrap();
            db.query_row(
                "INSERT INTO journal (core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                 VALUES ('core-1', 't-1', 100, ?1, 'task', 'pending', 'Please check status.', 'steer', 200)
                 RETURNING id",
                [&bot.agent_name],
                |row| row.get(0),
            )
            .unwrap()
        };

        let injected = person_playbook(&history, launch_key, Some(steer_id)).unwrap();
        assert!(injected.contains(crate::bots::playbooks::STANDING_RULES_LEAD), "{injected}");
        assert!(injected.contains("Check Vault first."), "{injected}");
    }

    #[tokio::test]
    async fn warm_start_delivers_boot_todos_once_with_size_limit_and_skips_helpers() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (scratch, history) = crate::bots::testing::journal(&["Alpha"]);
        let alpha = crate::bots::testing::bot(&history, "Alpha");
        let created = now();

        // Seed 20 open todos so the boot block exercises its byte cap.
        let first_todo_id: i64 = {
            let db = history.db().unwrap();
            let mut first = 0;
            for i in 1..=20 {
                let id: i64 = db
                    .query_row(
                        "INSERT INTO bot_todos(bot, title, status, source, created_ms, updated_ms, sort_order)
                         VALUES (?1, ?2, 'in_progress', 'bot', ?3, ?3, ?4) RETURNING id",
                        params![
                            alpha.id,
                            format!("Warm boot task {i} with a long descriptive title to exceed byte budget"),
                            created - i * 60_000,
                            i
                        ],
                        |r| r.get(0),
                    )
                    .unwrap();
                if i == 1 {
                    first = id;
                }
            }
            first
        };

        // Start a warm bot session and a warm helper session.
        let (bot_launch, bot_key) =
            start(&history, "core", &alpha.agent_name, None, "{}", "", &[])
                .unwrap()
                .unwrap();
        let bot_term_json = serde_json::json!({
            "address": "t1",
            "name": alpha.agent_name,
            "state": "live",
            "status": {"state": "idle"},
            "template": "fixture",
            "created_ms": 42,
            "exit_code": null,
            "reason": null,
            "first_message": null,
            "reported": true,
            "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": bot_key}
        });
        let bot_term: Terminal = serde_json::from_value(bot_term_json.clone()).unwrap();
        history
            .finish(bot_launch, crate::history::State::Sent, None, Some(&bot_term))
            .unwrap();

        let helper_agent = format!("{}-helper", alpha.agent_name);
        let (helper_launch, helper_key) =
            start(&history, "core", &helper_agent, None, "{}", INSTRUCTIONS, &[])
                .unwrap()
                .unwrap();
        let helper_term_json = serde_json::json!({
            "address": "t2",
            "name": helper_agent,
            "state": "live",
            "status": {"state": "idle"},
            "template": "fixture",
            "created_ms": 43,
            "exit_code": null,
            "reason": null,
            "first_message": null,
            "reported": true,
            "turn": 0,
            "labels": {"swarmhub.workspace": "agent", "swarmhub.launch": helper_key}
        });
        let helper_term: Terminal = serde_json::from_value(helper_term_json.clone()).unwrap();
        history
            .finish(helper_launch, crate::history::State::Sent, None, Some(&helper_term))
            .unwrap();
        history
            .db()
            .unwrap()
            .execute(
                "INSERT INTO helpers(launch, parent_key, name, difficulty, template, model)
                 VALUES (?1, ?2, 'worker', 'easy', 'code', 'default')",
                params![helper_launch, bot_key],
            )
            .unwrap();

        let sent_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let terminals = Arc::new(vec![bot_term_json, helper_term_json]);
        let socket = scratch.path().join("warm-boot-todos.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let sent_clone = sent_prompts.clone();
        let terms_clone = terminals.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let sent_clone = sent_clone.clone();
                let terms_clone = terms_clone.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let result = match req["method"].as_str().unwrap_or("") {
                            "hello" => serde_json::json!({
                                "generation": 1,
                                "version": "test",
                                "core": {"id": "core"},
                                "methods": ["terminal.get", "terminal.send"]
                            }),
                            "terminal.read" => serde_json::json!({"text": ">\n", "complete": true}),
                            "terminal.get" => {
                                let addr = req["params"]["terminal"].as_str().unwrap_or("");
                                terms_clone
                                    .iter()
                                    .find(|t| t["address"].as_str() == Some(addr))
                                    .cloned()
                                    .unwrap_or_else(|| serde_json::json!({"address": addr, "state": "ended"}))
                            }
                            "terminal.send" => {
                                let text = req["params"]["text"].as_str().unwrap_or("").to_owned();
                                sent_clone.lock().unwrap().push(text);
                                serde_json::json!({"status": "working", "started": true, "turn": 1})
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                        let _ = write.write_all(resp.as_bytes()).await;
                        let _ = write.write_all(b"\n").await;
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
            drafts: crate::live_reply::Drafts::default(),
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

        // Turn 1 on warm bot session: includes boot todos ONCE within BOOT_TODOS_MAX_BYTES.
        send_with_riders(&w, &bot_term, "First user task".into(), None, None, Wait::Held, vec![])
            .await
            .unwrap();
        // Turn 2 on same session: must NOT include boot todos again.
        send_with_riders(&w, &bot_term, "Second user task".into(), None, None, Wait::Held, vec![])
            .await
            .unwrap();
        // Turn 1 on warm helper session: helpers must NEVER receive boot todos.
        send_with_riders(&w, &helper_term, "Helper work".into(), None, None, Wait::Held, vec![])
            .await
            .unwrap();

        let prompts = sent_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 3);
        let lead = crate::bots::todo_autotrack::BOOT_TODOS_LEAD;
        let turn1_body = crate::profiles::unwrap_launch_task(&prompts[0])
            .unwrap_or_else(|| prompts[0].clone());
        assert_eq!(turn1_body.matches(lead).count(), 1, "turn 1 must include boot todos once: {turn1_body}");
        assert!(turn1_body.contains(&format!("#todo-{first_todo_id} [in_progress]")));
        assert!(turn1_body.contains("more; call todo_list"));
        let start_idx = turn1_body.find(lead).unwrap();
        let tail = &turn1_body[start_idx..];
        let section = tail.split("\n\n").next().unwrap_or(tail);
        assert!(
            section.len() <= crate::bots::todo_autotrack::BOOT_TODOS_MAX_BYTES,
            "warm boot todos section {} > {}",
            section.len(),
            crate::bots::todo_autotrack::BOOT_TODOS_MAX_BYTES
        );
        assert!(!prompts[1].contains(lead), "turn 2 must not repeat boot todos: {}", prompts[1]);
        assert!(!prompts[2].contains(lead), "helper warm start must not get boot todos: {}", prompts[2]);

        server.abort();
    }
}
