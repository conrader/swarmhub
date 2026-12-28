//! Which tools a running agent has started and finished, for the reply that is still being written.
//!
//! Claude Code and Codex both run `swarmhub-herdr tool-activity` from their PreToolUse and PostToolUse hooks and
//! describe the call on standard input (`tool_name`, `tool_input`, `tool_use_id`); Gemini CLI's hook
//! (`gemini_agent`) reports its BeforeTool and AfterTool the same way. The hook sends one line to the
//! workspace's live socket; the workspace keeps the newest calls of each launch in memory only. A Claude
//! prompt sent by the helper stop control also uses PreToolUse to restrict its tools to the selected helper run,
//! and a deletion that does not name its target literally is sent back there (`deletions`).

mod deletions;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

/// A tool result can be a whole file. It is skipped while parsing, never held.
const HOOK_LIMIT: u64 = 64 * 1024 * 1024;
const HOOK_WAIT: Duration = Duration::from_millis(200);
const DETAIL_CHARS: usize = 200;
const NAME_LIMIT: usize = 64;
const CALL_LIMIT: usize = 128;
const CALLS: usize = 32;
const COMMAND_LIMIT: usize = 16 * 1024;
const SESSIONS: usize = 256;
const KEEP: Duration = Duration::from_secs(30 * 60);

/// What Claude reads in place of a deletion that names its target by a variable, a command or a pattern. The
/// helper brief and the bot notes quote its first words: this refusal may be answered with one rewrite.
pub(crate) const LITERAL_PATH: &str =
    "Not run. Resolve the path, check it, then send one plain rm with the same target as a literal path.";

#[derive(Deserialize)]
struct AntigravityToolCall {
    id: Option<String>,
    name: Option<String>,
    args: Option<Value>,
}

#[derive(Deserialize)]
struct Hook {
    prompt_id: Option<String>,
    agent_id: Option<String>,
    #[serde(alias = "conversationId")]
    session_id: Option<String>,
    #[serde(alias = "hookEventName")]
    hook_event_name: String,
    tool_name: Option<String>,
    tool_input: Option<Value>,
    tool_use_id: Option<String>,
    #[serde(rename = "toolCall")]
    tool_call: Option<AntigravityToolCall>,
    error: Option<Value>,
    #[serde(default)]
    tool_response: MadeTask,
}

/// The id of a task that `TaskCreate` made. Any other tool result is skipped while parsing, never held.
#[derive(Default)]
struct MadeTask(Option<String>);

impl<'de> Deserialize<'de> for MadeTask {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Id {
            Text(String),
            Number(u64),
            Other(serde::de::IgnoredAny),
        }
        struct Look(bool);
        impl<'de> serde::de::Visitor<'de> for Look {
            type Value = Option<String>;
            fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("a tool result")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut found = None;
                while let Some(name) = map.next_key::<String>()? {
                    if self.0 && name == "task" {
                        found = map.next_value_seed(Look(false))?;
                    } else if !self.0 && name == "id" {
                        found = match map.next_value::<Id>()? {
                            Id::Text(id) => Some(id),
                            Id::Number(id) => Some(id.to_string()),
                            Id::Other(_) => None,
                        };
                    } else {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(found)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(None)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> { Ok(None) }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok(None) }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok(None) }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok(None) }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok(None) }
            fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(None) }
            fn visit_none<E>(self) -> Result<Self::Value, E> { Ok(None) }
        }
        impl<'de> serde::de::DeserializeSeed<'de> for Look {
            type Value = Option<String>;
            fn deserialize<D: serde::Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
                input.deserialize_any(self)
            }
        }
        input.deserialize_any(Look(true)).map(Self)
    }
}

fn hook_failed(error: Option<&Value>) -> bool {
    error.is_some_and(|value| match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.trim().is_empty(),
        _ => true,
    })
}

