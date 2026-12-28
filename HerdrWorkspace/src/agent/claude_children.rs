//! Claude's Agent tool can launch a background task and return before its start hook.
//! Merge its receipt and lifecycle records by child ID inside the owning workspace launch.
//!
//! A sub-agent ends with its SubagentStop. That one event can be lost: the hook gives up on a busy disk, or the program
//! is killed. The row then said "working" for days (#todo-7091), so three other signs end it too: a Stop of the parent
//! that no longer names it (`parent_stopped`), Claude's own transcript of it, and the end of its session (`reconcile`).
use super::child_output::ChildCommandOutput;
use crate::{
    core::Terminal,
    history::{self, History},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

/// How long the SubagentStop hook goes on trying to save an end. It has to fit into `REPLY_HOOK_SECONDS`.
const STOP_BUDGET: Duration = Duration::from_secs(20);
/// A transcript that was written to this recently can still go on, and the hook of a stop can still be saving it.
const SETTLE_MS: i64 = 60_000;
/// A sub-agent that has shown no sign of life for this long runs no more, unless its session waits for a person.
const SILENT_MS: i64 = 6 * 60 * 60 * 1000;
/// A session can be younger than the list of terminals it is missing from.
const UNLISTED_GRACE_MS: i64 = 5_000;
/// How much of the end of a transcript is read. The last message of a sub-agent is far smaller.
const TAIL: u64 = 1024 * 1024;

#[derive(Default, Deserialize, Serialize)]
struct Record {
    session: String,
    parent_agent: Option<String>,
    role: String,
    name: String,
    model: Option<String>,
    task: String,
    reply: String,
    created: i64,
    ended: Option<i64>,
    #[serde(default)]
    stopped: bool,
    last_stop_call: Option<String>,
    #[serde(default)]
    stop_controls: bool,
    #[serde(default)]
    run_generation: u64,
    requested_at: Option<i64>,
    requested_prompt: Option<String>,
    steps: Vec<Step>,
    terminal: Option<ChildCommandOutput>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    previous_runs: String,
    prompt_id: Option<String>,
    pending_assignment: Option<Assignment>,
    #[serde(default)]
    awaiting_assignment: bool,
    last_resume_call: Option<String>,
    /// Claude's transcript of the parent session. Those of its sub-agents lie in a folder beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_transcript: Option<String>,
    /// Its call returned while it ran, so its parent names it in every Stop until it ends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    background: bool,
    /// `ended` was worked out later, without a SubagentStop. A new tool call takes it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    inferred: bool,
}

/// How a run ended whose SubagentStop was not saved.
#[derive(Debug, PartialEq)]
struct Ending {
    at: i64,
    reply: Option<String>,
    stopped: bool,
}

#[derive(Deserialize, Serialize)]
struct Assignment {
    prompt_id: Option<String>,
    task: String,
}

#[derive(Deserialize, Serialize)]
struct Step {
    call: String,
    started_ms: Option<i64>,
    completed_ms: Option<i64>,
    text: String,
    state: String,
}

pub(super) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn text(value: &Value, max: usize) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(max).collect())
}

impl Record {
    fn summary(&self, thread: &str) -> Value {
        let name = if !self.name.is_empty() {
            &self.name
        } else if !self.role.is_empty() {
            &self.role
        } else {
            "Claude agent"
        };
        let sidebar = self.steps.last().filter(|_| self.ended.is_none() && !self.stopped).map(|step| {
            let (tool, path) = step.text.split_once(' ').unwrap_or((&step.text, ""));
            crate::tool_activity::sidebar_label(tool, Some(path))
        });
        json!({
            "sidebar_summary":sidebar, "id":thread, "runtime":"claude", "parent":self.parent_agent.as_deref().unwrap_or(&self.session),
            "name":name, "model":self.model, "created_ms":self.created, "completed_ms":self.ended,
            "active_turn":self.prompt_id.as_ref().filter(|_| self.stop_controls && self.ended.is_none()).map(|_| self.run_generation.to_string()),
            "state":if self.stopped {"stopped"} else if self.ended.is_none() {"working"} else if self.reply.is_empty() {"finished"} else {"answered"},
            "task":self.task.chars().take(300).collect::<String>(), "reply":self.reply.chars().take(300).collect::<String>()
        })
    }

    fn start(&mut self, prompt: Option<String>) {
        if self.ended.take().is_some() {
            let transcript = self.transcript();
            let start = transcript.ceil_char_boundary(transcript.len().saturating_sub(64 * 1024));
            self.previous_runs = transcript[start..].to_owned();
            self.run_generation += 1;
            self.stopped = false;
            self.inferred = false;
            self.requested_at = None;
            self.requested_prompt = None;
            self.task.clear();
            self.awaiting_assignment = true;
            self.created = history::now();
            self.reply.clear();
            self.steps.clear();
            self.terminal = None;
        }
        self.prompt_id = prompt;
        if let Some(assignment) = self.pending_assignment.take()
            && (self.prompt_id.is_none() || assignment.prompt_id.is_none() || assignment.prompt_id == self.prompt_id)
        {
            self.task = assignment.task;
            self.awaiting_assignment = false;
        }
    }

    fn stop(&mut self, call: &str) {
        if self.last_stop_call.as_deref() == Some(call) {
            return;
        }
        self.last_stop_call = Some(call.into());
        self.stopped = true;
        self.inferred = false;
        self.ended.get_or_insert_with(history::now);
        for step in &mut self.steps {
            if step.state == "Running" {
                step.state = "Stopped".into();
                step.completed_ms = self.ended;
            }
        }
    }

    /// The last moment at which something was saved about this run.
    fn last_seen(&self) -> i64 {
        self.steps
            .iter()
            .flat_map(|step| [step.started_ms, step.completed_ms])
            .flatten()
            .fold(self.created, i64::max)
    }

    fn infer_end(&mut self, end: Ending) {
        if self.ended.is_some() {
            return;
        }
        // A row that ended as it began is a side agent (`listed`).
        self.ended = Some(end.at.max(self.created + 1));
        self.inferred = true;
        self.stopped = end.stopped;
        if let Some(reply) = end.reply {
            self.reply = reply;
        }
        let last_state = if end.stopped { "Stopped" } else { "Finished" };
        for step in &mut self.steps {
            if step.state == "Running" {
                step.state = last_state.into();
                step.completed_ms = self.ended;
            }
        }
    }

