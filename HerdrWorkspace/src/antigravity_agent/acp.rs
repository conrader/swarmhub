#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::structured::{Event, Protocol};

    #[test]
    fn acp_command_wires_stdio_readonly_core_files_and_policy_without_bypassing_permissions() {
        let cmd = command(std::process::Command::new("agy"), Policy::default());
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["acp", "--stdio"]);
        assert_eq!(
            cmd.get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new("BROWSER"))
                .and_then(|(_, v)| v)
                .and_then(|v| v.to_str()),
            Some("/usr/bin/true")
        );
        assert_eq!(
            selection(Some("gemini-4-neon-high"), Some("low")),
            (Some("gemini-4-neon"), Some("low"))
        );

        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().join("core-files");
        std::fs::create_dir_all(&files).unwrap();
        let expected_paths = crate::service::safe_core_files_paths(&files);
        assert!(!expected_paths.is_empty());

        let policy = Policy {
            core_files: Some(&files),
            auto_mode: true,
            workspace_approvals: true,
            ..Policy::default()
        };
        let cmd = command(std::process::Command::new("agy"), policy);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args[0], "acp");
        assert_eq!(args[1], "--stdio");
        assert!(!args.iter().any(|a| a == "--dangerously-skip-permissions"));
        for p in &expected_paths {
            assert!(args.windows(2).any(|w| w[0] == "--add-dir" && w[1] == *p));
        }
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(envs.get(super::super::ACP_ENV).map(String::as_str), Some("1"));
        assert_eq!(envs.get(AUTO_MODE_ENV).map(String::as_str), Some("1"));
        let review = command(std::process::Command::new("agy"), Policy { review: true, ..policy });
        assert!(review.get_envs().any(|(k, v)| k == AUTO_MODE_ENV && v == Some(std::ffi::OsStr::new("0"))));
        assert_eq!(envs.get(WORKSPACE_APPROVALS_ENV).map(String::as_str), Some("1"));
    }

    #[test]
    fn acp_wires_swarmhub_mcp_servers_and_session_env_while_preserving_oauth_guards() {
        let journal = Path::new("/tmp/workspace/journal.sqlite");
        let servers = mcp_servers(
            "/opt/bin/swarmhub-herdr",
            journal,
            "launch-key-1",
            Some("/tmp/spool"),
            true,
        );
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0]["name"], "swarmhub");
        assert_eq!(servers[0]["command"], "/opt/bin/swarmhub-herdr");
        assert_eq!(servers[0]["args"], json!(["mcp"]));
        assert_eq!(
            servers[0]["env"],
            json!([
                {"name": "SWARMHUB_JOURNAL", "value": "/tmp/workspace/journal.sqlite"},
                {"name": "SWARMHUB_LAUNCH_KEY", "value": "launch-key-1"},
                {"name": crate::helpers::SPOOL_ENV, "value": "/tmp/spool"},
            ])
        );
        assert_eq!(servers[1]["name"], crate::browser_box::SERVER);
        assert_eq!(servers[1]["args"], json!(["mcp-browser"]));
        assert!(mcp_servers("", journal, "k", None, false).is_empty());
        assert!(mcp_servers("/bin/x", journal, "", None, false).is_empty());

        let open_frame = Protocol::Acp.open_with_mcp(2, "/tmp/work", None, &servers);
        assert_eq!(open_frame["method"], "session/new");
        assert_eq!(open_frame["params"]["mcpServers"], Value::Array(servers.clone()));

        let policy = Policy {
            mcp_servers: &servers,
            session_env: Some((journal, "launch-key-1")),
            helper_spool: Some("/tmp/spool"),
            ..Policy::default()
        };
        let cmd = command(std::process::Command::new("agy"), policy);
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(envs.get("BROWSER").map(String::as_str), Some("/usr/bin/true"));
        assert_eq!(
            envs.get("SWARMHUB_JOURNAL").map(String::as_str),
            Some("/tmp/workspace/journal.sqlite")
        );
        assert_eq!(
            envs.get("SWARMHUB_LAUNCH_KEY").map(String::as_str),
            Some("launch-key-1")
        );
        assert_eq!(
            envs.get(crate::helpers::SPOOL_ENV).map(String::as_str),
            Some("/tmp/spool")
        );
    }

    #[test]
    fn a_program_that_ends_instead_of_opening_a_session_leaves_its_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal.sqlite");
        let refused = launch(std::process::Command::new("false"), &journal, "key", None, Policy::default())
            .unwrap_err()
            .to_string();
        assert!(refused.starts_with("Antigravity ended before it opened a session (exit status: 1)"), "{refused}");
    }

    struct Fixture(Vec<Value>, std::collections::VecDeque<Value>);
    impl Wire for Fixture {
        async fn send(&mut self, frame: Value) -> io::Result<()> {
            self.0.push(frame);
            Ok(())
        }
        async fn recv(&mut self) -> io::Result<Value> {
            Ok(self.1.pop_front().unwrap())
        }
    }

    #[tokio::test]
    async fn acp_config_disposable_contract() {
        let model = "gemini-4-hydrogen";
        let options = |m: &str, level: &str| {
            json!({"configOptions":[
                {"id":"model","currentValue":m,"options":[{"value":model}]},
                {"id":"thought_level","currentValue":level,"options":[{"value":"low"},{"value":"high"}]}
            ]})
        };
        for (reply, ok) in [
            (json!({"id":4,"result":options(model,"low")}), true),
            (json!({"id":4,"result":options(model,"high")}), false),
            (json!({"id":4,"result":options("other","low")}), false),
            (json!({"id":4,"error":{"code":-32602}}), false),
            (json!({"id":4,"result":{}}), false),
        ] {
            let mut wire = Fixture(
                vec![],
                [json!({"id":3,"result":options(model,"high")}), reply].into(),
            );
            let initial = json!({"configOptions":[{"id":"model","options":[{"value":model}]}]});
            assert_eq!(
                configure(&mut wire, "s", initial, Some("gemini-4-hydrogen-low"), None)
                    .await
                    .is_ok(),
                ok
            );
            assert_eq!(
                wire.0,
                [
                    json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"s","configId":"model","value":model}}),
                    json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"s","configId":"thought_level","value":"low"}}),
                ]
            );
        }
        let mut wire = Fixture(vec![], Default::default());
        assert!(
            configure(
                &mut wire,
                "s",
                options(model, "high"),
                Some("unknown"),
                None
            )
            .await
            .is_err()
        );
        assert!(wire.0.is_empty());
    }

    #[test]
    fn acp_disposable_contract() {
        let p = Protocol::Acp;
        assert_eq!(
            p.open(2, "/tmp", None),
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}})
        );
        for id in 3..1003 {
            let frame = p.prompt(id, "session", "file\n/tmp/a");
            assert_eq!(frame["params"]["sessionId"], "session");
            assert_eq!(frame["params"]["prompt"][0]["text"], "file\n/tmp/a");
            let update = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}});
            assert_eq!(p.event(&update, "other", id), Event::Ignore);
            assert_eq!(
                p.event(&update, "session", id),
                Event::Started(id.to_string())
            );
            let end = json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}});
            assert_eq!(p.event(&end, "session", id + 1), Event::Ignore);
            assert_eq!(
                p.event(&end, "session", id),
                Event::Completed(id.to_string())
            );
        }
        let denied = p.deny(&json!({"id":7,"method":"session/request_permission"}));
        assert_eq!(denied["result"]["outcome"]["outcome"], "cancelled");
        assert_eq!(
            p.cancel(8, "s", "t"),
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
        );
        assert_eq!(
            p.event(&json!({"jsonrpc":"2.0","id":9,"error":{"code":-1}}), "s", 9),
            Event::Failed
        );
    }
}