fn resolve_hook(hook: &Hook) -> Option<(Phase, String, Option<&Value>, Option<String>)> {
    let phase = match hook.hook_event_name.as_str() {
        "PreToolUse" => Phase::Started,
        "PostToolUse" if hook_failed(hook.error.as_ref()) => Phase::Failed,
        "PostToolUse" => Phase::Finished,
        "PostToolUseFailure" => Phase::Failed,
        _ => return None,
    };
    let tool = hook
        .tool_name
        .as_deref()
        .or_else(|| hook.tool_call.as_ref().and_then(|call| call.name.as_deref()))
        .filter(|tool| !tool.is_empty())?
        .to_owned();
    let input = hook
        .tool_input
        .as_ref()
        .or_else(|| hook.tool_call.as_ref().and_then(|call| call.args.as_ref()));
    let call_id = hook
        .tool_use_id
        .clone()
        .or_else(|| hook.tool_call.as_ref().and_then(|call| call.id.clone()));
    Some((phase, tool, input, call_id))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Phase {
    Started,
    Finished,
    Failed,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    phase: Phase,
    tool: String,
    detail: Option<String>,
    call: Option<String>,
    /// The whole command of a shell call, which the terminal cuts off in a prompt. Kept in memory only, and
    /// only until the call ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<String>,
}

/// One line on the live socket. `activity` tells it apart from the reply previews that share the socket.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Frame {
    pub key: String,
    activity: Event,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<crate::todo_steps::TodoStep>>,
    /// One change of Claude's own task list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<crate::turn_steps::NativeTask>,
}

impl Frame {
    /// Codex includes the command even in its completion event. That lets a follower which joined
    /// mid-command report the result. Output and working directory are never copied to the frame.
    pub(crate) fn codex_command(key: &str, item: &Value, finished: bool) -> Option<Self> {
        if item["type"] != "commandExecution"
            || matches!(
                item["source"].as_str(),
                Some("userShell" | "unifiedExecInteraction")
            )
        {
            return None;
        }
        let id = item["id"].as_str().filter(|id| !id.is_empty())?;
        let command = detail("exec_command", item)?;
        let phase = if finished {
            match item["status"].as_str()? {
                "completed" if item["exitCode"].as_i64().is_none_or(|code| code == 0) => {
                    Phase::Finished
                }
                "completed" | "failed" | "declined" => Phase::Failed,
                _ => return None,
            }
        } else {
            Phase::Started
        };
        let frame = Self {
            key: key.to_owned(),
            activity: Event {
                phase,
                tool: "exec_command".to_owned(),
                detail: Some(command),
                call: Some(id.to_owned()),
                command: None,
            },
            steps: None,
            task: None,
        };
        frame.valid().then_some(frame)
    }

    pub(crate) fn valid(&self) -> bool {
        let plain = |text: &str| !text.chars().any(char::is_control);
        self.key.len() == 32
            && self.key.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !self.activity.tool.is_empty()
            && self.activity.tool.len() <= NAME_LIMIT
            && plain(&self.activity.tool)
            && self
                .activity
                .detail
                .as_deref()
                .is_none_or(|detail| detail.chars().count() <= DETAIL_CHARS && plain(detail))
            && self
                .activity
                .call
                .as_deref()
                .is_none_or(|call| call.len() <= CALL_LIMIT && plain(call))
            && self.activity.command.as_deref().is_none_or(|command| command.len() <= COMMAND_LIMIT)
            && self
                .steps
                .as_deref()
                .is_none_or(crate::todo_steps::valid_steps)
            && self.task.as_ref().is_none_or(crate::turn_steps::NativeTask::valid)
    }
}

/// A tool call as the workspace reports it. `seq` only grows, so a reader can tell new calls from ones it has seen.
#[derive(Clone, Serialize)]
pub(crate) struct Call {
    seq: u64,
    tool: String,
    detail: Option<String>,
    finished: bool,
    failed: bool,
    started_ms: Option<u64>,
    completed_ms: Option<u64>,
    #[serde(skip)]
    call: Option<String>,
    #[serde(skip)]
    command: Option<String>,
    #[serde(skip)]
    at: Instant,
}

