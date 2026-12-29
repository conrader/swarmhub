use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn claude(root: &Path) -> Command {
    let fixture = root.join("claude");
    fs::write(
        &fixture,
        "#!/bin/sh\nprintf '%s\\n' \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = root.join("bot workspace");
    fs::create_dir_all(&workspace).unwrap();
    // A launch that the journal does not know is refused.
    if !root.join("journal").exists() {
        journal_of(root, "agent-1");
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"));
    command
        .env_clear()
        .env("HOME", root)
        .env("SWARMHUB_CLAUDE_BIN", fixture)
        .env("SWARMHUB_JOURNAL", root.join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", "0123456789abcdef0123456789abcdef")
        .current_dir(workspace)
        .args(["run-claude", "--workspace-approvals"]);
    command
}

fn launch(command: &mut Command) -> (Value, Vec<String>) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args: Vec<_> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let index = args.iter().position(|arg| arg == "--settings").unwrap();
    let settings = serde_json::from_str(&args[index + 1]).unwrap();
    (settings, args)
}

fn expect_read_only_attachments(settings: &Value, files: &Path) {
    let files = files.to_str().unwrap();
    assert_eq!(
        settings["permissions"]["additionalDirectories"],
        json!([files])
    );
    assert_eq!(
        settings["permissions"]["deny"],
        json!([format!("Edit(/{files}/**)")])
    );
    assert_eq!(settings["sandbox"]["filesystem"]["denyWrite"], json!([files]));
    assert_eq!(settings["permissions"]["allow"], json!(["mcp__swarmhub__*"]));
}

#[test]
fn claude_auto_launch_registers_the_attachment_directory_read_only() {
    let root = tempfile::tempdir().unwrap();
    let files = root.path().join(".local/state/herdr-core/default/files");
    fs::create_dir_all(files.parent().unwrap()).unwrap();
    let results = root.path().join("results");
    fs::create_dir(&results).unwrap();
    let mut command = claude(root.path());
    command
        .env("SWARMHUB_PROJECT_AUTO", "1")
        .env("SWARMHUB_RESULTS", &results);

    let (settings, args) = launch(&mut command);
    expect_read_only_attachments(&settings, &files);
    assert_eq!(&args[..2], ["--permission-mode", "auto"]);
    assert_eq!(settings["permissions"]["defaultMode"], "acceptEdits");
    assert_eq!(settings["permissions"]["denyInsteadOfPrompting"], true);
    assert_eq!(settings["sandbox"]["enabled"], true);
    assert_eq!(settings["sandbox"]["autoAllowBashIfSandboxed"], true);
    assert_eq!(
        settings["sandbox"]["filesystem"]["allowWrite"],
        json!([results])
    );
    assert!(settings["hooks"].get("PermissionRequest").is_none());
    assert_eq!(
        fs::metadata(&files).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(launch(&mut command), (settings, args));
}

#[test]
fn claude_manual_launch_uses_the_core_session_state_directory() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("core state");
    let files = state.join("herdr-core/check/files");
    fs::create_dir_all(&files).unwrap();
    let mut command = claude(root.path());
    command
        .env("XDG_STATE_HOME", state)
        .env("HC_SESSION", "check")
        .env("HC_SOCKET", root.path().join("custom.sock"))
        .env("SWARMHUB_PROJECT_AUTO", "1")
        .args(["--permission-mode", "plan"]);

    let (settings, args) = launch(&mut command);
    expect_read_only_attachments(&settings, &files);
    assert_eq!(&args[..2], ["--no-chrome", "--mcp-config"]);
    assert_eq!(args[3], "--settings");
    assert_eq!(&args[5..], ["--permission-mode", "plan"]);
    assert!(settings["permissions"].get("defaultMode").is_none());
    assert!(settings["permissions"].get("denyInsteadOfPrompting").is_none());
    assert!(settings["sandbox"].get("enabled").is_none());
    assert!(settings["hooks"].get("PermissionRequest").is_some());
}

#[test]
fn claude_does_not_trust_a_redirected_attachment_directory() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join(".local/state/herdr-core/default");
    fs::create_dir_all(&state).unwrap();
    std::os::unix::fs::symlink(root.path(), state.join("files")).unwrap();

    let (settings, _) = launch(&mut claude(root.path()));
    assert_eq!(settings["permissions"], json!({"allow": ["mcp__swarmhub__*"]}));
    assert!(settings.get("sandbox").is_none());
}

#[test]
fn every_tool_review_supersedes_project_auto_and_keeps_activity_and_preview() {
    let root = tempfile::tempdir().unwrap();
    let mut command = claude(root.path());
    command.env("SWARMHUB_PROJECT_AUTO", "1").env("SWARMHUB_REVIEW_EVERY_TOOL", "1").arg("--workspace-preview");
    let (settings, args) = launch(&mut command);
    assert_eq!(&args[..2], ["--permission-mode", "default"]);
    let hooks = settings["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap();
    assert!(hooks.iter().any(|h| h["command"].as_str().unwrap().contains("tool-activity")));
    let review = hooks.iter().find(|h| h["command"].as_str().unwrap().contains("review-claude-tool")).unwrap();
    assert_eq!(review["onFailure"], "block");
    assert!(settings["hooks"].get("PermissionRequest").is_none());
    assert!(settings["hooks"].get("Stop").is_some());
    assert!(!command.arg("--permission-mode=bypassPermissions").output().unwrap().status.success());
}

#[test]
fn claude_launch_answers_settings_notices_only_with_agreement() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".claude.json");
    let before = r#"{"userID":"dev-1","oauthAccount":{"accountUuid":"acct-1"},"projects":{}}"#;
    fs::write(&config, before).unwrap();
    launch(&mut claude(root.path()));
    assert_eq!(fs::read_to_string(&config).unwrap(), before, "nothing without agreement");

    // `service prepare` writes this agreement into the data folder (the journal's folder).
    fs::write(root.path().join("first-time.json"), r#"{"claude_notices":true}"#).unwrap();
    launch(&mut claude(root.path()));
    let value: Value = serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(value["lowerAutoWindowAskedOf"], json!(["acct-1", "dev-1"]));
    assert_eq!(value["oauthAccount"]["accountUuid"], "acct-1");
}

const KEY: &str = "0123456789abcdef0123456789abcdef";

/// The least of a journal in which `KEY` is a launch: of `agent`, and of no helper.
fn journal_of(root: &Path, agent: &str) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(root.join("journal")).unwrap();
    db.execute_batch(
        "CREATE TABLE journal(id INTEGER PRIMARY KEY, launch_key TEXT, agent TEXT, parent_bot_id TEXT);
         CREATE TABLE helpers(launch INTEGER, is_review INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE bot_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )
    .unwrap();
    db.execute("INSERT INTO journal(id,launch_key,agent) VALUES(1,?1,?2)", [KEY, agent]).unwrap();
    db
}

/// The same journal with its bots: the launch is of a bot's agent, or (with `helper`) of a helper.
fn journal_with_launch(root: &Path, helper: bool) {
    let db = journal_of(root, "jarvis-1a2b");
    db.execute_batch(
        "CREATE TABLE bots(id TEXT, name TEXT, agent_name TEXT, main INTEGER, template TEXT, model TEXT,
           instructions TEXT, projects TEXT, may_message INTEGER, takes_messages INTEGER, takes_initiative INTEGER,
           notifications INTEGER, noted_launch TEXT, read_through INTEGER, created_ms INTEGER, updated_ms INTEGER,
           removed_ms INTEGER);
         INSERT INTO bots VALUES('jarvis-id','Jarvis','jarvis-1a2b',1,'fixture','',
           '','[]',1,1,0,1,NULL,0,1,1,NULL);",
    )
    .unwrap();
    db.execute_batch(include_str!("../src/migrate-bot-sleep.sql")).unwrap();
    // What the bot read (`bots::BOT`) also selects from these two.
    db.execute_batch(
        "CREATE TABLE bot_fallback_off (bot TEXT PRIMARY KEY);
         CREATE TABLE bot_revisions (bot TEXT PRIMARY KEY, revision INTEGER NOT NULL);",
    )
    .unwrap();
    if helper {
        db.execute("INSERT INTO helpers(launch) VALUES(1)", []).unwrap();
    }
    fs::write(root.join("browser-box.json"), r#"{"enabled":true}"#).unwrap();
}

fn mcp_config(args: &[String]) -> String {
    let index = args.iter().position(|arg| arg == "--mcp-config").unwrap();
    args[index + 1].clone()
}

#[test]
fn the_main_bots_launch_has_the_browser_with_the_box_off_too() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), false);
    fs::write(root.path().join("browser-box.json"), r#"{"enabled":false}"#).unwrap();
    let (settings, args) = launch(&mut claude(root.path()));
    let config: Value = serde_json::from_str(&mcp_config(&args)).unwrap();
    assert_eq!(config["mcpServers"]["swarmhub_browser"]["args"], json!(["mcp-browser"]));
    assert!(settings["permissions"]["allow"].as_array().unwrap().contains(&json!("mcp__swarmhub_browser__*")));
    // A bot that is not the browser bot (here: no longer the main bot, and given nothing) gets none.
    rusqlite::Connection::open(root.path().join("journal")).unwrap().execute("UPDATE bots SET main=0", []).unwrap();
    let (settings, args) = launch(&mut claude(root.path()));
    assert!(!mcp_config(&args).contains("mcp-browser"));
    assert!(!settings["permissions"]["allow"].as_array().is_some_and(|a| a.contains(&json!("mcp__swarmhub_browser__*"))));
    // Given the browser by the person (Settings → Browser Box) or the main bot (`bot browser give`), it has it again.
    fs::write(root.path().join("browser-box.json"), r#"{"enabled":false,"bot":"jarvis-id"}"#).unwrap();
    let (_, args) = launch(&mut claude(root.path()));
    assert!(mcp_config(&args).contains("mcp-browser"));
}

#[test]
fn claude_launch_adds_browser_when_the_server_enabled_it() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), false);
    let (settings, args) = launch(&mut claude(root.path()));
    let config: Value = serde_json::from_str(&mcp_config(&args)).unwrap();
    assert_eq!(config["mcpServers"]["swarmhub_browser"]["args"], json!(["mcp-browser"]));
    assert!(settings["permissions"]["allow"].as_array().unwrap().contains(&json!("mcp__swarmhub_browser__*")));

    // Reviewed launches register the browser but give its calls no preapproval.
    let (settings, _) = launch(claude(root.path()).env("SWARMHUB_REVIEW_EVERY_TOOL", "1"));
    assert!(!settings["permissions"]["allow"].as_array().is_some_and(|a| a.contains(&json!("mcp__swarmhub_browser__*"))));

    // No MCP for this launch: no browser either.
    let (_, args) = launch(claude(root.path()).env("SWARMHUB_DISABLE_MCP", "1"));
    assert!(!args.iter().any(|arg| arg.contains("mcp-browser")));
}