use crate::dispatch::structured::{self, Protocol, Wire};
use serde_json::{Value, json};
use std::{io, path::Path, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout},
};

struct StdioWire {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}
impl Wire for StdioWire {
    async fn send(&mut self, frame: Value) -> io::Result<()> {
        self.input.write_all(format!("{frame}\n").as_bytes()).await
    }
    async fn recv(&mut self) -> io::Result<Value> {
        let line = self
            .output
            .next_line()
            .await?
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        Ok(serde_json::from_str(&line)?)
    }
}
pub(super) const AUTO_MODE_ENV: &str = "SWARMHUB_ACP_AUTO_MODE";
pub(super) const WORKSPACE_APPROVALS_ENV: &str = "SWARMHUB_ACP_WORKSPACE_APPROVALS";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Policy<'a> {
    /// A review only reads. Every permission request is refused, whatever the other fields say.
    pub review: bool,
    /// The home that replaces the account's own for this launch.
    pub private_home: Option<&'a Path>,
    pub core_files: Option<&'a Path>,
    pub auto_mode: bool,
    pub workspace_approvals: bool,
    pub mcp_servers: &'a [Value],
    pub session_env: Option<(&'a Path, &'a str)>,
    pub helper_spool: Option<&'a str>,
}

pub(super) fn mcp_servers(
    exe: &str,
    journal: &Path,
    key: &str,
    spool: Option<&str>,
    browser: bool,
) -> Vec<Value> {
    let Some(journal_str) = journal.to_str().filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    if exe.is_empty() || key.is_empty() {
        return Vec::new();
    }
    let mut swarmhub_env = vec![
        json!({"name": "SWARMHUB_JOURNAL", "value": journal_str}),
        json!({"name": "SWARMHUB_LAUNCH_KEY", "value": key}),
    ];
    if let Some(spool) = spool.filter(|s| !s.is_empty()) {
        swarmhub_env.push(json!({"name": crate::helpers::SPOOL_ENV, "value": spool}));
    }
    let mut servers = vec![json!({
        "name": "swarmhub",
        "command": exe,
        "args": ["mcp"],
        "env": swarmhub_env,
    })];
    if browser {
        servers.push(json!({
            "name": crate::browser_box::SERVER,
            "command": exe,
            "args": ["mcp-browser"],
            "env": [
                {"name": "SWARMHUB_JOURNAL", "value": journal_str},
                {"name": "SWARMHUB_LAUNCH_KEY", "value": key},
            ],
        }));
    }
    servers
}