/// Keep command arguments, search queries and terminal output out of a roster row.
pub(crate) fn sidebar_label(tool: &str, path: Option<&str>) -> String {
    let (label, file) = match tool.to_ascii_lowercase().as_str() {
        "read" | "read_file" | "readfile" | "read file" | "view_file" => ("Read", true),
        "edit"
        | "write"
        | "write_file"
        | "edit_file"
        | "replace"
        | "filechange"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content" => ("Edit", true),
        "imageview" | "view_image" => ("View image", true),
        "bash" | "shell" | "commandexecution" | "run_shell_command" | "exec_command"
        | "run_command" => ("Shell command", false),
        "grep" | "glob" | "websearch" | "web_search" | "search" | "search_web"
        | "grep_search" | "find_by_name" => ("Search", false),
        "apply_patch" => ("Edit files", false),
        "agent" | "task" | "collabagenttoolcall" | "invoke_subagent" => ("Agent task", false),
        "imagegeneration" => ("Generate image", false),
        _ => ("Tool call", false),
    };
    if file && let Some(name) = path.and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|n| n.to_str()).filter(|n| !n.is_empty() && !n.chars().any(char::is_control)) {
        return format!("{label} · {}", clean(name, 80));
    }
    label.into()
}

impl Call {
    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    pub(crate) fn finished(&self) -> bool {
        self.finished
    }

    /// The call as a roster row shows it (`sidebar_label`).
    pub(crate) fn label(&self) -> String {
        sidebar_label(&self.tool, self.detail.as_deref())
    }
}

#[derive(Default)]
pub(crate) struct Activity {
    sessions: HashMap<String, Vec<Call>>,
    last_seq: u64,
    /// Every call each launch made since the workspace started (`session_metrics`).
    counts: HashMap<String, Count>,
}

#[derive(Default)]
struct Count {
    calls: u64,
    /// `last_seq` when the launch last called a tool.
    seq: u64,
    /// The launch ended and its count was read (`take_count`): it may be let go.
    ended: bool,
}

/// Launches whose tool calls are counted at once. Past this, ended launches go first, oldest first; a launch
/// still running loses its count only when every counted launch is still running.
const COUNTED: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HelperActivity {
    pub label: String,
    pub running: bool,
}

impl Activity {
    /// `now_ms` seeds `seq`, so numbers keep growing across a workspace restart.
    pub(crate) fn apply(&mut self, frame: Frame, now_ms: u64) {
        let Frame {
            key,
            activity: event,
            ..
        } = frame;
        let now = Instant::now();
        let calls = self.sessions.get_mut(&key);
        let existing = calls.and_then(|calls| {
            if let Some(id) = &event.call {
                return calls.iter_mut().find(|call| call.call.as_ref() == Some(id));
            }
            // Hooks without identifiers finish the oldest running call of that tool.
            if event.phase != Phase::Started {
                return calls
                    .iter_mut()
                    .find(|call| !call.finished && call.tool == event.tool);
            }
            None
        });
        if let Some(call) = existing {
            if call.detail.is_none() {
                call.detail = event.detail;
            }
            if event.phase != Phase::Started {
                call.completed_ms.get_or_insert(now_ms);
                call.finished = true;
                call.command = None;
                call.failed |= event.phase == Phase::Failed;
                call.at = now;
            }
            return;
        }
        // A hook completion alone carries no command. A complete, identified stream item
        // can create a finished row even when the start preceded subscription.
        if event.phase != Phase::Started && (event.call.is_none() || event.detail.is_none()) {
            return;
        }
        if !self.sessions.contains_key(&key) && self.sessions.len() >= SESSIONS {
            let stale = self
                .sessions
                .iter()
                .min_by_key(|(_, calls)| calls.last().map(|call| call.at))
                .map(|(key, _)| key.clone());
            if let Some(stale) = stale {
                self.sessions.remove(&stale);
            }
        }
        self.last_seq = now_ms.max(self.last_seq + 1);
        if !self.counts.contains_key(&key) && self.counts.len() >= COUNTED {
            let gone = self
                .counts
                .iter()
                .min_by_key(|(_, count)| (!count.ended, count.seq))
                .map(|(key, _)| key.clone());
            if let Some(gone) = gone {
                self.counts.remove(&gone);
            }
        }
        let count = self.counts.entry(key.clone()).or_default();
        count.calls += 1;
        count.seq = self.last_seq;
        let calls = self.sessions.entry(key).or_default();
        calls.push(Call {
            seq: self.last_seq,
            tool: event.tool,
            detail: event.detail,
            command: event.command.filter(|_| event.phase == Phase::Started),
            finished: event.phase != Phase::Started,
            failed: event.phase == Phase::Failed,
            started_ms: (event.phase == Phase::Started).then_some(now_ms),
            completed_ms: (event.phase != Phase::Started).then_some(now_ms),
            call: event.call,
            at: now,
        });
        if calls.len() > CALLS {
            calls.remove(0);
        }
    }

