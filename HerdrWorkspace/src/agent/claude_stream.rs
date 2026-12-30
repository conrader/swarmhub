//! Claude Code over stream-json pipes (`claude -p`), for sessions pinned to `Protocol::Claude`. The wrapper is the
//! only writer of its input. A `result` frame ends a turn and is never saved as a reply: the Stop hook saves it, as in
//! a terminal, so each reply is stored once.
//!
//! These sessions run on the login of a Claude subscription only. Whatever would be billed per use ends the session.
use super::CLAUDE_ROOT_PID_ENV;
use crate::{
    dispatch::structured::{self, Event, Protocol, Wire},
    session_usage::SessionUsage,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read},
    path::Path,
    process::Stdio,
    sync::LazyLock,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout},
    time::{Instant, timeout_at},
};

/// Set for Claude Code and its hooks in such a session, which has no terminal to ask anybody in.
pub(crate) const ENV: &str = "SWARMHUB_CLAUDE_STREAM";
const NOT_SUBSCRIPTION: &str = "Claude Code is not signed in with a Claude subscription here. This session never uses an API key, a cloud provider or extra usage. Sign in to Claude Code with the subscription, or set the bot's session backend to core.";
const NOT_SIGNED_IN: &str = "Claude Code is not signed in here. Sign in to Claude Code with the Claude subscription, then try again.";
const CREDITS_REQUIRED: &str = "Claude Code asks for paid usage credits. This session never uses them, so it ended. Wait until the limit of the subscription resets, or choose another model.";
pub(crate) const NOT_STARTED: &str = "The structured provider did not start.";

/// Taken away on top of `ai_accounts::claude_billing_variables`: another address can bill per use. Only a stream
/// drops it. In a terminal a person can have set it on purpose.
const STREAM_ONLY: [&str; 1] = ["ANTHROPIC_BASE_URL"];

const BILLING: &str = "billing_error";
/// The limit of the subscription is used up and only paid credits would go on. The session ends, but unlike after
/// `BILLING` a new one may start: the login is fine.
const CREDITS: &str = "credits_required";
const SIGN_IN: &str = "authentication_failed";
const RATE_LIMIT: &str = "rate_limit";
const UNKNOWN: &str = "unknown";
const KINDS: [&str; 11] = [
    RATE_LIMIT,
    SIGN_IN,
    BILLING,
    CREDITS,
    "account_on_hold",
    "overloaded",
    "server_error",
    "invalid_request",
    "model_not_found",
    "max_output_tokens",
    UNKNOWN,
];

/// Why a turn, or the start of a session, failed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TurnError {
    pub kind: &'static str,
    pub text: String,
}

/// Whether the account cannot go on after such an error. The others pass: the next message is worth a try.
pub(crate) fn stops_account(kind: &str) -> bool {
    matches!(kind, RATE_LIMIT | SIGN_IN | BILLING | CREDITS | "account_on_hold")
}

/// Whether the error ends by itself, when the limit resets.
pub(crate) fn resets(kind: &str) -> bool {
    matches!(kind, RATE_LIMIT | CREDITS)
}

fn known(name: &str) -> &'static str {
    if name == "oauth_org_not_allowed" {
        return SIGN_IN;
    }
    KINDS.into_iter().find(|kind| *kind == name).unwrap_or(UNKNOWN)
}

fn status_kind(status: &Value) -> Option<&'static str> {
    let code = status.as_u64().or_else(|| status.as_str()?.trim().parse().ok())?;
    Some(match code {
        401 | 403 => SIGN_IN,
        402 => BILLING,
        429 => RATE_LIMIT,
        529 => "overloaded",
        500..=599 => "server_error",
        400..=499 => "invalid_request",
        _ => return None,
    })
}

fn text_kind(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    const WORDS: [(&str, &[&str]); 7] = [
        (CREDITS, &["credits_required"]),
        (BILLING, &["billing_error", "credit balance"]),
        ("account_on_hold", &["account_on_hold", "on hold"]),
        (RATE_LIMIT, &["rate_limit", "rate limit", "usage limit", "hit your limit", "out of extra usage"]),
        (SIGN_IN, &["authentication_", "/login", "invalid api key", "oauth token"]),
        ("overloaded", &["overloaded"]),
        ("server_error", &["server_error", "internal server error", "api error: 5"]),
    ];
    WORDS.into_iter().find(|(_, words)| words.iter().any(|word| lower.contains(word))).map(|(kind, _)| kind)
}