pub(super) fn command(mut cmd: std::process::Command, policy: Policy<'_>) -> std::process::Command {
    cmd.args(["acp", "--stdio"]).env("BROWSER", "/usr/bin/true").env(super::ACP_ENV, "1");
    // Expose SwarmHub's core_files_directory read-only via --add-dir; writes under it are
    // fail-closed denied in dispatch::structured::respond_request. Never pass
    // --dangerously-skip-permissions so ACP permission checks stay enforced.
    if let Some(dir) = policy.core_files {
        for path in crate::service::safe_core_files_paths(dir) {
            cmd.args(["--add-dir", &path]);
        }
    }
    if let Some((journal, key)) = policy.session_env {
        cmd.env("SWARMHUB_JOURNAL", journal)
            .env("SWARMHUB_LAUNCH_KEY", key);
    } else {
        cmd.env_remove("SWARMHUB_JOURNAL")
            .env_remove("SWARMHUB_LAUNCH_KEY");
    }
    if let Some(spool) = policy.helper_spool.filter(|s| !s.is_empty()) {
        cmd.env(crate::helpers::SPOOL_ENV, spool);
    } else {
        cmd.env_remove(crate::helpers::SPOOL_ENV);
    }
    cmd.env(AUTO_MODE_ENV, if policy.auto_mode && !policy.review { "1" } else { "0" })
        .env(
            WORKSPACE_APPROVALS_ENV,
            if policy.workspace_approvals { "1" } else { "0" },
        );
    cmd
}

fn selection<'a>(
    model: Option<&'a str>,
    effort: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    if let Some((base, tier @ ("low" | "medium" | "high" | "xhigh"))) =
        model.and_then(|id| id.rsplit_once('-'))
    {
        return (Some(base), effort.or(Some(tier)));
    }
    (model, effort)
}

fn option<'a>(result: &'a Value, key: &str) -> io::Result<&'a Value> {
    result["configOptions"]
        .as_array()
        .and_then(|options| options.iter().find(|c| c["id"] == key))
        .ok_or_else(|| io::Error::other(format!("Missing ACP option {key}")))
}

async fn configure(
    wire: &mut impl Wire,
    session: &str,
    mut result: Value,
    model: Option<&str>,
    effort: Option<&str>,
) -> io::Result<()> {
    let (model, effort) = selection(model, effort);
    for (id, key, value) in [(3, "model", model), (4, "thought_level", effort)] {
        let Some(value) = value else { continue };
        if !option(&result, key)?["options"]
            .as_array()
            .is_some_and(|choices| choices.iter().any(|c| c["value"] == value))
        {
            return Err(io::Error::other(format!("Unsupported ACP {key}")));
        }
        result = structured::request(
            wire,
            Protocol::Acp,
            json!({
                "jsonrpc":"2.0", "id":id, "method":"session/set_config_option",
                "params":{"sessionId":session,"configId":key,"value":value}
            }),
        )
        .await?;
        // Changing the model can replace the effort options, and the final
        // response must still confirm the selected model.
        if let Some(model) = model
            && option(&result, "model")?["currentValue"] != model
        {
            return Err(io::Error::other("ACP did not apply model"));
        }
        if key == "thought_level" && option(&result, key)?["currentValue"] != value {
            return Err(io::Error::other(format!("ACP did not apply {key}")));
        }
    }
    Ok(())
}