    pub(crate) fn snapshot(&self, key: &str) -> Vec<Call> {
        self.sessions.get(key).map_or_else(Vec::new, |calls| {
            calls
                .iter()
                .filter(|call| call.at.elapsed() < KEEP)
                .cloned()
                .collect()
        })
    }

    pub(crate) fn helper_activity(&self, key: &str, since_ms: i64) -> Option<HelperActivity> {
        let mut recent = self.sessions.get(key)?.iter().rev().filter(|call| {
            call.at.elapsed() < KEEP && call.started_ms.or(call.completed_ms)
                .is_some_and(|ms| ms >= since_ms.max(0) as u64)
        });
        let latest = recent.next()?;
        // Hooks can overlap. A quick operation can finish while an older one still runs.
        let call = if latest.finished { recent.find(|c| !c.finished).unwrap_or(latest) } else { latest };
        Some(HelperActivity { label: sidebar_label(&call.tool, call.detail.as_deref()), running: !call.finished })
    }

    /// The newest call of `key` and when one of its calls last ended: both change as the launch works.
    pub(crate) fn latest(&self, key: &str) -> Option<(u64, Option<u64>)> {
        let calls = self.sessions.get(key)?;
        Some((calls.last()?.seq, calls.iter().filter_map(|call| call.completed_ms).max()))
    }

    /// The whole commands of the shell calls of `key` that have not ended, newest last.
    pub(crate) fn open_commands(&self, key: &str) -> Vec<(u64, String)> {
        self.sessions.get(key).map_or_else(Vec::new, |calls| {
            calls.iter().filter(|c| !c.finished).filter_map(|c| Some((c.seq, c.command.clone()?))).collect()
        })
    }

    /// How many tool calls the launch made since the workspace started, when any was seen.
    pub(crate) fn count(&self, key: &str) -> Option<u64> {
        self.counts.get(key).map(|count| count.calls)
    }

    /// Number of retained recent tool calls for `key` whose timestamp is at or after `since_ms`.
    pub(crate) fn recent_count_since(&self, key: &str, since_ms: i64) -> u64 {
        let since = since_ms.max(0) as u64;
        self.sessions.get(key).map_or(0, |calls| {
            calls
                .iter()
                .filter(|call| {
                    call.at.elapsed() < KEEP
                        && call
                            .started_ms
                            .or(call.completed_ms)
                            .is_some_and(|ms| ms >= since)
                })
                .count() as u64
        })
    }