/// Keeps the error of the newest answer on the main thread. A later answer without one takes it back: Claude Code
/// tried again by itself. A sub-agent's error is not that of the turn.
pub(crate) fn note_error(seen: &mut Option<TurnError>, frame: &Value) {
    if frame["type"] != "assistant" || !frame["parent_tool_use_id"].is_null() {
        return;
    }
    *seen = frame["error"].as_str().map(|name| {
        let parts = frame["message"]["content"].as_array().map(Vec::as_slice).unwrap_or_default();
        let text: Vec<_> = parts.iter().filter_map(|part| part["text"].as_str()).collect();
        TurnError { kind: known(name), text: text.join("\n") }
    });
}

/// The error that `result` ends its turn with. What Claude Code names itself comes first, words come last. A turn that
/// was stopped (`aborted`) has none, although its result says `is_error`.
pub(crate) fn turn_error(result: &Value, seen: Option<TurnError>) -> Option<TurnError> {
    if aborted(result) || (result["is_error"] != true && !seen.as_ref().is_some_and(|seen| stops_account(seen.kind))) {
        return None;
    }
    let listed = result["errors"]
        .as_array()
        .map(|errors| errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"))
        .unwrap_or_default();
    let said = result["result"].as_str().unwrap_or_default();
    let kind = seen
        .as_ref()
        .map(|seen| seen.kind)
        .filter(|kind| *kind != UNKNOWN)
        .or_else(|| text_kind(&listed))
        .or_else(|| status_kind(&result["api_error_status"]))
        .or_else(|| text_kind(said))
        .or_else(|| text_kind(&seen.as_ref()?.text))
        .unwrap_or(UNKNOWN);
    let text = [seen.map(|seen| seen.text).unwrap_or_default(), listed, said.to_owned()]
        .into_iter()
        .find(|text| !text.trim().is_empty())
        .unwrap_or_else(|| "It gave no reason.".into());
    Some(TurnError { kind, text: text.trim().to_owned() })
}

/// The refusal that ended a session, when `error` is one of ours (`refuse`).
pub(crate) fn refusal(error: &(dyn std::error::Error + 'static)) -> Option<TurnError> {
    let error = error.downcast_ref::<io::Error>().filter(|error| error.kind() == io::ErrorKind::PermissionDenied)?;
    let text = error.to_string();
    [(NOT_SUBSCRIPTION, BILLING), (CREDITS_REQUIRED, CREDITS), (NOT_SIGNED_IN, SIGN_IN)]
        .into_iter()
        .find(|(why, _)| text == *why)
        .map(|(_, kind)| TurnError { kind, text })
}

/// What a caller reads when the session ended before it took a message, by the kind saved for it.
pub(crate) fn not_started(kind: &str) -> &'static str {
    match kind {
        BILLING => NOT_SUBSCRIPTION,
        CREDITS => CREDITS_REQUIRED,
        SIGN_IN => NOT_SIGNED_IN,
        _ => NOT_STARTED,
    }
}

fn uuid(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

pub(super) fn random_uuid() -> io::Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(uuid(bytes))
}

/// The id of the message that this process sends as request `id`. Claude Code names it in the frames of the turn, and
/// skips a message whose id its session already has. So no other process may come to the same id.
pub(crate) fn message_uuid(session: &str, id: u64) -> String {
    static PROCESS: LazyLock<String> = LazyLock::new(|| {
        random_uuid().unwrap_or_else(|_| format!("{}-{}", std::process::id(), crate::history::now()))
    });
    let digest = Sha256::digest(format!("{}:{session}:{id}", *PROCESS));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid(bytes)
}

pub(crate) fn request_id(id: u64) -> String {
    format!("swarmhub-{id}")
}

/// Whether a `result` names the messages of its turn at all. A turn that Claude Code starts by itself, for a finished
/// background task, has none.
pub(crate) fn names_message(result: &Value) -> bool {
    result["user_message_uuid"].is_string()
        || result["user_message_uuids"].as_array().is_some_and(|ids| !ids.is_empty())
}

pub(crate) fn event(frame: &Value, session: &str, id: u64) -> Event {
    let turn = message_uuid(session, id);
    match frame["type"].as_str() {
        // `--replay-user-messages` repeats a message when its turn starts.
        Some("user") if frame["isReplay"] == true && frame["uuid"] == turn.as_str() => Event::Started(turn),
        Some("result")
            if frame["user_message_uuid"] == turn.as_str()
                || frame["user_message_uuids"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| *id == turn.as_str()))
                || (!names_message(frame) && frame["session_id"] == session) =>
        {
            Event::Completed(turn)
        }
        _ => Event::Ignore,
    }
}