#[test]
fn claude_launch_adds_no_browser_for_a_helper() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), true);
    let (settings, args) = launch(&mut claude(root.path()));
    assert!(!mcp_config(&args).contains("mcp-browser"));
    assert!(!settings["permissions"]["allow"].as_array().is_some_and(|a| a.contains(&json!("mcp__swarmhub_browser__*"))));
}

/// Nobody may be looking when Claude Code offers to set up auto mode, and messages wait behind that dialog.
#[test]
fn bot_and_helper_launches_turn_off_only_the_auto_mode_setup_offer() {
    for helper in [false, true] {
        for every_tool in [false, true] {
            let root = tempfile::tempdir().unwrap();
            journal_with_launch(root.path(), helper);
            let own = root.path().join(".claude/settings.json");
            fs::create_dir_all(own.parent().unwrap()).unwrap();
            let before = r#"{"skillOverrides":{"deploy":"off"},"autoMode":{"environment":["$defaults"]}}"#;
            fs::write(&own, before).unwrap();
            let mut command = claude(root.path());
            command.env("SWARMHUB_PROJECT_AUTO", "1");
            if every_tool {
                command.env("SWARMHUB_REVIEW_EVERY_TOOL", "1");
            }
            let (settings, args) = launch(&mut command);
            let case = format!("helper: {helper}, every tool: {every_tool}");
            assert_eq!(settings["skillOverrides"], json!({"auto-mode-setup": "off"}), "{case}");
            // Auto mode, its rules and the permissions are what they were, and the person's file is not written.
            let mode = if every_tool { "default" } else { "auto" };
            assert_eq!(&args[..2], ["--permission-mode", mode], "{case}");
            assert!(settings.get("autoMode").is_none(), "{case}");
            assert!(!settings["permissions"].to_string().contains("auto-mode-setup"), "{case}");
            assert_eq!(fs::read_to_string(&own).unwrap(), before, "{case}");
        }
    }
}