    /// The count of a launch that ended; from now on it is among the first to go when room is needed.
    pub(crate) fn take_count(&mut self, key: &str) -> Option<u64> {
        let count = self.counts.get_mut(key)?;
        count.ended = true;
        Some(count.calls)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
}

/// `swarmhub-herdr tool-activity`: the hook itself.
pub fn hook() {
    let mut decision = None;
    report(&mut decision);
    if let Some(reason) = decision {
        println!("{}", serde_json::json!({"hookSpecificOutput":{"hookEventName":"PreToolUse",
            "permissionDecision":"deny","permissionDecisionReason":reason}}));
    } else {
        println!("{{}}");
    }
}

fn report(decision: &mut Option<&'static str>) {
    let Ok((journal, key)) = crate::agent::session() else {
        return;
    };
    let Ok(hook) = serde_json::from_reader::<_, Hook>(io::stdin().lock().take(HOOK_LIMIT)) else {
        return;
    };
    let Some((phase, tool, input, call_id)) = resolve_hook(&hook) else {
        return;
    };
    if phase == Phase::Started && std::env::var_os(crate::agent::claude_control::ENABLED).is_some()
        && let Some(session) = &hook.session_id
        && crate::agent::claude_control::deny_tool(&journal, &key, session, hook.prompt_id.as_deref().unwrap_or(""), &tool, input)
    {
        *decision = Some("This SwarmHub stop request applies only to the selected helper run.");
        return;
    }
    // Before the part for Claude's own subagents, whose deletions are held to the same.
    if phase == Phase::Started
        && std::env::var_os(crate::agent::claude_control::ENABLED).is_some()
        && needs_literal_path(&tool, input)
    {
        *decision = Some(LITERAL_PATH);
        return;
    }
    if let (Some(child), Some(session)) = (&hook.agent_id, &hook.session_id)
        && std::env::var_os("SWARMHUB_CLAUDE_CHILD_HOOKS").is_some()
    {
        if let Some(call) = &call_id {
            let label = input
                .and_then(|args| detail(&tool, args))
                .map_or_else(|| tool.clone(), |d| format!("{tool} {d}"));
            let state = match phase {
                Phase::Started => "Running",
                Phase::Finished => "Finished",
                Phase::Failed => "Failed",
            };
            crate::agent::claude_children::step(&journal, &key, session, child, call, label, state);
        }
        return;
    }
    let made = hook.tool_response.0.as_deref();
    let task = input
        .filter(|_| phase == Phase::Finished)
        .and_then(|input| crate::turn_steps::NativeTask::read(&tool, input, made));
    send_with_task(&journal, key, phase, &tool, input, call_id, task);
}

/// Whether this call is a deletion to be sent again with a literal path. Nothing is ever allowed or rewritten here.
fn needs_literal_path(tool: &str, input: Option<&Value>) -> bool {
    tool == "Bash"
        && input
            .and_then(|input| input.get("command")?.as_str())
            .is_some_and(|command| command.len() <= COMMAND_LIMIT && deletions::unresolved(command))
}

/// Tells the running workspace that a tool call of launch `key` started or ended. Gives up at once when the
/// workspace is not running. A program whose hooks have other names (Gemini CLI) reports through this too.
pub(crate) fn send(
    journal: &std::path::Path,
    key: String,
    phase: Phase,
    tool: &str,
    input: Option<&Value>,
    call: Option<String>,
) {
    send_with_task(journal, key, phase, tool, input, call, None);
}

fn send_with_task(
    journal: &std::path::Path,
    key: String,
    phase: Phase,
    tool: &str,
    input: Option<&Value>,
    call: Option<String>,
    task: Option<crate::turn_steps::NativeTask>,
) {
    let detail = if phase == Phase::Started {
        input.and_then(|input| detail(tool, input))
    } else {
        None
    };
    let steps = if phase == Phase::Started {
        input.and_then(|input| crate::todo_steps::parse_tool_steps(tool, input))
    } else {
        None
    };
    let frame = Frame {
        key,
        activity: Event {
            phase,
            tool: clean(tool, NAME_LIMIT),
            detail,
            call: call.filter(|id| id.len() <= CALL_LIMIT),
            command: input
                .filter(|_| phase == Phase::Started && tool == "Bash")
                .and_then(|input| input.get("command")?.as_str())
                .filter(|command| command.len() <= COMMAND_LIMIT)
                .map(str::to_owned),
        },
        steps,
        task,
    };
    if !frame.valid() {
        return;
    }
    let Ok(mut bytes) = serde_json::to_vec(&frame) else {
        return;
    };
    bytes.push(b'\n');
    let Ok(mut stream) = UnixStream::connect(journal.with_file_name("replies.sock")) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(HOOK_WAIT));
    let _ = stream.write_all(&bytes);
}

/// What the call is about, in one line: the command, the file, the search or the address.
fn detail(tool: &str, input: &Value) -> Option<String> {
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let raw = match input.get("command").or_else(|| input.get("CommandLine")) {
        Some(Value::String(command)) if tool == "apply_patch" => patched_files(command),
        Some(Value::String(command)) => command.clone(),
        Some(Value::Array(words)) => words
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        _ => [
            "file_path",
            "path",
            "Path",
            "TargetFile",
            "AbsolutePath",
            "dir_path",
            "DirectoryPath",
            "SearchDirectory",
            "SearchPath",
            "notebook_path",
            "pattern",
            "Pattern",
            "query",
            "Query",
            "url",
            "Url",
            "description",
            "toolSummary",
            "prompt",
        ]
        .iter()
        .find_map(|key| text(key))?
        .to_owned(),
    };
    let line = raw.lines().find(|line| !line.trim().is_empty())?;
    let line = clean(line, DETAIL_CHARS);
    (!line.is_empty()).then_some(line)
}