/// The id of a turn that Claude Code starts by itself, for a finished background task: the `init` of such a turn names no
/// message. Each turn begins with an `init`.
pub(crate) fn self_started<'a>(frame: &'a Value, session: &str) -> Option<&'a str> {
    (is_init(frame, session) && !names_message(frame)).then(|| frame["uuid"].as_str().unwrap_or("turn"))
}

pub(crate) fn is_init(frame: &Value, session: &str) -> bool {
    frame["type"] == "system" && frame["subtype"] == "init" && frame["session_id"] == session
}

/// Whether the turn was stopped before its end.
pub(crate) fn aborted(result: &Value) -> bool {
    result["terminal_reason"].as_str().is_some_and(|reason| reason.starts_with("aborted"))
}

/// The account in the answer to `initialize`, which comes before anything is sent to the model.
fn on_subscription(account: &Value) -> bool {
    account["apiProvider"] == "firstParty"
        && account["subscriptionType"].as_str().is_some_and(|plan| !plan.trim().is_empty())
        && account.get("apiKeySource").is_none_or(|source| source.is_null() || source == "none")
}

/// Whether the account names no login at all, neither a subscription nor anything that is billed.
fn signed_out(account: &Value) -> bool {
    let unset = |key: &str| account[key].is_null() || account[key] == "none";
    account.is_object()
        && unset("subscriptionType")
        && unset("apiKeySource")
        && (unset("apiProvider") || account["apiProvider"] == "firstParty")
}

/// What Claude Code says about billing later on. An unknown or missing answer counts as paid.
fn billed_per_use(frame: &Value) -> bool {
    match frame["type"].as_str() {
        Some("system") => frame["subtype"] == "init" && frame["apiKeySource"] != "none",
        Some("rate_limit_event") => frame["rate_limit_info"]["isUsingOverage"] == true,
        _ => false,
    }
}

/// Whether the frame belongs to the main thread of `session`. A sub-agent's frames name the tool call that started it.
fn on_main_thread(frame: &Value, session: &str) -> bool {
    frame["session_id"] == session && frame["parent_tool_use_id"].is_null()
}

/// What a partial frame of the main thread adds to the answer that is being written.
#[derive(Debug, PartialEq)]
pub(crate) enum Partial<'a> {
    /// A new message begins. The last message of a turn is the one that the Stop hook saves.
    Message(Option<&'a str>),
    Text(&'a str),
}

pub(crate) fn partial<'a>(frame: &'a Value, session: &str) -> Option<Partial<'a>> {
    if frame["type"] != "stream_event" || !on_main_thread(frame, session) {
        return None;
    }
    let event = &frame["event"];
    match event["type"].as_str()? {
        "message_start" => Some(Partial::Message(event["message"]["id"].as_str())),
        "content_block_delta" if event["delta"]["type"] == "text_delta" => event["delta"]["text"].as_str().map(Partial::Text),
        _ => None,
    }
}

/// How full the context of the main thread is. Its newest model call tells. The `usage` of a `result` does not: it
/// adds up all calls of the turn, each of which reads the same context again.
#[derive(Default)]
pub(crate) struct ContextMeter {
    /// The message that `usage` is of. Claude Code repeats a message for each of its content blocks.
    message: Option<String>,
    /// The tokens of the calls before that message.
    earlier: i64,
    usage: SessionUsage,
    /// The window that a `result` named, with its model.
    window: Option<(String, i64)>,
}