    fn take_back_inferred_end(&mut self) {
        if self.inferred {
            self.inferred = false;
            self.ended = None;
            self.stopped = false;
            self.reply.clear();
        }
    }

    fn resume_assignment(&mut self, assignment: Assignment, call: Option<String>) {
        if call.is_some() && self.last_resume_call == call {
            return;
        }
        self.last_resume_call = call;
        // The tool receipt may arrive just before Start, during work, or just after
        // Stop. A fast resumed run can still be waiting for its first assignment.
        if self.ended.is_some()
            && (!self.awaiting_assignment || self.prompt_id != assignment.prompt_id)
        {
            self.pending_assignment = Some(assignment);
        } else {
            self.task = assignment.task;
            self.awaiting_assignment = false;
        }
    }

    fn transcript(&self) -> String {
        let mut parts = Vec::new();
        if !self.previous_runs.is_empty() {
            parts.push(self.previous_runs.clone());
        }
        if !self.task.is_empty() {
            parts.push(format!("Task {}", self.task));
        }
        for step in &self.steps {
            parts.push(format!("{} · {}", step.state, step.text));
        }
        if let Some(terminal) = &self.terminal {
            parts.push(format!("$ {}\n{}", terminal.command, terminal.output));
        }
        if !self.reply.is_empty() {
            parts.push(format!("Claude {}", self.reply));
        }
        if self.stopped {
            parts.push("Stopped".into());
        }
        parts.join("\n\n")
    }
}

/// Whether an event may add a thread for a child not seen before. Only Claude's Agent tool starts a sub-agent:
/// its call and its SubagentStart. Claude Code's own side agents (the next message it suggests to the person,
/// for one) stop without a start, so their stop, tools and shell output add nothing.
#[derive(Clone, Copy, PartialEq)]
enum Seen { Starts, Known }

fn update(
    journal: &Path,
    key: &str,
    session: &str,
    child: &str,
    seen: Seen,
    apply: impl FnOnce(&mut Record),
) -> rusqlite::Result<()> {
    if !identifier(session) || !identifier(child) || child == session {
        return Ok(());
    }
    update_on(&mut history::connection(journal)?, key, session, child, seen, apply)
}

