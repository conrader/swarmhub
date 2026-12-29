//! Claude Code over stream-json pipes (`claude -p`), for sessions pinned to `Protocol::Claude`. The wrapper is the
//! only writer of its input. A `result` frame ends a turn and is never saved as a reply: the Stop hook saves it, as in
//! a terminal, so each reply is stored once.
//!
//! These sessions run on the login of a Claude subscription only. Whatever would be billed per use ends the session.
use super::CLAUDE_ROOT_PID_ENV;
use crate::dispatch::structured::{self, Event, Protocol, Wire};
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

/// What Claude Code says about billing later on. An unknown or missing answer counts as paid.
fn billed_per_use(frame: &Value) -> bool {
    match frame["type"].as_str() {
        Some("system") => frame["subtype"] == "init" && frame["apiKeySource"] != "none",
        Some("rate_limit_event") => frame["rate_limit_info"]["isUsingOverage"] == true,
        _ => false,
    }
}

fn refuse_billing() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, NOT_SUBSCRIPTION)
}

/// `None` for a line that is no frame.
fn read_frame(line: &str) -> io::Result<Option<Value>> {
    let Some(frame) = serde_json::from_str::<Value>(line).ok().filter(Value::is_object) else {
        return Ok(None);
    };
    if billed_per_use(&frame) {
        return Err(refuse_billing());
    }
    Ok(Some(frame))
}

struct StdioWire {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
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
                    if !on_subscription(&frame["response"]["response"]["account"]) {
                        return Err(refuse_billing());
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
pub(super) fn args(session: &str) -> [&str; 9] {
    [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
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
    for name in crate::ai_accounts::claude_billing_variables() {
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
            };
            open(&mut wire, deadline).await?;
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
        for name in crate::ai_accounts::claude_billing_variables() {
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
        }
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