/// A prompt in a session nobody watches holds it, so a helper's and an auto mode bot's calls are refused instead.
#[test]
fn only_helpers_and_auto_mode_bots_are_refused_instead_of_asked() {
    for helper in [false, true] {
        for auto in [false, true] {
            for every_tool in [false, true] {
                let root = tempfile::tempdir().unwrap();
                journal_with_launch(root.path(), helper);
                let mut command = claude(root.path());
                if auto {
                    command.env("SWARMHUB_PROJECT_AUTO", "1");
                }
                if every_tool {
                    command.env("SWARMHUB_REVIEW_EVERY_TOOL", "1");
                }
                let (settings, _) = launch(&mut command);
                let case = format!("helper: {helper}, auto: {auto}, every tool: {every_tool}");
                let set = settings["permissions"].get("denyInsteadOfPrompting").and_then(Value::as_bool);
                assert_eq!(set, (!every_tool && (helper || auto)).then_some(true), "{case}");
                // The workspace's own approvals are still asked wherever they were before.
                let asks = settings["hooks"].get("PermissionRequest").is_some();
                assert_eq!(asks, !auto && !every_tool, "{case}");
            }
        }
    }
}

fn review_tool(root: &Path, tool: &str, launched_with_browser: bool) -> Value {
    use std::io::Write;
    let mut command = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"));
    command.env_clear();
    if launched_with_browser {
        command.env("SWARMHUB_BROWSER_TOOL", "1");
    }
    let mut child = command
        .env("HOME", root)
        .env("SWARMHUB_JOURNAL", root.join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .env("SWARMHUB_APPROVAL_SOCKET", root.join("no-desk.sock"))
        .arg("review-claude-tool")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let hook = json!({"hook_event_name":"PreToolUse","tool_name":tool,"tool_input":{},"cwd":"/tmp"});
    child.stdin.take().unwrap().write_all(hook.to_string().as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    serde_json::from_slice::<Value>(&output.stdout).unwrap()["hookSpecificOutput"].clone()
}

/// What the `tool-activity` hook answers to a shell call of a Claude session, or of a subagent in it.
fn shell_call(root: &Path, command: &str, subagent: bool) -> Value {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
        .env_clear()
        .env("HOME", root)
        .env("SWARMHUB_JOURNAL", root.join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .env("SWARMHUB_CLAUDE_STOP_REQUESTS", "1")
        .env("SWARMHUB_CLAUDE_CHILD_HOOKS", "1")
        .arg("tool-activity")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut hook = json!({"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"toolu_1",
        "session_id":"session-1","tool_input":{"command":command},"cwd":"/tmp"});
    if subagent {
        hook["agent_id"] = json!("agent-1");
    }
    child.stdin.take().unwrap().write_all(hook.to_string().as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn a_deletion_without_a_literal_path_is_sent_back_to_the_session_and_its_subagents() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), true);
    for subagent in [false, true] {
        let answer = shell_call(root.path(), "rm -rf \"$DIR\"", subagent);
        let answer = &answer["hookSpecificOutput"];
        assert_eq!(answer["hookEventName"], "PreToolUse");
        assert_eq!(answer["permissionDecision"], "deny", "subagent: {subagent}");
        assert_eq!(
            answer["permissionDecisionReason"],
            "Not run. Resolve the path, check it, then send one plain rm with the same target as a literal path."
        );
        // A literal path is neither allowed nor changed here: Claude Code's own check decides.
        assert_eq!(shell_call(root.path(), "rm -rf /tmp/build", subagent), json!({}));
    }
}

#[test]
fn every_tool_review_denies_browser_calls_when_the_desk_is_unreachable() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), false);
    // Even an older launch with the browser exemption in its environment must ask the desk.
    for tool in ["mcp__swarmhub_browser__browser_navigate", "Bash"] {
        assert_eq!(review_tool(root.path(), tool, true)["permissionDecision"], "deny");
    }
}

