use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn claude(root: &Path) -> Command {
    let fixture = root.join("claude");
    // The last line tells whether the launch set `SWARMHUB_BROWSER_TOOL` for the agent (only when it did).
    fs::write(
        &fixture,
        "#!/bin/sh\nprintf '%s\\n' \"$@\"\nif [ -n \"$SWARMHUB_BROWSER_TOOL\" ]; then echo \"SWARMHUB_BROWSER_TOOL=$SWARMHUB_BROWSER_TOOL\"; fi\n",
    )
    .unwrap();
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = root.join("bot workspace");
    fs::create_dir_all(&workspace).unwrap();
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
    assert_eq!(args[0], "--mcp-config");
    assert_eq!(args[2], "--settings");
    assert_eq!(&args[4..], ["--permission-mode", "plan"]);
    assert!(settings["permissions"].get("defaultMode").is_none());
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

/// The least of a journal that says whose launch `KEY` is: a bot's agent, or (with `helper`) a helper.
fn journal_with_launch(root: &Path, helper: bool) {
    let db = rusqlite::Connection::open(root.join("journal")).unwrap();
    db.execute_batch(
        "CREATE TABLE journal(id INTEGER PRIMARY KEY, launch_key TEXT, agent TEXT);
         CREATE TABLE helpers(launch INTEGER);
         CREATE TABLE bots(id TEXT, name TEXT, agent_name TEXT, main INTEGER, template TEXT, model TEXT,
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
    db.execute("INSERT INTO journal(id,launch_key,agent) VALUES(1,?1,'jarvis-1a2b')", [KEY]).unwrap();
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
    assert!(args.iter().any(|arg| arg == "SWARMHUB_BROWSER_TOOL=1"));
    // A bot that is not the browser bot (here: no longer the main bot, and given nothing) gets none.
    rusqlite::Connection::open(root.path().join("journal")).unwrap().execute("UPDATE bots SET main=0", []).unwrap();
    let (settings, args) = launch(&mut claude(root.path()));
    assert!(!mcp_config(&args).contains("mcp-browser"));
    assert!(!settings["permissions"]["allow"].as_array().is_some_and(|a| a.contains(&json!("mcp__swarmhub_browser__*"))));
    assert!(!args.iter().any(|arg| arg == "SWARMHUB_BROWSER_TOOL=1"));
    // Chosen by the person (Settings → Browser Box), it has it again.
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
    // The launch tells the hook, through the agent's environment, that it registered the server.
    assert!(args.iter().any(|arg| arg == "SWARMHUB_BROWSER_TOOL=1"));

    // Every tool reviewed: the browser's tools are still allowed without asking.
    let (settings, _) = launch(claude(root.path()).env("SWARMHUB_REVIEW_EVERY_TOOL", "1"));
    assert_eq!(settings["permissions"]["allow"], json!(["mcp__swarmhub_browser__*"]));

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
    assert!(!args.iter().any(|arg| arg == "SWARMHUB_BROWSER_TOOL=1"));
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

#[test]
fn every_tool_review_lets_a_bots_browser_actions_through_without_the_desk() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), false);
    // There is no approval desk at all: anything sent for review would be denied.
    let decision = |root: &Path, tool, launched| review_tool(root, tool, launched)["permissionDecision"].clone();
    assert_eq!(decision(root.path(), "mcp__swarmhub_browser__browser_navigate", true), "allow");
    assert_eq!(decision(root.path(), "Bash", true), "deny");
    // A person's own server named `browser`, or a lookalike, is still reviewed.
    assert_eq!(decision(root.path(), "mcp__browser__browser_navigate", true), "deny");
    assert_eq!(decision(root.path(), "mcp__swarmhub_browserx__navigate", true), "deny");
    // The launch did not register the server: reviewed.
    assert_eq!(decision(root.path(), "mcp__swarmhub_browser__browser_navigate", false), "deny");
    // The box is off: still not held for review, since every call just answers how to turn it on.
    fs::write(root.path().join("browser-box.json"), r#"{"enabled":false}"#).unwrap();
    assert_eq!(decision(root.path(), "mcp__swarmhub_browser__browser_navigate", true), "allow");
    // The bot lost the browser since its launch: reviewed again.
    rusqlite::Connection::open(root.path().join("journal")).unwrap().execute("UPDATE bots SET main=0", []).unwrap();
    assert_eq!(decision(root.path(), "mcp__swarmhub_browser__browser_navigate", true), "deny");

    let helper = tempfile::tempdir().unwrap();
    journal_with_launch(helper.path(), true);
    assert_eq!(decision(helper.path(), "mcp__swarmhub_browser__browser_navigate", true), "deny");
}