fn update_on(
    db: &mut Connection,
    key: &str,
    session: &str,
    child: &str,
    seen: Seen,
    apply: impl FnOnce(&mut Record),
) -> rusqlite::Result<()> {
    if !identifier(session) || !identifier(child) || child == session {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(launch) = tx
        .query_row("SELECT id FROM journal WHERE launch_key=?1", [key], |r| {
            r.get::<_, i64>(0)
        })
        .optional()?
    else {
        return Ok(());
    };
    let previous: Option<String> = tx
        .query_row(
            "SELECT record FROM claude_children WHERE launch=?1 AND thread=?2",
            params![launch, child],
            |r| r.get(0),
        )
        .optional()?;
    let mut record: Record = match previous.as_deref() {
        Some(raw) => serde_json::from_str(raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        None if seen == Seen::Known => return Ok(()),
        None => Record {
            session: session.into(),
            created: history::now(),
            ..Record::default()
        },
    };
    if record.session != session {
        return Ok(());
    }
    apply(&mut record);
    let saved = serde_json::to_string(&record).expect("Claude child record contains JSON values");
    if previous.as_deref() != Some(&saved) {
        tx.execute("INSERT INTO claude_children(launch,thread,record,summary,transcript) VALUES(?1,?2,?3,?4,?5)
            ON CONFLICT(launch,thread) DO UPDATE SET record=excluded.record,summary=excluded.summary,
            transcript=excluded.transcript,revision=claude_children.revision+1",
            params![launch,child,saved,record.summary(child).to_string(),record.transcript()])?;
    }
    tx.commit()
}

pub(super) fn hook() -> Result<(), Box<dyn std::error::Error>> {
    let (journal, key) = super::session()?;
    let e: Value = serde_json::from_str(&super::read_input(super::MAX_HOOK)?)?;
    Ok(apply(&journal, &key, &e)?)
}

/// Record one Claude Code hook event about a sub-agent of the session.
fn apply(journal: &Path, key: &str, e: &Value) -> rusqlite::Result<()> {
    let Some(session) = e["session_id"].as_str() else {
        return Ok(());
    };
    match e["hook_event_name"].as_str() {
        Some("SubagentStart") => {
            if let Some(child) = e["agent_id"].as_str() {
                update(journal, key, session, child, Seen::Starts, |row| {
                    if let Some(role) = text(&e["agent_type"], 120) {
                        row.role = role;
                    }
                    if let Some(path) = text(&e["transcript_path"], 4_096) {
                        row.parent_transcript = Some(path);
                    }
                    row.stop_controls = std::env::var_os(super::claude_control::ENABLED).is_some();
                    row.start(text(&e["prompt_id"], 128));
                })?;
            }
        }
        Some("SubagentStop") => {
            if let Some(child) = e["agent_id"].as_str() {
                let ended = history::now();
                // Claude says this once. A database that was locked for three seconds used to lose it.
                history::run_queued_write_with_budget(journal, STOP_BUDGET, |db| {
                    update_on(db, key, session, child, Seen::Known, |row| {
                        if let Some(role) = text(&e["agent_type"], 120) {
                            row.role = role;
                        }
                        row.take_back_inferred_end();
                        row.ended.get_or_insert(ended);
                        if let Some(reply) = text(&e["last_assistant_message"], 24_000) {
                            row.reply = reply;
                        }
                    })
                })?;
            }
        }
        Some("PostToolUse") if e["tool_name"] == "TaskStop" => {
            let result = &e["tool_response"];
            if result["task_type"] == "local_agent"
                && let Some(child) = result["task_id"].as_str()
                && e["tool_input"]["task_id"] == child
                && let Some(call) = e["tool_use_id"].as_str().filter(|id| identifier(id))
            {
                update(journal, key, session, child, Seen::Known, |row| row.stop(call))?;
            }
        }
        Some("PostToolUse") if e["tool_name"] == "SendMessage" => {
            let result = &e["tool_response"];
            if result["success"] == true
                && let Some(child) = result["resumedAgentId"].as_str()
                && let Some(task) = text(&e["tool_input"]["message"], 8_000)
            {
                update(journal, key, session, child, Seen::Known, |row| {
                    row.resume_assignment(Assignment { prompt_id: text(&e["prompt_id"], 128), task },
                                          text(&e["tool_use_id"], 128));
                })?;
            }
        }
        Some("PostToolUse") if matches!(e["tool_name"].as_str(), Some("Agent" | "Task")) => {
            let result = &e["tool_response"];
            let input = &e["tool_input"];
            if let Some(child) = result["agentId"].as_str() {
                update(journal, key, session, child, Seen::Starts, |row| {
                    if let Some(parent) = e["agent_id"]
                        .as_str()
                        .filter(|p| identifier(p) && *p != child)
                    {
                        row.parent_agent = Some(parent.into());
                    }
                    if row.previous_runs.is_empty()
                        && let Some(task) = text(&input["prompt"], 8_000).or_else(|| text(&result["prompt"], 8_000))
                    {
                        row.task = task;
                    }
                    if let Some(name) = text(&input["name"], 120)
                        .or_else(|| text(&result["description"], 120))
                        .or_else(|| text(&input["description"], 120))
                    {
                        row.name = name;
                    }
                    if let Some(model) = text(&result["resolvedModel"], 120) {
                        row.model = Some(model);
                    }
                    if let Some(path) = text(&e["transcript_path"], 4_096) {
                        row.parent_transcript = Some(path);
                    }
                    if result["status"] == "async_launched" {
                        row.background = true;
                    }
                    // A foreground call returns when its sub-agent is done, even if its start and stop were lost.
                    if result["status"] == "completed" {
                        row.take_back_inferred_end();
                        row.ended.get_or_insert_with(history::now);
                    }
                })?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// This hook only receives Bash completions. Other tool results can contain entire
/// documents and continue through the ordinary tool-activity hook without being read.
pub(super) fn shell() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Read;
    #[derive(Deserialize)]
    struct Input {
        command: String,
        /// What the command is for, in the bot's own words.
        description: Option<String>,
    }
    #[derive(Deserialize)]
    struct Output {
        stdout: Option<String>,
        stderr: Option<String>,
        /// Set when the command was left running in the background.
        #[serde(rename = "backgroundTaskId")]
        background: Option<String>,
    }
    #[derive(Deserialize)]
    struct Event {
        agent_id: Option<String>,
        session_id: String,
        tool_input: Input,
        tool_response: Option<Output>,
        error: Option<String>,
    }
    let Ok(event) = serde_json::from_reader::<_, Event>(std::io::stdin().lock().take(64 * 1024 * 1024)) else { return Ok(()) };
    let Some(child) = event.agent_id else {
        if let Some(id) = event.tool_response.and_then(|response| response.background) {
            // The list is an extra: a hook that fails would show in the bot's terminal.
            if let Ok((journal, key)) = super::session()
                && let Ok(db) = history::connection(&journal)
            {
                let input = &event.tool_input;
                let _ = crate::background_commands::claude_started(
                    &db, &key, &id, &input.command, input.description.as_deref(), history::now(),
                );
            }
        }
        return Ok(());
    };
    let output = match event.tool_response {
        Some(response) => [response.stdout, response.stderr].into_iter().flatten()
            .filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n"),
        None => event.error.unwrap_or_default(),
    };
    if let Some(terminal) = ChildCommandOutput::new(&event.tool_input.command, &output) {
        let (journal, key) = super::session()?;
        update(&journal, &key, &event.session_id, &child, Seen::Known, |record| record.terminal = Some(terminal))?;
    }
    Ok(())
}

/// Whether a saved thread row is shown. Before only Agent-tool sub-agents were recorded, a side agent's stop saved
/// a row with no task that ended as it began; such a row is no sub-agent of the bot.
pub(crate) fn listed(row: &Value) -> bool {
    !(row["runtime"] == "claude" && row["task"] == "" && row["state"] != "working"
        && row["created_ms"].is_i64() && row["created_ms"] == row["completed_ms"])
}

pub(crate) fn step(
    journal: &Path,
    key: &str,
    session: &str,
    child: &str,
    call: &str,
    label: String,
    state: &str,
) {
    if !identifier(call) {
        return;
    }
    let _ = update(journal, key, session, child, Seen::Known, |r| {
        if state == "Running" {
            r.take_back_inferred_end();
        }
        if let Some(step) = r.steps.iter_mut().find(|s| s.call == call) {
            if state != "Running" && step.state == "Running" {
                step.state = state.into();
                step.completed_ms = Some(history::now());
            }
        } else {
            if r.steps.len() >= 64 {
                r.steps.remove(0);
            }
            r.steps.push(Step {
                call: call.into(),
                started_ms: (state == "Running").then(history::now),
                completed_ms: (state != "Running").then(history::now),
                text: label.chars().take(256).collect(),
                state: state.into(),
            });
        }
    });
}

/// The sub-agents of a launch that count as working, as they are saved.
fn working(db: &Connection, key: &str) -> rusqlite::Result<Vec<(String, Record)>> {
    let saved = db
        .prepare_cached(
            "SELECT c.thread, c.record FROM claude_children c JOIN journal p ON p.id=c.launch
             WHERE p.launch_key=?1 AND json_extract(c.summary,'$.state')='working'",
        )?
        .query_map([key], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(saved
        .into_iter()
        .filter_map(|(child, raw)| Some((child, serde_json::from_str::<Record>(&raw).ok()?)))
        .collect())
}

/// The settings folders of Claude Code here: this one's own, and one for each account added to the workspace.
fn homes(db: &Connection) -> Vec<PathBuf> {
    let accounts = || -> rusqlite::Result<Vec<String>> {
        db.prepare("SELECT cred_dir FROM ai_accounts WHERE program='claude'")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect()
    };
    let mut homes = vec![super::claude_config_dir()];
    homes.extend(accounts().unwrap_or_default().into_iter().map(PathBuf::from));
    homes
}

/// Claude's transcript of a sub-agent. Rows saved before the parent's path was kept are looked for in every project.
fn transcript_file(row: &Record, child: &str, homes: &[PathBuf]) -> Option<PathBuf> {
    let name = format!("agent-{child}.jsonl");
    let within = |project: &Path| -> Option<PathBuf> {
        let path = project.join(&row.session).join("subagents").join(&name);
        path.is_file().then_some(path)
    };
    if let Some(project) = row.parent_transcript.as_deref().and_then(|path| Path::new(path).parent())
        && let Some(found) = within(project)
    {
        return Some(found);
    }
    for home in homes {
        let Ok(projects) = std::fs::read_dir(home.join("projects")) else { continue };
        for project in projects.flatten() {
            if let Some(found) = within(&project.path()) {
                return Some(found);
            }
        }
    }
    None
}

fn written_ms(path: &Path) -> Option<i64> {
    let written = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = written.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

fn tail(path: &Path) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL)))?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    // The first line can be cut. It is no JSON then and says nothing.
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// How the run in a transcript ended: with an answer, with a report it handed back by its tool for that, or because
/// somebody stopped it. `None` while a message or a tool result is the last thing in it that still asks for more.
fn ending(transcript: &str) -> Option<Ending> {
    let mut end = None;
    let mut report: Option<(String, Option<String>)> = None;
    for line in transcript.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else { continue };
        let by_agent = match entry["type"].as_str() {
            Some("assistant") => true,
            Some("user") => false,
            // Hook receipts and the like can follow the last message.
            _ => continue,
        };
        let Some(at) = entry["timestamp"]
            .as_str()
            .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
            .map(|stamp| stamp.timestamp_millis())
        else {
            continue;
        };
        let message = &entry["message"];
        let blocks: &[Value] = message["content"].as_array().map(Vec::as_slice).unwrap_or_default();
        end = None;
        if by_agent {
            if blocks.iter().any(|block| block["type"] == "tool_use") {
                report = None;
                if let Some(call) = blocks
                    .iter()
                    .find(|block| block["type"] == "tool_use" && block["name"] == "SubagentHandback")
                    && let Some(id) = call["id"].as_str()
                {
                    report = Some((id.to_owned(), text(&call["input"]["message"], 24_000)));
                }
            } else if matches!(message["stop_reason"].as_str(), Some("end_turn" | "stop_sequence" | "refusal")) {
                let said: Vec<&str> = blocks.iter().filter_map(|block| block["text"].as_str()).collect();
                let reply = text(&Value::from(said.join("\n\n")), 24_000);
                end = Some(Ending { at, reply, stopped: false });
            }
            continue;
        }
        let interrupted = |said: Option<&str>| said.is_some_and(|said| said.starts_with("[Request interrupted"));
        if interrupted(message["content"].as_str()) || blocks.iter().any(|block| interrupted(block["text"].as_str())) {
            end = Some(Ending { at, reply: None, stopped: true });
        } else if let Some((id, reply)) = &report
            && blocks.iter().any(|block| {
                block["type"] == "tool_result"
                    && block["tool_use_id"].as_str() == Some(id.as_str())
                    && block["is_error"].as_bool() != Some(true)
            })
        {
            end = Some(Ending { at, reply: reply.clone(), stopped: false });
        }
    }
    end
}

/// How the run a row stands for ended, by Claude's transcript of it.
fn read_ending(row: &Record, file: Option<&Path>) -> Option<Ending> {
    // A sub-agent that was resumed has the answer of its earlier run in the same file.
    ending(&tail(file?).ok()?).filter(|end| end.at >= row.created)
}

/// The session a sub-agent runs in.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Owner {
    /// Its terminal has ended, and everything that ran in it.
    Gone,
    /// It stands at a question. What it started can be silent for as long as the person takes.
    Waits,
    Runs,
}

/// How a run ended that still counts as working. `None`: it goes on, as far as anybody can tell.
fn found_ending(row: &Record, file: Option<&Path>, owner: Owner, now: i64) -> Option<Ending> {
    let last_sign = row.last_seen().max(file.and_then(written_ms).unwrap_or(0));
    let silent = now.saturating_sub(last_sign);
    if owner != Owner::Gone && silent < SETTLE_MS {
        return None;
    }
    if let Some(end) = read_ending(row, file) {
        return Some(end);
    }
    let over = match owner {
        Owner::Gone => true,
        Owner::Waits => false,
        Owner::Runs => silent >= SILENT_MS,
    };
    over.then_some(Ending { at: last_sign, reply: None, stopped: true })
}

/// Ends the rows of one launch whose sub-agents run no more.
fn close_ended(db: &Connection, journal: &Path, key: &str, owner: Owner, now: i64) -> rusqlite::Result<()> {
    let rows = working(db, key)?;
    if rows.is_empty() {
        return Ok(());
    }
    let homes = homes(db);
    for (child, row) in rows {
        let file = transcript_file(&row, &child, &homes);
        let Some(end) = found_ending(&row, file.as_deref(), owner, now) else { continue };
        let read = (row.run_generation, row.last_seen());
        update(journal, key, &row.session, &child, Seen::Known, |saved| {
            // It can have been resumed or have called a tool since it was read.
            if (saved.run_generation, saved.last_seen()) == read {
                saved.infer_end(end);
            }
        })?;
    }
    Ok(())
}

/// At the parent's Stop. `tasks` is its `background_tasks`: everything Claude still runs for the session. A call that
/// did not go to the background has returned by now, so a sub-agent that is not named there has ended. A Claude Code
/// that sends no list says nothing about them. `at`: when the hook began.
pub(super) fn parent_stopped(
    db: &Connection,
    journal: &Path,
    key: &str,
    session: &str,
    tasks: Option<&Value>,
    at: i64,
) -> rusqlite::Result<()> {
    let Some(tasks) = tasks.and_then(Value::as_array) else {
        return Ok(());
    };
    let running: Vec<&Value> = tasks
        .iter()
        .filter(|task| !matches!(task["status"].as_str(), Some("completed" | "failed" | "killed" | "stopped")))
        .collect();
    // Something that runs can have sub-agents of its own, which are not in the list.
    let can_own_more = running
        .iter()
        .any(|task| !matches!(task["type"].as_str(), Some("shell" | "monitor" | "MCP task")));
    let rows = working(db, key)?;
    if rows.is_empty() {
        return Ok(());
    }
    let homes = homes(db);
    for (child, row) in rows {
        let named = running.iter().any(|task| task["id"].as_str() == Some(child.as_str()));
        let would_be_named = row.background && row.parent_agent.is_none();
        if row.session != session || row.created > at || named || (can_own_more && !would_be_named) {
            continue;
        }
        let file = transcript_file(&row, &child, &homes);
        let end = read_ending(&row, file.as_deref())
            .unwrap_or_else(|| Ending { at: row.last_seen(), reply: None, stopped: false });
        update(journal, key, session, &child, Seen::Known, |saved| {
            if saved.created <= at {
                saved.infer_end(end);
            }
        })?;
    }
    Ok(())
}

fn close_ended_of_live(journal: &Path, key: &str, waits: bool) -> rusqlite::Result<()> {
    let db = history::connection(journal)?;
    let owner = if waits { Owner::Waits } else { Owner::Runs };
    close_ended(&db, journal, key, owner, history::now())
}

/// Before the sub-agents of a live session are shown. `waits`: the session stands at a question, or may do so.
pub(crate) async fn refresh_live(journal: &Path, key: &str, waits: bool) {
    let (journal, key) = (journal.to_owned(), key.to_owned());
    let _ = tokio::task::spawn_blocking(move || {
        let _ = close_ended_of_live(&journal, &key, waits);
    })
    .await;
}

/// Ends a row of another program. Its last sign of life is not saved, so it ends now.
fn end_other(db: &Connection, runtime: &str, launch: i64, thread: &str, at: i64) -> rusqlite::Result<usize> {
    let table = match runtime {
        "codex" => "codex_children",
        "opencode" => "opencode_children",
        "gemini" => "gemini_children",
        _ => return Ok(0),
    };
    db.execute(
        &format!(
            "UPDATE {table} SET revision=revision+1, summary=json_remove(
                 json_set(summary,'$.state','stopped','$.completed_ms',?1),'$.active_turn','$.sidebar_summary')
             WHERE launch=?2 AND thread=?3 AND json_extract(summary,'$.state')='working'"
        ),
        params![at, launch, thread],
    )
}

struct Row {
    runtime: String,
    launch: i64,
    thread: String,
    key: Option<String>,
    core: String,
    created: i64,
}

/// Ends every saved sub-agent that counts as working and runs no more. `agents` is what Core listed at `at`.
fn end_lost(history: &History, core: &str, agents: &[Terminal], at: i64) -> rusqlite::Result<()> {
    let db = history.reader()?;
    let rows = db
        .prepare_cached(
            "SELECT c.runtime, c.launch, c.thread, p.launch_key, p.core_id,
                    coalesce(json_extract(c.summary,'$.created_ms'),0)
             FROM native_children c JOIN journal p ON p.id=c.launch
             WHERE json_extract(c.summary,'$.state')='working'",
        )?
        .query_map([], |r| {
            Ok(Row {
                runtime: r.get(0)?,
                launch: r.get(1)?,
                thread: r.get(2)?,
                key: r.get(3)?,
                core: r.get(4)?,
                created: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut owners: HashMap<&str, Owner> = HashMap::new();
    // Codex, OpenCode and Gemini keep no time of a last step. Their parent goes on when one of them ends, so one that
    // has rested all this time waits for nothing.
    let mut rested: HashSet<&str> = HashSet::new();
    for agent in agents {
        let Some(key) = agent.launch_key() else { continue };
        let status = agent.status.as_ref().map(|status| status.state.as_str());
        if agent.state != "live" {
            // Core can list an ended terminal beside the live one of the same launch.
            owners.entry(key).or_insert(Owner::Gone);
            continue;
        }
        owners.insert(key, if status == Some("blocked") { Owner::Waits } else { Owner::Runs });
        if matches!(status, Some("idle" | "done"))
            && agent.status_ms.is_some_and(|since| since > 0 && since <= at.saturating_sub(SILENT_MS))
        {
            rested.insert(key);
        }
    }
    let mut looked: HashSet<&str> = HashSet::new();
    for row in &rows {
        let Some(key) = row.key.as_deref() else { continue };
        let owner = match owners.get(key) {
            _ if row.core != core => Owner::Gone,
            Some(owner) => *owner,
            None if row.created <= at.saturating_sub(UNLISTED_GRACE_MS) => Owner::Gone,
            None => continue,
        };
        if row.runtime == "claude" {
            if looked.insert(key) {
                close_ended(&db, history.file(), key, owner, at)?;
            }
        } else if owner == Owner::Gone || (rested.contains(key) && row.created <= at.saturating_sub(SILENT_MS)) {
            end_other(&history::connection(history.file())?, &row.runtime, row.launch, &row.thread, at)?;
        }
    }
    Ok(())
}

/// Keeps the rows right while no app asks for them (`desk::watch_at`): what a bot has at work also holds back its next
/// session and the notes about its Todos. Rows that were left "working" by an older version end here too.
pub(crate) async fn reconcile(history: &History, core: &str, agents: &[Terminal], at: i64) {
    let (history, core, agents) = (history.clone(), core.to_owned(), agents.to_vec());
    let done = tokio::task::spawn_blocking(move || end_lost(&history, &core, &agents, at)).await;
    if let Ok(Err(error)) = done {
        eprintln!("Could not end sub-agents that run no more: {error:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_session_keeps_its_transcript_and_can_run_again() {
        let mut row = Record { task: "Review".into(), steps: vec![Step {
            call: "read".into(), started_ms: Some(1), completed_ms: None, text: "Read notes".into(), state: "Running".into(),
        }], ..Record::default() };
        row.stop_controls = true;
        row.start(Some("again".into()));
        let first_run = row.summary("child")["active_turn"].clone();
        row.stop("stop-one");
        let ended = row.ended;
        row.stop("stop-one");
        assert_eq!(row.ended, ended);
        assert_eq!(row.summary("child")["state"], "stopped");
        row.start(Some("again".into()));
        row.stop("stop-one");
        assert_eq!(row.summary("child")["state"], "working");
        assert_ne!(row.summary("child")["active_turn"], first_run);
        assert_eq!(row.transcript(), "Task Review\n\nStopped · Read notes\n\nStopped");
    }

    #[test]
    fn resume_receipt_can_precede_start_or_follow_a_fast_stop() {
        for early in [true, false] {
            let assignment = || Assignment { prompt_id: Some("resume".into()), task: "Next task".into() };
            let mut row = Record { task: "First task".into(), reply: "First answer".into(), ended: Some(10),
                                   ..Record::default() };
            if early {
                row.resume_assignment(assignment(), Some("call".into()));
                assert_eq!(row.task, "First task");
            }
            row.start(Some("resume".into()));
            assert!(row.ended.is_none() && row.reply.is_empty());
            row.ended = Some(20);
            row.reply = "Next answer".into();
            row.resume_assignment(assignment(), Some("call".into()));
            assert_eq!(row.task, "Next task");
            assert!(row.pending_assignment.is_none());
            assert_eq!(row.transcript(), "Task First task\n\nClaude First answer\n\nTask Next task\n\nClaude Next answer");
        }
    }

    fn journal_with_launch(tmp: &tempfile::TempDir) -> std::path::PathBuf {
        let path = tmp.path().join("journal");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE journal(id INTEGER PRIMARY KEY, launch_key TEXT UNIQUE);
                          INSERT INTO journal VALUES(1,'owner');").unwrap();
        db.execute_batch(include_str!("../migrate-codex-children.sql")).unwrap();
        db.execute_batch(include_str!("../migrate-claude-children.sql")).unwrap();
        path
    }

    /// A bot's turn as Claude Code reports it: the person's messages, Claude Code's own side agents (a suggested
    /// next message for the person, with no SubagentStart and no Agent tool call) and one real Agent-tool sub-agent.
    #[test]
    fn only_agent_tool_sub_agents_become_threads() {
        let tmp = tempfile::tempdir().unwrap();
        let path = journal_with_launch(&tmp);
        let event = |v: Value| apply(&path, "owner", &v).unwrap();
        event(json!({"session_id":"session","hook_event_name":"UserPromptSubmit","prompt":"hand it to Jarvis"}));
        event(json!({"session_id":"session","hook_event_name":"SubagentStart","agent_id":"real","agent_type":"general-purpose"}));
        step(&path, "owner", "session", "real", "call-1", "Read notes.md".into(), "Running");
        // Claude Code's side agent: stops without a start, its last message is what it suggests the person types.
        event(json!({"session_id":"session","hook_event_name":"SubagentStop","agent_id":"aside","last_assistant_message":"hand it to Jarvis"}));
        step(&path, "owner", "session", "aside", "call-2", "Read notes.md".into(), "Done");
        std::thread::sleep(std::time::Duration::from_millis(5));
        event(json!({"session_id":"session","hook_event_name":"SubagentStop","agent_id":"real","agent_type":"general-purpose",
                     "last_assistant_message":"Found three notes."}));
        event(json!({"session_id":"session","hook_event_name":"PostToolUse","tool_name":"Agent","tool_use_id":"toolu_1",
                     "tool_input":{"description":"Find notes","prompt":"Find the release notes"},
                     "tool_response":{"agentId":"real","status":"completed"}}));
        event(json!({"session_id":"session","hook_event_name":"UserPromptSubmit","prompt":"ok"}));
        let db = rusqlite::Connection::open(&path).unwrap();
        let rows: Vec<Value> = db.prepare("SELECT summary FROM native_children WHERE runtime='claude'").unwrap()
            .query_map([], |r| r.get::<_, String>(0)).unwrap()
            .map(|s| serde_json::from_str(&s.unwrap()).unwrap()).collect();
        assert_eq!(rows.len(), 1, "only the Agent-tool sub-agent is a thread: {rows:?}");
        let real = &rows[0];
        assert_eq!((real["id"].as_str(), real["name"].as_str(), real["state"].as_str()),
                   (Some("real"), Some("Find notes"), Some("answered")));
        assert_eq!((real["task"].as_str(), real["reply"].as_str()), (Some("Find the release notes"), Some("Found three notes.")));
        let (created, completed) = (real["created_ms"].as_i64().unwrap(), real["completed_ms"].as_i64().unwrap());
        assert!(completed > created, "its duration runs from SubagentStart to SubagentStop: {created}..{completed}");
    }

    /// A foreground Agent call whose SubagentStart was lost: its stop adds nothing, so the completed receipt
    /// closes the row it creates instead of leaving it working for ever.
    #[test]
    fn a_completed_agent_receipt_closes_a_sub_agent_whose_start_was_lost() {
        let tmp = tempfile::tempdir().unwrap();
        let path = journal_with_launch(&tmp);
        let event = |v: Value| apply(&path, "owner", &v).unwrap();
        event(json!({"session_id":"session","hook_event_name":"SubagentStop","agent_id":"lost","last_assistant_message":"Done."}));
        event(json!({"session_id":"session","hook_event_name":"PostToolUse","tool_name":"Agent","tool_use_id":"toolu_2",
                     "tool_input":{"description":"Check links","prompt":"Check the links"},
                     "tool_response":{"agentId":"lost","status":"completed"}}));
        event(json!({"session_id":"session","hook_event_name":"PostToolUse","tool_name":"Agent","tool_use_id":"toolu_3",
                     "tool_input":{"description":"Watch CI","prompt":"Watch CI","run_in_background":true},
                     "tool_response":{"agentId":"background","status":"async_launched"}}));
        let db = rusqlite::Connection::open(&path).unwrap();
        let state = |id: &str| db.query_row("SELECT json_extract(summary,'$.state') FROM claude_children WHERE thread=?1",
                                            [id], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(state("lost"), "finished");
        assert_eq!(state("background"), "working");
    }

    const HOUR: i64 = 60 * 60 * 1000;

    /// One line of a transcript, as Claude Code writes it.
    fn line(kind: &str, at: i64, message: Value) -> String {
        let stamp = chrono::DateTime::from_timestamp_millis(at).unwrap().to_rfc3339();
        json!({"type":kind,"timestamp":stamp,"message":message}).to_string()
    }

    fn asks(at: i64, id: &str, tool: &str, input: Value) -> String {
        line("assistant", at, json!({"stop_reason":"tool_use","content":[{"type":"tool_use","id":id,"name":tool,"input":input}]}))
    }

    fn returns(at: i64, id: &str) -> String {
        line("user", at, json!({"content":[{"type":"tool_result","tool_use_id":id,"content":"ok"}]}))
    }

    fn says(at: i64, text: &str) -> String {
        line("assistant", at, json!({"stop_reason":"end_turn","content":[{"type":"text","text":text}]}))
    }

    /// Claude's folder for a project, with the transcript of one sub-agent that was last written to at `written`.
    fn transcript(tmp: &tempfile::TempDir, child: &str, lines: &[String], written: i64) -> String {
        let project = tmp.path().join("project");
        let folder = project.join("session").join("subagents");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("agent-{child}.jsonl"));
        std::fs::write(&path, lines.join("\n")).unwrap();
        let written = std::time::UNIX_EPOCH + Duration::from_millis(u64::try_from(written).unwrap());
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(written).unwrap();
        project.join("session.jsonl").to_str().unwrap().to_owned()
    }

    /// A sub-agent of the launch `key` that started at `created` and whose stop was never saved.
    fn left_working(path: &Path, key: &str, child: &str, created: i64, parent_transcript: String) {
        update(path, key, "session", child, Seen::Starts, |row| {
            row.role = "general-purpose".into();
            row.task = "Look around".into();
            row.created = created;
            row.prompt_id = Some("prompt".into());
            row.stop_controls = true;
            row.parent_transcript = Some(parent_transcript);
        })
        .unwrap();
        assert_eq!(saved(path, child)["state"], "working");
    }

    fn saved(path: &Path, child: &str) -> Value {
        let db = Connection::open(path).unwrap();
        let summary: String = db
            .query_row("SELECT summary FROM native_children WHERE thread=?1", [child], |r| r.get(0))
            .unwrap();
        serde_json::from_str(&summary).unwrap()
    }

    fn close(path: &Path, owner: Owner, now: i64) {
        close_ended(&Connection::open(path).unwrap(), path, "owner", owner, now).unwrap();
    }

    fn stop(path: &Path, tasks: Option<Value>) {
        let db = Connection::open(path).unwrap();
        parent_stopped(&db, path, "owner", "session", tasks.as_ref(), history::now()).unwrap();
    }

    #[test]
    fn a_transcript_says_how_a_run_ended() {
        let report = || asks(2_000, "t2", "SubagentHandback", json!({"message":"Three notes."}));
        let attachment = json!({"type":"attachment","timestamp":"2026-12-25T16:10:45.302Z"}).to_string();
        let end = |lines: &[String]| ending(&lines.join("\n"));
        let answered = |at, reply: &str| Some(Ending { at, reply: Some(reply.into()), stopped: false });

        assert_eq!(end(&[asks(1_000, "t1", "Bash", json!({})), returns(2_000, "t1")]), None, "the next message is due");
        assert_eq!(end(&[returns(1_000, "t1"), says(3_000, "Done."), attachment.clone()]), answered(3_000, "Done."));
        assert_eq!(end(&[says(3_000, "Done."), line("user", 4_000, json!({"content":"One more thing"}))]), None, "resumed");
        assert_eq!(end(&[report()]), None, "the report is not delivered yet");
        assert_eq!(end(&[report(), returns(4_000, "t2"), attachment]), answered(4_000, "Three notes."));
        let refused = line("user", 4_000, json!({"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true}]}));
        assert_eq!(end(&[report(), refused]), None);
        let interrupted = line("user", 5_000, json!({"content":[{"type":"text","text":"[Request interrupted by user]"}]}));
        assert_eq!(end(&[returns(4_000, "t1"), interrupted]), Some(Ending { at: 5_000, reply: None, stopped: true }));
        assert_eq!(end(&["cut\"}".into(), says(3_000, "Done.")]), answered(3_000, "Done."));
        assert_eq!(ending(""), None);
    }

    /// #todo-7091: SubagentStop came while the database was locked. The transcript had the end all along.
    #[test]
    fn a_lost_stop_is_found_in_the_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let path = journal_with_launch(&tmp);
        let (created, ended) = (1_000_000, 1_700_000);
        let lines = [asks(ended - 5_000, "t2", "SubagentHandback", json!({"message":"Three notes."})), returns(ended, "t2")];
        let parent = transcript(&tmp, "child", &lines, ended);
        left_working(&path, "owner", "child", created, parent);
        close(&path, Owner::Runs, ended + 1_000);
        assert_eq!(saved(&path, "child")["state"], "working", "its hook can still be saving the stop");

        // 70 hours later, as in the report. Its own time is kept, and it cannot be stopped any more.
        close(&path, Owner::Runs, ended + 70 * HOUR);
        let row = saved(&path, "child");
        assert_eq!((row["state"].as_str(), row["reply"].as_str()), (Some("answered"), Some("Three notes.")));
        assert_eq!((row["completed_ms"].as_i64(), &row["active_turn"]), (Some(ended), &Value::Null));
        assert!(listed(&row));
    }

    #[test]
    fn a_resumed_run_is_not_ended_by_its_earlier_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let path = journal_with_launch(&tmp);
        let parent = transcript(&tmp, "child", &[says(500_000, "First answer.")], 500_000);
        left_working(&path, "owner", "child", 1_000_000, parent);
        close(&path, Owner::Runs, 1_000_000 + SETTLE_MS);
        assert_eq!(saved(&path, "child")["state"], "working");
    }

    #[test]
    fn a_silent_sub_agent_ends_unless_its_session_waits_for_a_person() {
        let tmp = tempfile::tempdir().unwrap();
        let path = journal_with_launch(&tmp);
        let last = 2_000_000;
        let parent = transcript(&tmp, "child", &[asks(last, "t1", "Bash", json!({}))], last);
        left_working(&path, "owner", "child", 1_000_000, parent);
        close(&path, Owner::Runs, last + SILENT_MS - 1);
        close(&path, Owner::Waits, last + 70 * HOUR);
        assert_eq!(saved(&path, "child")["state"], "working");
        close(&path, Owner::Runs, last + SILENT_MS);
        let row = saved(&path, "child");
        assert_eq!((row["state"].as_str(), row["completed_ms"].as_i64()), (Some("stopped"), Some(last)));

        // It ran after all: its next tool call says so, and its own stop still counts.
        step(&path, "owner", "session", "child", "call-9", "Read notes.md".into(), "Running");
        assert_eq!(saved(&path, "child")["state"], "working");
        let stop = json!({"session_id":"session","hook_event_name":"SubagentStop","agent_id":"child","last_assistant_message":"Done."});
        apply(&path, "owner", &stop).unwrap();
        step(&path, "owner", "session", "child", "call-10", "Read notes.md".into(), "Running");
        assert_eq!(saved(&path, "child")["state"], "answered", "a stop that Claude reported is final");
    }

    #[test]
    fn a_parents_stop_ends_the_sub_agents_it_no_longer_names() {
        let tmp = tempfile::tempdir().unwrap();
        let path = journal_with_launch(&tmp);
        let created = history::now() - 10_000;
        let nowhere = || tmp.path().join("none/session.jsonl").to_str().unwrap().to_owned();
        for child in ["foreground", "background", "running"] {
            left_working(&path, "owner", child, created, nowhere());
        }
        for child in ["background", "running"] {
            apply(&path, "owner", &json!({"session_id":"session","hook_event_name":"PostToolUse","tool_name":"Agent",
                "tool_input":{"prompt":"Look around"},"tool_response":{"agentId":child,"status":"async_launched"}})).unwrap();
        }
        let state = |child: &str| saved(&path, child)["state"].as_str().unwrap().to_owned();
        let shell = json!({"id":"b1","type":"shell","status":"running","command":"npm run dev"});

        stop(&path, None);
        assert_eq!(state("background"), "working", "an older Claude Code sends no list");
        // One still runs. It can have started "foreground" itself, so only what the parent launched is settled.
        stop(&path, Some(json!([shell, {"id":"running","type":"subagent","status":"running"}])));
        assert_eq!([state("foreground"), state("background"), state("running")], ["working", "finished", "working"]);
        stop(&path, Some(json!([shell, {"id":"running","type":"subagent","status":"completed"}])));
        assert_eq!([state("foreground"), state("running")], ["finished", "finished"]);
        let row = saved(&path, "background");
        assert!(row["completed_ms"].as_i64().unwrap() > row["created_ms"].as_i64().unwrap() && listed(&row));
    }

    fn terminal(key: &str, state: &str, status: &str, status_ms: i64) -> Terminal {
        serde_json::from_value(json!({
            "address":"t1","name":"oskar-oskar","state":state,"status":{"state":status},"status_ms":status_ms,
            "template":"fixture","created_ms":42,"exit_code":null,"reason":null,"first_message":null,
            "labels":{"swarmhub.workspace":"agent","swarmhub.launch":key}
        }))
        .unwrap()
    }

    /// What the server does by itself with the rows an older version left behind.
    #[test]
    fn a_sub_agent_ends_with_its_session() {
        let (scratch, history) = crate::bots::testing::journal(&["Oskar"]);
        let key = crate::bots::testing::session(&history, "Oskar", "t1");
        let path = history.file();
        let nowhere = || scratch.path().join("none/session.jsonl").to_str().unwrap().to_owned();
        let created = 1_000_000;
        let now = created + HOUR;
        let state = |child: &str| saved(path, child)["state"].as_str().unwrap().to_owned();
        let other = |table: &str, child: &str| {
            let summary = json!({"id":child,"state":"working","created_ms":created,"completed_ms":null,"active_turn":"turn"});
            history.db().unwrap().execute(
                &format!("INSERT INTO {table}(launch,thread,summary,transcript) SELECT id,?2,?3,'' FROM journal WHERE launch_key=?1"),
                params![key, child, summary.to_string()],
            ).unwrap();
        };

        left_working(path, &key, "claude-1", created, nowhere());
        for (table, child) in [("codex_children", "codex-1"), ("opencode_children", "opencode-1"), ("gemini_children", "gemini-1")] {
            other(table, child);
        }
        let all = ["claude-1", "codex-1", "opencode-1", "gemini-1"];
        // The session runs, or is too new to be on the list, or an ended terminal stands beside its live one.
        end_lost(&history, "core", &[terminal(&key, "live", "working", now)], now).unwrap();
        end_lost(&history, "core", &[], created + 1_000).unwrap();
        end_lost(&history, "core", &[terminal(&key, "live", "idle", now), terminal(&key, "exited", "idle", now)], now).unwrap();
        for child in all {
            assert_eq!(state(child), "working", "{child}");
        }
        end_lost(&history, "core", &[terminal(&key, "exited", "idle", now)], now).unwrap();
        for child in all {
            let row = saved(path, child);
            assert_eq!(row["state"], "stopped", "{child}");
            assert!(row["completed_ms"].as_i64().unwrap() > created && row["active_turn"].is_null(), "{child}");
        }

        // A session that is on no list, one of another Core, and one that has rested for hours.
        left_working(path, &key, "claude-2", created, nowhere());
        end_lost(&history, "core", &[], now).unwrap();
        left_working(path, &key, "claude-3", created, nowhere());
        end_lost(&history, "another core", &[terminal(&key, "live", "working", now)], now).unwrap();
        other("opencode_children", "opencode-2");
        let late = created + 70 * HOUR;
        end_lost(&history, "core", &[terminal(&key, "live", "done", late - HOUR)], late).unwrap();
        assert_eq!([state("claude-2"), state("claude-3"), state("opencode-2")], ["stopped", "stopped", "working"]);
        end_lost(&history, "core", &[terminal(&key, "live", "done", late - SILENT_MS)], late).unwrap();
        assert_eq!(state("opencode-2"), "stopped");
    }

    #[test]
    fn rows_saved_for_side_agents_before_the_fix_are_not_listed() {
        let side = json!({"runtime":"claude","name":"Claude agent","task":"","reply":"ok","state":"answered",
                          "created_ms":1796368686508_i64,"completed_ms":1796368686508_i64});
        assert!(!listed(&side));
        let real = json!({"runtime":"claude","name":"Find notes","task":"Find the release notes","reply":"Done","state":"answered",
                          "created_ms":1000,"completed_ms":6000});
        assert!(listed(&real));
        let working = json!({"runtime":"claude","name":"Explore","task":"","reply":"","state":"working","created_ms":1000,"completed_ms":null});
        assert!(listed(&working));
        assert!(listed(&json!({"runtime":"codex","task":"","created_ms":5,"completed_ms":5})));
    }

    #[test]
    fn each_launch_keeps_its_own_child_and_late_receipts_preserve_the_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("journal");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE journal(id INTEGER PRIMARY KEY, launch_key TEXT UNIQUE);
                          INSERT INTO journal VALUES(1,'owner'),(2,'other');",
        )
        .unwrap();
        db.execute_batch(include_str!("../migrate-codex-children.sql"))
            .unwrap();
        db.execute_batch(include_str!("../migrate-claude-children.sql"))
            .unwrap();
        update(&path, "owner", "session", "child", Seen::Starts, |r| {
            r.reply = "original".into();
            r.ended = Some(5);
        })
        .unwrap();
        for _ in 0..2 {
            update(&path, "owner", "session", "child", Seen::Starts, |r| {
                r.task = "Late assignment".into()
            })
            .unwrap();
        }
        update(&path, "owner", "different-session", "child", Seen::Starts, |r| {
            r.reply = "wrong".into()
        })
        .unwrap();
        update(&path, "other", "session", "child", Seen::Starts, |r| {
            r.task = "Other task".into()
        })
        .unwrap();
        let saved: (String, String, i64) = db.query_row(
            "SELECT json_extract(summary,'$.state'),transcript,revision FROM native_children WHERE runtime='claude' AND launch=1",
            [],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
        assert_eq!(
            saved,
            (
                "answered".into(),
                "Task Late assignment\n\nClaude original".into(),
                2
            )
        );
        assert_eq!(
            db.query_row(
                "SELECT transcript FROM native_children WHERE launch=2",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "Task Other task"
        );
    }
}