impl ContextMeter {
    /// The new reading, when the frame changes it.
    pub(crate) fn note(&mut self, frame: &Value, session: &str) -> Option<SessionUsage> {
        match frame["type"].as_str()? {
            "assistant" if on_main_thread(frame, session) => self.call(&frame["message"]),
            "result" if frame["session_id"] == session => self.result(&frame["modelUsage"]),
            _ => None,
        }
    }

    fn call(&mut self, message: &Value) -> Option<SessionUsage> {
        let count = |name: &str| message["usage"][name].as_i64().filter(|tokens| *tokens >= 0);
        let cache_read = count("cache_read_input_tokens").unwrap_or(0);
        let uncached = count("input_tokens")?.saturating_add(count("cache_creation_input_tokens").unwrap_or(0));
        let input = uncached.saturating_add(cache_read);
        // Claude Code's own messages, such as errors, count nothing. They leave the context as it was.
        if input == 0 {
            return None;
        }
        let output = count("output_tokens").unwrap_or(0);
        let context = input.saturating_add(output);
        let id = message["id"].as_str();
        if id.is_none() || id != self.message.as_deref() {
            self.earlier = self.earlier.saturating_add(self.usage.context_tokens.unwrap_or(0));
            self.message = id.map(str::to_owned);
        }
        let model = message["model"].as_str();
        self.replace(SessionUsage {
            context_tokens: Some(context),
            window_tokens: model.and_then(|model| self.window_of(model)),
            total_tokens: self.earlier.saturating_add(context),
            model: model.map(str::to_owned),
            input_tokens: Some(input),
            cache_read_tokens: Some(cache_read),
            uncached_input_tokens: Some(uncached),
            output_tokens: Some(output),
            ..SessionUsage::default()
        })
    }

    fn result(&mut self, models: &Value) -> Option<SessionUsage> {
        let model = self.usage.model.clone()?;
        // The key can carry a variant that the message leaves out: `claude-opus-5-6[1m]`. Other models here are those
        // of sub-agents and side tasks.
        let window = models.get(&model).or_else(|| {
            models.as_object()?.iter().find(|(name, _)| name.split('[').next() == Some(model.as_str())).map(|(_, usage)| usage)
        });
        if let Some(tokens) = window.and_then(|usage| usage["contextWindow"].as_i64()).filter(|tokens| *tokens > 0) {
            self.window = Some((model.clone(), tokens));
        }
        let window_tokens = self.window_of(&model);
        self.replace(SessionUsage { window_tokens, ..self.usage.clone() })
    }

    /// The window that Claude Code named for the model in this session. Until then only a `[1m]` in the name of the
    /// model tells it. Any other size would be a guess.
    fn window_of(&self, model: &str) -> Option<i64> {
        self.window
            .as_ref()
            .filter(|(of, _)| of == model)
            .map(|(_, tokens)| *tokens)
            .or_else(|| model.ends_with("[1m]").then_some(1_000_000))
    }

    fn replace(&mut self, usage: SessionUsage) -> Option<SessionUsage> {
        if self.usage == usage {
            return None;
        }
        self.usage = usage.clone();
        Some(usage)
    }
}

fn refuse(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why)
}

/// Whether Claude Code says that the next answer needs paid credits.
fn needs_credits(frame: &Value) -> bool {
    frame["errorCode"] == "credits_required" || frame["rate_limit_info"]["errorCode"] == "credits_required"
}

/// Extra usage is switched on for the account. Nothing is billed yet, and `billed_per_use` ends the session when it is.
fn overage_enabled(frame: &Value) -> bool {
    frame["overageEnabled"] == true || frame["rate_limit_info"]["overageEnabled"] == true
}

/// `None` for a line that is no frame.
fn read_frame(line: &str) -> io::Result<Option<Value>> {
    let Some(frame) = serde_json::from_str::<Value>(line).ok().filter(Value::is_object) else {
        return Ok(None);
    };
    if needs_credits(&frame) {
        return Err(refuse(CREDITS_REQUIRED));
    }
    if billed_per_use(&frame) {
        return Err(refuse(NOT_SUBSCRIPTION));
    }
    Ok(Some(frame))
}