/// "src/a.rs" or "src/a.rs and 2 more", from a Codex patch's file headers.
fn patched_files(patch: &str) -> String {
    let files: Vec<&str> = patch
        .lines()
        .filter_map(|line| {
            ["*** Add File: ", "*** Update File: ", "*** Delete File: "]
                .iter()
                .find_map(|header| line.strip_prefix(header))
        })
        .collect();
    match files.as_slice() {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first, rest @ ..] => format!("{first} and {} more", rest.len()),
    }
}

fn clean(text: &str, limit: usize) -> String {
    let plain: String = text
        .chars()
        .map(|char| if char.is_control() { ' ' } else { char })
        .collect();
    let plain = plain.trim();
    if plain.chars().count() <= limit {
        return plain.to_owned();
    }
    let mut cut: String = plain.chars().take(limit - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &str = "00112233445566778899aabbccddeeff";

    fn frame(phase: &str, tool: &str, call: Option<&str>) -> Frame {
        serde_json::from_value(
            json!({"key":KEY,"activity":{"phase":phase,"tool":tool,"detail":null,"call":call}}),
        )
        .unwrap()
    }

    #[test]
    fn reads_only_the_id_of_a_made_task_from_a_tool_result() {
        for (result, id) in [
            (r#"{"task":{"id":"7","subject":"Read"}}"#, Some("7")),
            (r#"{"task":{"id":7}}"#, Some("7")),
            (r#"{"id":"3","task":"no"}"#, None),
            (r#"{"stdout":"x","task":[1]}"#, None),
            (r#""a whole file""#, None),
            (r#"[{"task":{"id":"1"}}]"#, None),
            ("null", None),
            ("12.5", None),
        ] {
            let hook = format!(r#"{{"hook_event_name":"PostToolUse","tool_name":"TaskCreate","tool_response":{result}}}"#);
            let hook: Hook = serde_json::from_str(&hook).unwrap();
            assert_eq!(hook.tool_response.0.as_deref(), id, "{result}");
        }
        assert!(serde_json::from_str::<Hook>(r#"{"hook_event_name":"PreToolUse"}"#).unwrap().tool_response.0.is_none());
    }

    #[test]
    fn sidebar_activity_is_local_to_the_current_launch_and_task() {
        let mut activity = Activity::default();
        let mut read = frame("started", "Read", Some("1"));
        read.activity.detail = Some("/tmp/project/CSVReaderTests.swift".into());
        activity.apply(read, 123);
        assert_eq!(activity.helper_activity(KEY, 100), Some(HelperActivity { label: "Read · CSVReaderTests.swift".into(), running: true }));
        assert_eq!(activity.helper_activity("other", 100), None);
        assert_eq!(activity.helper_activity(KEY, 124), None);
        activity.apply(frame("started", "shell", Some("2")), 124);
        assert_eq!(activity.helper_activity(KEY, 100).unwrap().label, "Shell command");
        activity.apply(frame("finished", "shell", Some("2")), 125);
        let busy = activity.helper_activity(KEY, 100).unwrap();
        assert!(busy.running && busy.label == "Read · CSVReaderTests.swift");
        activity.apply(frame("finished", "Read", Some("1")), 130);
        assert_eq!(activity.helper_activity(KEY, 126), None);
        assert!(!activity.helper_activity(KEY, 100).unwrap().running);
        assert_eq!(sidebar_label("shell", Some("echo private-arguments")), "Shell command");
        assert_eq!(sidebar_label("unknown", Some("private-data")), "Tool call");
    }

    /// Counts for `session_metrics` are bounded, but a running launch keeps its count while ended ones can go.
    #[test]
    fn a_full_count_table_lets_ended_launches_go_before_running_ones() {
        let mut activity = Activity::default();
        let call = |activity: &mut Activity, key: &str, seq: u64| {
            let id = seq.to_string();
            let mut frame = frame("started", "Read", Some(&id));
            frame.key = key.into();
            activity.apply(frame, seq);
        };
        call(&mut activity, "running-first", 1);
        call(&mut activity, "running-first", 2);
        for n in 1..COUNTED {
            call(&mut activity, &format!("launch-{n}"), 2 + n as u64);
        }
        assert_eq!(activity.take_count("launch-9"), Some(1));
        assert_eq!(activity.take_count("launch-5"), Some(1));
        call(&mut activity, "newcomer", 10_000);
        assert_eq!(activity.count("running-first"), Some(2));
        assert_eq!(activity.count("launch-5"), None);
        assert_eq!(activity.count("launch-9"), Some(1));
        call(&mut activity, "another", 10_001);
        assert_eq!(activity.count("launch-9"), None);
        assert_eq!(activity.count("running-first"), Some(2));
        assert_eq!(activity.count("newcomer"), Some(1));
    }

    #[test]
    fn describes_the_calls_claude_code_and_codex_report() {
        assert_eq!(
            detail(
                "Bash",
                &json!({"command":"\n  cargo test --locked\nsecond line"})
            )
            .as_deref(),
            Some("cargo test --locked")
        );
        assert_eq!(
            detail("shell", &json!({"command":["bash","-lc","ls"]})).as_deref(),
            Some("bash -lc ls")
        );
        assert_eq!(
            detail("Read", &json!({"file_path":"/tmp/a.txt","limit":5})).as_deref(),
            Some("/tmp/a.txt")
        );
        let patch =
            "*** Begin Patch\n*** Add File: a.txt\n+x\n*** Update File: b.txt\n*** End Patch";
        assert_eq!(
            detail("apply_patch", &json!({"command":patch})).as_deref(),
            Some("a.txt and 1 more")
        );
        assert_eq!(detail("Odd", &json!({"count":3})), None);
        let long = detail("Bash", &json!({"command":"x".repeat(500)})).unwrap();
        assert!(long.chars().count() == DETAIL_CHARS && long.ends_with('…'));
        assert_eq!(clean("a\u{1b}[0m\tb", 20), "a [0m b");
    }

    #[test]
    fn only_a_shell_call_can_need_a_literal_path() {
        let input = json!({"command": "rm -rf \"$DIR\"", "description": "Clean"});
        assert!(needs_literal_path("Bash", Some(&input)));
        assert!(!needs_literal_path("Read", Some(&input)));
        assert!(!needs_literal_path("Bash", None));
        assert!(!needs_literal_path("Bash", Some(&json!({"command": ["rm", "$DIR"]}))));
        assert!(!needs_literal_path("Bash", Some(&json!({"command": "rm -rf /tmp/build"}))));
        let long = format!("rm $DIR {}", "x".repeat(COMMAND_LIMIT));
        assert!(!needs_literal_path("Bash", Some(&json!({"command": long}))));
    }

    #[test]
    fn pairs_a_finish_with_its_start_and_keeps_the_order() {
        let mut activity = Activity::default();
        activity.apply(frame("started", "Bash", Some("one")), 1_000);
        activity.apply(frame("started", "Bash", Some("two")), 1_000);
        activity.apply(frame("started", "Read", None), 500);
        activity.apply(frame("finished", "Bash", Some("two")), 2_000);
        activity.apply(frame("failed", "Read", None), 2_000);
        // A finish for a launch or a call nobody started changes nothing.
        activity.apply(frame("finished", "Write", Some("none")), 2_000);
        let calls = activity.snapshot(KEY);
        let seen: Vec<_> = calls
            .iter()
            .map(|call| (call.seq, call.tool.as_str(), call.finished, call.failed))
            .collect();
        assert_eq!(
            seen,
            [
                (1_000, "Bash", false, false),
                (1_001, "Bash", true, false),
                (1_002, "Read", true, true)
            ]
        );
        assert!(
            activity
                .snapshot("ffffffffffffffffffffffffffffffff")
                .is_empty()
        );
    }

    #[test]
    fn stream_and_hook_delivery_for_one_id_share_one_row() {
        let mut activity = Activity::default();
        let item = json!({"type":"commandExecution","id":"exec-a","command":"sleep 4",
                          "status":"completed","exitCode":0,"aggregatedOutput":"unrelated output"});
        let native = |finished| Frame::codex_command(KEY, &item, finished).unwrap();
        activity.apply(frame("started", "Bash", Some("exec-a")), 1);
        activity.apply(native(false), 2);
        activity.apply(frame("started", "Bash", Some("exec-b")), 3);
        activity.apply(native(true), 4);
        activity.apply(frame("finished", "Bash", Some("exec-a")), 5);
        activity.apply(frame("finished", "Bash", Some("unknown")), 6);
        let calls = activity.snapshot(KEY);
        assert_eq!(calls.len(), 2);
        assert!(calls[0].finished && !calls[0].failed && !calls[1].finished);
        assert_eq!(calls[0].seq, 1);
        assert_eq!((calls[0].started_ms, calls[0].completed_ms), (Some(1), Some(4)));
        assert_eq!(calls[0].detail.as_deref(), Some("sleep 4"));
    }

    #[test]
    fn a_complete_item_can_arrive_first_and_a_late_start_cannot_reopen_it() {
        let mut activity = Activity::default();
        let mut item = json!({"type":"commandExecution","id":"exec-a","command":"false","source":"agent",
                              "status":"completed","exitCode":1,"aggregatedOutput":"private output"});
        activity.apply(Frame::codex_command(KEY, &item, true).unwrap(), 5);
        activity.apply(Frame::codex_command(KEY, &item, false).unwrap(), 6);
        let calls = activity.snapshot(KEY);
        assert_eq!(calls.len(), 1);
        assert!(calls[0].finished && calls[0].failed);
        assert_eq!((calls[0].started_ms, calls[0].completed_ms), (None, Some(5)));
        assert_eq!(calls[0].detail.as_deref(), Some("false"));
        for source in ["userShell", "unifiedExecInteraction"] {
            item["source"] = json!(source);
            assert!(Frame::codex_command(KEY, &item, true).is_none());
        }
    }

    #[test]
    fn keeps_only_the_newest_calls_and_refuses_odd_frames() {
        let mut activity = Activity::default();
        for index in 0..(CALLS as u64 + 5) {
            activity.apply(frame("started", "Bash", None), index);
        }
        let calls = activity.snapshot(KEY);
        assert_eq!(calls.len(), CALLS);
        assert_eq!(calls[0].seq, 6);
        assert!(frame("started", "Bash", None).valid());
        assert!(!frame("started", "", None).valid());
        assert!(!frame("started", "Ba\nsh", None).valid());
        let mut short = frame("started", "Bash", None);
        short.key = "abc".into();
        assert!(!short.valid());
        // A reply preview on the same socket is not an activity line.
        assert!(serde_json::from_value::<Frame>(json!({"key":KEY,"id":"x","text":"y"})).is_err());
    }

    #[test]
    fn maps_antigravity_pre_and_post_tool_use_hooks_and_details() {
        let pre: Hook = serde_json::from_value(json!({
            "conversationId": "conv-1",
            "hookEventName": "PreToolUse",
            "cwd": "/tmp/ws",
            "toolCall": {
                "id": "toolu_01",
                "name": "run_command",
                "args": {"CommandLine": "cargo test --locked"}
            }
        }))
        .unwrap();
        let (phase, tool, input, call_id) = resolve_hook(&pre).unwrap();
        assert_eq!(phase, Phase::Started);
        assert_eq!(tool, "run_command");
        assert_eq!(call_id.as_deref(), Some("toolu_01"));
        assert_eq!(
            detail(&tool, input.unwrap()).as_deref(),
            Some("cargo test --locked")
        );
        assert_eq!(sidebar_label(&tool, Some("cargo test")), "Shell command");

        let post_ok: Hook = serde_json::from_value(json!({
            "hookEventName": "PostToolUse",
            "error": "",
            "toolCall": {"id": "toolu_01", "name": "run_command"}
        }))
        .unwrap();
        assert_eq!(resolve_hook(&post_ok).unwrap().0, Phase::Finished);

        let post_err: Hook = serde_json::from_value(json!({
            "hookEventName": "PostToolUse",
            "error": "exit status 1",
            "toolCall": {"id": "toolu_01", "name": "run_command"}
        }))
        .unwrap();
        assert_eq!(resolve_hook(&post_err).unwrap().0, Phase::Failed);

        assert_eq!(
            detail("read_file", &json!({"Path": "/tmp/ws/src/main.rs"})).as_deref(),
            Some("/tmp/ws/src/main.rs")
        );
        assert_eq!(
            sidebar_label("view_file", Some("/tmp/ws/src/main.rs")),
            "Read · main.rs"
        );
        assert_eq!(
            sidebar_label("write_to_file", Some("/tmp/ws/src/lib.rs")),
            "Edit · lib.rs"
        );
        assert_eq!(sidebar_label("search_web", Some("rust")), "Search");
        assert_eq!(sidebar_label("invoke_subagent", None), "Agent task");
    }
}