#[test]
fn claude_launch_sets_root_pid_and_capture_claude_reply_ignores_mismatched_root_pid() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let db = rusqlite::Connection::open(root.path().join("journal")).unwrap();
    db.execute_batch(
        "CREATE TABLE journal(
            id INTEGER PRIMARY KEY,
            launch_key TEXT,
            core_id TEXT DEFAULT 'core',
            address TEXT,
            created_ms INTEGER,
            agent TEXT,
            kind TEXT DEFAULT 'task',
            state TEXT DEFAULT 'sent',
            text TEXT DEFAULT '',
            detail TEXT,
            at_ms INTEGER DEFAULT 1,
            reply_for TEXT,
            event_key TEXT,
            parent_bot_id TEXT
        );
        CREATE TABLE helpers(launch INTEGER, is_review INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE bot_state(key TEXT PRIMARY KEY, value TEXT NOT NULL);
        INSERT INTO journal(id,launch_key,agent) VALUES(1,'0123456789abcdef0123456789abcdef','jarvis-1a2b');",
    )
    .unwrap();

    let pid_fixture = root.path().join("pid-claude");
    fs::write(
        &pid_fixture,
        "#!/bin/sh\nprintf '%s:%s\\n' \"$$\" \"$SWARMHUB_CLAUDE_ROOT_PID\"\n",
    )
    .unwrap();
    fs::set_permissions(&pid_fixture, fs::Permissions::from_mode(0o700)).unwrap();

    let workspace = root.path().join("bot-ws");
    fs::create_dir_all(&workspace).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SWARMHUB_CLAUDE_BIN", &pid_fixture)
        .env("SWARMHUB_JOURNAL", root.path().join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .current_dir(&workspace)
        .arg("run-claude")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run-claude failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8(out.stdout).unwrap();
    let (self_pid, root_pid) = line.trim().split_once(':').unwrap();
    assert!(!self_pid.is_empty());
    assert_eq!(
        self_pid, root_pid,
        "SWARMHUB_CLAUDE_ROOT_PID must match the exec'd claude process PID"
    );

    let payload = json!({
        "hook_event_name": "Stop",
        "last_assistant_message": "Leaked child claude -p reply"
    })
    .to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SWARMHUB_JOURNAL", root.path().join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .env("SWARMHUB_CLAUDE_ROOT_PID", "999999")
        .arg("capture-claude-reply")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let hook_out = child.wait_with_output().unwrap();
    assert!(
        hook_out.status.success(),
        "capture-claude-reply failed: {}",
        String::from_utf8_lossy(&hook_out.stderr)
    );
    let reply_count: i64 = db
        .query_row("SELECT count(*) FROM journal WHERE kind='reply'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(reply_count, 0, "mismatched child claude reply hook must be ignored");
}

#[test]
fn run_claude_sets_disable_autoupdater_and_preserves_claude_code_tmpdir() {
    let root = tempfile::tempdir().unwrap();
    journal_of(root.path(), "agent-1");
    let fixture = root.path().join("env-claude");
    fs::write(
        &fixture,
        "#!/bin/sh\nprintf '%s|%s\\n' \"$DISABLE_AUTOUPDATER\" \"$CLAUDE_CODE_TMPDIR\"\n",
    )
    .unwrap();
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = root.path().join("bot-ws");
    let helper_tmp = root.path().join("helper-tmp").join("0123456789abcdef0123456789abcdef");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&helper_tmp).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "/usr/bin:/bin")
        .env("DISABLE_AUTOUPDATER", "0")
        .env("CLAUDE_CODE_TMPDIR", &helper_tmp)
        .env("SWARMHUB_CLAUDE_BIN", &fixture)
        .env("SWARMHUB_JOURNAL", root.path().join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", "0123456789abcdef0123456789abcdef")
        .current_dir(&workspace)
        .arg("run-claude")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run-claude failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8(out.stdout).unwrap();
    let (autoupdater, tmpdir) = line.trim().split_once('|').unwrap();
    assert_eq!(autoupdater, "1");
    assert_eq!(tmpdir, helper_tmp.to_str().unwrap());
}