struct StdioWire {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    warned: bool,
}

impl Wire for StdioWire {
    async fn send(&mut self, frame: Value) -> io::Result<()> {
        self.input.write_all(format!("{frame}\n").as_bytes()).await
    }
    // Only reads: the turn loop drops this future whenever something else happens first.
    async fn recv(&mut self) -> io::Result<Value> {
        loop {
            let line = self.output.next_line().await?.ok_or(io::ErrorKind::UnexpectedEof)?;
            if let Some(frame) = read_frame(&line)? {
                if !self.warned && overage_enabled(&frame) {
                    self.warned = true;
                    eprintln!("Warning: extra usage is switched on for this Claude account. This session ends as soon as Claude Code uses it.");
                }
                return Ok(frame);
            }
        }
    }
}

/// Says hello and checks who pays, before the session can take a message.
async fn open(wire: &mut impl Wire, deadline: Instant) -> io::Result<()> {
    timeout_at(deadline, async {
        let p = Protocol::Claude;
        wire.write_frame(p.open_with_mcp(1, "", None, &[])).await?;
        loop {
            let frame = wire.recv().await?;
            match frame["type"].as_str() {
                Some("control_request") => wire.write_frame(p.deny(&frame)).await?,
                Some("control_response") if frame["response"]["request_id"] == request_id(1).as_str() => {
                    if frame["response"]["subtype"] != "success" {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    let account = &frame["response"]["response"]["account"];
                    if !on_subscription(account) {
                        return Err(refuse(if signed_out(account) { NOT_SIGNED_IN } else { NOT_SUBSCRIPTION }));
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
    })
    .await?
}

/// The flags that turn a launch into a stream. They go behind the arguments that a review was checked with.
pub(super) fn args(session: &str) -> [&str; 10] {
    [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
        "--include-partial-messages",
        "--session-id",
        session,
    ]
}

/// `claude` as a child of this wrapper. The hooks accept only the process that `CLAUDE_ROOT_PID_ENV` names, whose id
/// nobody knows before it runs. So a shell notes its own id and then becomes Claude Code.
fn command(claude: &std::process::Command) -> std::process::Command {
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args(["-c", &format!("export {CLAUDE_ROOT_PID_ENV}=$$; exec \"$0\" \"$@\"")])
        .arg(claude.get_program())
        .args(claude.get_args());
    for (name, value) in claude.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    if let Some(folder) = claude.get_current_dir() {
        command.current_dir(folder);
    }
    for name in crate::ai_accounts::claude_billing_variables().iter().chain(&STREAM_ONLY) {
        command.env_remove(name);
    }
    command.env(ENV, "1");
    command
}

pub(super) fn launch(
    claude: &std::process::Command,
    journal: &Path,
    key: &str,
    session: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let deadline = Instant::now() + structured::START_TIMEOUT;
            let mut child = tokio::process::Command::from(command(claude))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let mut wire = StdioWire {
                input: child.stdin.take().unwrap(),
                output: BufReader::new(child.stdout.take().unwrap()).lines(),
                warned: false,
            };
            if let Err(error) = open(&mut wire, deadline).await {
                // `structured::bind` waits for this session and reads why there is none.
                let why = refusal(&error)
                    .unwrap_or_else(|| TurnError { kind: "start_failed", text: format!("{NOT_STARTED} {error}") });
                if let Err(unsaved) = structured::save_start_failure(journal, key, &why) {
                    eprintln!("The reason could not be saved: {unsaved}");
                }
                return Err(error.into());
            }
            structured::serve(wire, Protocol::Claude, journal, key, session).await
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{ffi::OsStr, time::Duration};

    const SESSION: &str = "695ac250-81d3-4d44-b106-925f0b54a6de";

    fn account() -> Value {
        json!({"subscriptionType":"Claude Ultra","apiProvider":"firstParty"})
    }

    fn value(command: &std::process::Command, name: &str) -> Option<Option<String>> {
        command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new(name))
            .map(|(_, value)| value.map(|value| value.to_str().unwrap().to_owned()))
    }

    #[test]
    fn a_stream_never_gets_a_paid_login_and_keeps_the_rest_of_its_environment() {
        let mut claude = crate::service::agent_command("claude", "SWARMHUB_CLAUDE_BIN");
        claude.env(crate::helpers::tmp::ENV, "/tmp/of-this-helper").args(["--model", "haiku"]).args(args(SESSION));
        for name in crate::ai_accounts::claude_billing_variables().iter().chain(&STREAM_ONLY) {
            claude.env(name, "set");
        }
        let stream = command(&claude);
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "ANTHROPIC_BASE_URL",
        ] {
            assert_eq!(value(&stream, name), Some(None), "{name}");
        }
        assert_eq!(value(&stream, "DISABLE_AUTOUPDATER"), Some(Some("1".into())));
        assert_eq!(value(&stream, crate::helpers::tmp::ENV), Some(Some("/tmp/of-this-helper".into())));
        assert_eq!(value(&stream, ENV), Some(Some("1".into())));
        assert_eq!(value(&stream, CLAUDE_ROOT_PID_ENV), None, "only the child knows its id");
        let words: Vec<_> = stream.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(words[2], claude.get_program().to_str().unwrap());
        assert_eq!(&words[3..5], ["--model", "haiku"]);
        assert_eq!(&words[5..], args(SESSION));
        assert!(words.contains(&"--include-partial-messages"));
    }

    #[test]
    fn the_root_id_is_that_of_the_process_that_becomes_claude() {
        let mut claude = std::process::Command::new("/bin/sh");
        claude.args(["-c", &format!("echo \"${CLAUDE_ROOT_PID_ENV} $$ $1\""), "claude", "two words"]);
        let child = command(&claude).stdout(Stdio::piped()).spawn().unwrap();
        let id = child.id();
        let output = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), format!("{id} {id} two words\n"));
    }

    #[test]
    fn hooks_of_the_child_are_accepted_and_those_of_another_claude_are_not() {
        use super::super::process_guard::{AgentMatcher, ProcessInfo, verify_ancestry};
        let process = |pid, ppid, comm: &str| ProcessInfo { pid, ppid, tty: None, comm: comm.into(), args: None };
        let matcher = AgentMatcher::claude(None);
        // hook shell <- Claude Code <- wrapper <- session holder, none of them with a terminal
        let own = [process(40, 30, "sh"), process(30, 20, "claude"), process(20, 10, "swarmhub-herdr"), process(10, 1, "swarmhub-herdr")];
        assert!(verify_ancestry(&own, Some(30), None, &matcher));
        assert!(!verify_ancestry(&own, Some(20), None, &matcher), "the id of the wrapper does not do");
        let nested = [process(60, 50, "sh"), process(50, 40, "claude"), process(40, 30, "zsh"), process(30, 20, "claude")];
        assert!(!verify_ancestry(&nested, Some(30), None, &matcher));
    }

    #[test]
    fn only_a_subscription_login_is_accepted() {
        assert!(on_subscription(&account()));
        let with = |key: &str, value: Value| {
            let mut account = account();
            account[key] = value;
            account
        };
        assert!(on_subscription(&with("apiKeySource", json!("none"))));
        for paid in [
            Value::Null,
            json!({}),
            with("apiProvider", json!("bedrock")),
            with("apiProvider", json!("vertex")),
            with("apiProvider", json!("foundry")),
            with("apiProvider", Value::Null),
            with("subscriptionType", Value::Null),
            with("subscriptionType", json!(" ")),
            with("apiKeySource", json!("ANTHROPIC_API_KEY")),
            with("apiKeySource", json!("apiKeyHelper")),
        ] {
            assert!(!on_subscription(&paid), "{paid}");
        }

        for paid in [
            r#"{"type":"system","subtype":"init","apiKeySource":"ANTHROPIC_API_KEY"}"#,
            r#"{"type":"system","subtype":"init","apiKeySource":"apiKeyHelper"}"#,
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":true}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","isUsingOverage":false,"errorCode":"credits_required"}}"#,
            r#"{"type":"result","is_error":true,"errorCode":"credits_required"}"#,
        ] {
            assert_eq!(read_frame(paid).unwrap_err().kind(), io::ErrorKind::PermissionDenied, "{paid}");
        }
        for free in [
            r#"{"type":"system","subtype":"init","apiKeySource":"none"}"#,
            r#"{"type":"system","subtype":"api_retry"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":false}}"#,
        ] {
            assert!(read_frame(free).unwrap().is_some(), "{free}");
        }
        for noise in ["", "warning: something", "[]", "1"] {
            assert!(read_frame(noise).unwrap().is_none(), "{noise}");
        }
    }

    /// `open` with a child that answers `initialize` with `account`, after a request of its own.
    async fn greeted(account: Value) -> io::Result<()> {
        let hello = json!({"type":"control_response","response":{"subtype":"success","request_id":request_id(1),
            "response":{"account":account}}});
        let script = r#"
            read -r hello
            case "$hello" in *'"subtype":"initialize"'*) ;; *) exit 1 ;; esac
            echo 'not a frame'
            printf '%s\n' '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash"}}'
            read -r answer
            case "$answer" in *deny*) ;; *) exit 1 ;; esac
            printf '%s\n' "$1"
            read -r rest
        "#;
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", script, "sh", &hello.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut wire = StdioWire {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()).lines(),
            warned: false,
        };
        open(&mut wire, Instant::now() + Duration::from_secs(10)).await
    }

    #[tokio::test]
    async fn the_handshake_refuses_a_paid_login_before_any_message() {
        greeted(account()).await.unwrap();
        for paid in [
            json!({"apiProvider":"firstParty","apiKeySource":"ANTHROPIC_API_KEY"}),
            json!({"apiProvider":"bedrock"}),
            json!({}),
        ] {
            let error = greeted(paid.clone()).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{paid}");
            // `{}` is no login at all, the others are billed.
            let kind = if paid == json!({}) { "authentication_failed" } else { "billing_error" };
            assert_eq!(refusal(&error).unwrap().kind, kind, "{paid}");
        }
    }

    #[tokio::test]
    async fn needed_credits_end_the_session_under_their_own_name_and_paid_use_stays_a_billing_error() {
        let ended_by = async |line: &str| {
            let mut child = tokio::process::Command::new("/bin/sh")
                .args(["-c", r#"read -r hello; printf '%s\n' "$1"; read -r rest"#, "sh", line])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut wire = StdioWire {
                input: child.stdin.take().unwrap(),
                output: BufReader::new(child.stdout.take().unwrap()).lines(),
                warned: false,
            };
            // The frame comes in the middle of the handshake.
            let error = open(&mut wire, Instant::now() + Duration::from_secs(10)).await.unwrap_err();
            refusal(&error).unwrap()
        };
        for credits in [
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","errorCode":"credits_required"}}"#,
            r#"{"type":"result","is_error":true,"errorCode":"credits_required"}"#,
        ] {
            let why = ended_by(credits).await;
            assert_eq!(why, TurnError { kind: "credits_required", text: CREDITS_REQUIRED.into() }, "{credits}");
            assert_eq!(not_started(why.kind), CREDITS_REQUIRED);
            assert!(stops_account(why.kind) && resets(why.kind));
        }
        for paid in [
            r#"{"type":"system","subtype":"init","apiKeySource":"ANTHROPIC_API_KEY"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":true}}"#,
        ] {
            let why = ended_by(paid).await;
            assert_eq!(why, TurnError { kind: "billing_error", text: NOT_SUBSCRIPTION.into() }, "{paid}");
            assert_eq!(not_started(why.kind), NOT_SUBSCRIPTION);
            assert!(stops_account(why.kind) && !resets(why.kind));
        }
    }

    #[test]
    fn extra_usage_that_is_only_switched_on_is_no_reason_to_end() {
        let on = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":false,"overageEnabled":true}}"#;
        assert!(overage_enabled(&read_frame(on).unwrap().unwrap()));
        assert!(!overage_enabled(&json!({"type":"rate_limit_event","rate_limit_info":{"overageStatus":"rejected"}})));
    }

    #[test]
    fn an_error_is_named_by_claude_first_then_by_its_status_and_last_by_its_words() {
        let error = |name: &str, text: &str| {
            let mut seen = None;
            note_error(&mut seen, &json!({"type":"assistant","parent_tool_use_id":null,"error":name,
                "message":{"content":[{"type":"text","text":text}]}}));
            seen
        };
        let result = |more: Value| {
            let mut frame = json!({"type":"result","is_error":true,"terminal_reason":"completed"});
            frame.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            frame
        };
        for kind in KINDS {
            let found = turn_error(&result(json!({"result":"words"})), error(kind, "why")).unwrap();
            assert_eq!(found, TurnError { kind, text: "why".into() });
        }
        let kind = |more: Value, seen| turn_error(&result(more), seen).unwrap().kind;
        assert_eq!(kind(json!({"api_error_status":500}), error("rate_limit", "")), "rate_limit");
        assert_eq!(kind(json!({"api_error_status":529}), error("new_name", "")), "overloaded");
        assert_eq!(kind(json!({"errors":["billing_error: no"],"api_error_status":429}), None), "billing_error");
        assert_eq!(kind(json!({"errors":["credits_required"],"api_error_status":429}), None), "credits_required");
        assert_eq!(kind(json!({"result":"Your credit balance is too low"}), None), "billing_error");
        for (status, name) in [(401, "authentication_failed"), (429, "rate_limit"), (503, "server_error"), (404, "invalid_request")] {
            assert_eq!(kind(json!({"api_error_status":status,"result":"overloaded"}), None), name);
        }
        assert_eq!(kind(json!({"result":"You've hit your limit · resets 3pm"}), None), "rate_limit");
        assert_eq!(kind(json!({"result":"Please run /login"}), None), "authentication_failed");
        assert_eq!(turn_error(&result(json!({})), None).unwrap(), TurnError { kind: "unknown", text: "It gave no reason.".into() });

        // Stopped, or ended well after another try, is no error.
        assert_eq!(turn_error(&result(json!({"terminal_reason":"aborted_tools"})), error("server_error", "x")), None);
        assert_eq!(turn_error(&json!({"type":"result","is_error":false}), error("max_output_tokens", "x")), None);
        let mut seen = error("server_error", "x");
        note_error(&mut seen, &json!({"type":"assistant","parent_tool_use_id":"tool","error":"rate_limit"}));
        assert_eq!(seen.as_ref().unwrap().kind, "server_error", "a sub-agent's error is not that of the turn");
        note_error(&mut seen, &json!({"type":"assistant","parent_tool_use_id":null,"message":{"content":[]}}));
        assert_eq!(seen, None);
    }

    #[test]
    fn a_result_ends_only_the_turn_of_its_own_message() {
        let mine = message_uuid(SESSION, 3);
        assert_eq!(mine, message_uuid(SESSION, 3));
        assert_ne!(mine, message_uuid(SESSION, 4));
        assert_eq!((mine.len(), mine.as_bytes()[14]), (36, b'4'));
        let result = |ids: Value| {
            let mut frame = json!({"type":"result","subtype":"success","is_error":false,"result":"OK","session_id":SESSION});
            frame.as_object_mut().unwrap().extend(ids.as_object().unwrap().clone());
            event(&frame, SESSION, 3)
        };
        assert_eq!(result(json!({"user_message_uuid":mine})), Event::Completed(mine.clone()));
        assert_eq!(
            result(json!({"user_message_uuid":"other","user_message_uuids":["other",mine]})),
            Event::Completed(mine.clone())
        );
        assert_eq!(result(json!({"user_message_uuid":"other","user_message_uuids":["other"]})), Event::Ignore);
        // Without any id the turn loop decides (`names_message`).
        assert_eq!(result(json!({})), Event::Completed(mine.clone()));
        assert_eq!(result(json!({"session_id":"another"})), Event::Ignore);
        let replay = |uuid: &str, replayed: bool| {
            event(&json!({"type":"user","uuid":uuid,"isReplay":replayed,"session_id":SESSION}), SESSION, 3)
        };
        assert_eq!(replay(&mine, true), Event::Started(mine.clone()));
        assert_eq!(replay(&mine, false), Event::Ignore);
        assert_eq!(replay("other", true), Event::Ignore);
        assert!(aborted(&json!({"subtype":"error_during_execution","terminal_reason":"aborted_streaming"})));
        assert!(!aborted(&json!({"subtype":"success","terminal_reason":"completed"})));
    }
}