/// Opens the session and sets its model, all before `deadline`. Returns the id of the session.
async fn open(
    wire: &mut impl Wire,
    servers: &[Value],
    model: Option<&str>,
    effort: Option<&str>,
    deadline: tokio::time::Instant,
) -> Result<String, super::Error> {
    let cwd = std::env::current_dir()?;
    let result = structured::open_session_with_mcp(
        wire,
        Protocol::Acp,
        cwd.to_str().ok_or("Invalid folder")?,
        None,
        servers,
        deadline,
    )
    .await?;
    let session = result["sessionId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("ACP did not bind a session")?
        .to_owned();
    tokio::time::timeout_at(deadline, configure(wire, &session, result, model, effort)).await??;
    if tokio::time::Instant::now() >= deadline {
        return Err(io::Error::from(io::ErrorKind::TimedOut).into());
    }
    Ok(session)
}

/// Why no session was opened. A program that ended says more than the pipe that it closed.
async fn not_opened(child: &mut tokio::process::Child, error: super::Error) -> super::Error {
    match tokio::time::timeout(std::time::Duration::from_millis(500), child.wait()).await {
        Ok(Ok(status)) => format!("Antigravity ended before it opened a session ({status}): {error}").into(),
        _ => error,
    }
}

pub(super) fn launch(
    cmd: std::process::Command,
    path: &Path,
    key: &str,
    model: Option<&str>,
    policy: Policy<'_>,
) -> Result<(), super::Error> {
    let raw = std::env::var_os(crate::runtimes::EFFORT_ENV).filter(|v| !v.is_empty());
    let effort = raw
        .as_ref()
        .map(|v| match v.to_str() {
            Some(level @ ("low" | "medium" | "high" | "xhigh")) => Ok(level),
            _ => Err("Invalid ACP effort"),
        })
        .transpose()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let deadline = tokio::time::Instant::now() + structured::START_TIMEOUT;
            let mut child = tokio::process::Command::from(command(cmd, policy))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let mut wire = StdioWire {
                input: child.stdin.take().unwrap(),
                output: BufReader::new(child.stdout.take().unwrap()).lines(),
            };
            let session = match open(&mut wire, policy.mcp_servers, model, effort, deadline).await {
                Ok(session) => session,
                Err(error) => return Err(not_opened(&mut child, error).await),
            };
            structured::serve_with_acp_policy(
                wire,
                Protocol::Acp,
                path,
                key,
                &session,
                policy.mcp_servers,
                policy.auto_mode,
                policy.review,
                policy.private_home,
            )
            .await
        })
}

pub(super) fn matches_session(
    db: &rusqlite::Connection,
    key: &str,
    id: &str,
) -> rusqlite::Result<bool> {
    db.query_row("SELECT NOT EXISTS(SELECT 1 FROM structured_launches WHERE launch_key=?1 AND provider_session IS NOT ?2)",
        rusqlite::params![key,id],|row|row.get(0))
}

#[tokio::test]
async fn disposable_stdio_denies_permission_while_waiting_for_new_session() {
    // The fixture only sees a private pipe, never the terminal's stdin.
    let script = r#"
        read -r open
        printf '%s\n' '{"jsonrpc":"2.0","id":9,"method":"session/request_permission","params":{"sessionId":"s"}}'
        read -r answer
        case "$answer" in *cancelled*) ;; *) exit 1 ;; esac
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}'
    "#;
    let mut child = tokio::process::Command::new("/bin/sh")
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut wire = StdioWire {
        input: child.stdin.take().unwrap(),
        output: BufReader::new(child.stdout.take().unwrap()).lines(),
    };
    let p = Protocol::Acp;
    let reply = structured::request(&mut wire, p, p.open(2, "/tmp", None))
        .await
        .unwrap();
    assert_eq!(reply["sessionId"], "s");
    assert!(child.wait().await.unwrap().success());
}
