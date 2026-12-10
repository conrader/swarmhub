use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

const KEY: &str = "0123456789abcdef0123456789abcdef";
const CONVERSATION: &str = "00000000-0000-0000-0000-000000000001";

fn fixture_agy(root: &Path) -> std::path::PathBuf {
    let fixture = root.join("fake-agy");
    fs::write(
        &fixture,
        "#!/bin/sh\n\
         printf 'WORKSPACE=%s\\n' \"$SWARMHUB_ANTIGRAVITY_WORKSPACE\"\n\
         printf 'HELPER=%s\\n' \"$SWARMHUB_ANTIGRAVITY_HELPER\"\n\
         printf 'HOOK_EXE=%s\\n' \"$SWARMHUB_ANTIGRAVITY_HOOK_EXE\"\n\
         printf 'ARGS_START\\n'\n\
         for arg in \"$@\"; do printf '%s\\n' \"$arg\"; done\n",
    )
    .unwrap();
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o700)).unwrap();
    fixture
}

fn journal_with_launch(root: &Path, helper: bool) {
    let db = rusqlite::Connection::open(root.join("journal")).unwrap();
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
            usage_thread TEXT,
            session_usage TEXT,
            codex_session_model TEXT,
            launch_runtime TEXT DEFAULT '{}',
            launch_template TEXT DEFAULT 'swarmhub-antigravity'
        );
        CREATE UNIQUE INDEX journal_reply_event ON journal(reply_for, event_key) WHERE event_key IS NOT NULL;
        CREATE TABLE helpers(launch INTEGER);
        CREATE TABLE bot_state(key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE antigravity_terminals(launch INTEGER PRIMARY KEY, tty TEXT);
        CREATE TABLE antigravity_sessions(launch INTEGER PRIMARY KEY, conversation TEXT);
        CREATE TABLE antigravity_dispatches(
            task INTEGER PRIMARY KEY,
            launch TEXT,
            conversation TEXT,
            dispatched_ms INTEGER,
            after_step INTEGER,
            prompt_hash TEXT
        );
        CREATE TABLE task_reply_receipts(task INTEGER PRIMARY KEY, reply INTEGER);",
    )
    .unwrap();
    db.execute_batch(include_str!("../src/migrate-reply-to.sql"))
        .unwrap();
    db.execute(
        "INSERT INTO journal(id,launch_key,agent) VALUES(1,?1,'easy-1-t1')",
        [KEY],
    )
    .unwrap();
    if helper {
        db.execute("INSERT INTO helpers(launch) VALUES(1)", [])
            .unwrap();
    }
}

fn run_antigravity(root: &Path, cwd: &Path) -> Command {
    let fixture = fixture_agy(root);
    let mut command = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"));
    command
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .env("SWARMHUB_ANTIGRAVITY_BIN", fixture)
        .env("SWARMHUB_JOURNAL", root.join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .env("SWARMHUB_LAUNCH_MODEL", "antigravity:gemini-4-neon-high")
        .env("SWARMHUB_PROJECT_AUTO", "1")
        .current_dir(cwd)
        .arg("run-antigravity");
    command
}

struct LaunchOutput {
    workspace: String,
    helper: String,
    hook_exe: String,
    args: Vec<String>,
    settings: Value,
}

fn parse_launch(output: std::process::Output) -> LaunchOutput {
    assert!(
        output.status.success(),
        "run-antigravity failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut lines = stdout.lines();
    let workspace = lines
        .next()
        .unwrap()
        .strip_prefix("WORKSPACE=")
        .unwrap()
        .to_owned();
    let helper = lines
        .next()
        .unwrap()
        .strip_prefix("HELPER=")
        .unwrap()
        .to_owned();
    let hook_exe = lines
        .next()
        .unwrap()
        .strip_prefix("HOOK_EXE=")
        .unwrap()
        .to_owned();
    assert_eq!(lines.next(), Some("ARGS_START"));
    let args: Vec<String> = lines.map(str::to_owned).collect();
    let idx = args.iter().position(|a| a == "--settings").unwrap();
    let settings = serde_json::from_str(&args[idx + 1]).unwrap();
    LaunchOutput {
        workspace,
        helper,
        hook_exe,
        args,
        settings,
    }
}

#[test]
fn non_helper_launch_still_requires_bot_workspace_marker() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), false);
    let plain = root.path().join("swarmhub-agents");
    fs::create_dir_all(&plain).unwrap();

    let output = run_antigravity(root.path(), &plain).output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Antigravity needs a SwarmHub bot workspace."),
        "unexpected stderr: {stderr}"
    );
    assert!(!root.path().join(".gemini/config/hooks.json").exists());
}

#[test]
fn helper_launches_work_in_default_here_and_worktree_dirs_without_polluting_cwd() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), true);

    // Pre-existing user global hook must be preserved.
    let global_dir = root.path().join(".gemini/config");
    fs::create_dir_all(&global_dir).unwrap();
    fs::write(
        global_dir.join("hooks.json"),
        r#"{"user-hook":{"Stop":[{"type":"command","command":"echo hi"}]}}"#,
    )
    .unwrap();

    for label in ["default-agents-root", "here-project", "worktree-repo"] {
        let dir = root.path().join(label);
        fs::create_dir_all(&dir).unwrap();

        let launched = parse_launch(run_antigravity(root.path(), &dir).output().unwrap());
        assert_eq!(launched.workspace, dir.to_str().unwrap());
        assert_eq!(launched.helper, "1");
        assert_eq!(launched.hook_exe, env!("CARGO_BIN_EXE_swarmhub-herdr"));
        assert!(
            launched
                .args
                .windows(2)
                .any(|pair| pair == ["--model", "gemini-4-neon-high"]),
            "expected model flag in {:?}",
            launched.args
        );
        let trusted = launched.settings["trustedWorkspaces"].as_array().unwrap();
        assert!(
            trusted.iter().any(|v| v == dir.to_str().unwrap()),
            "expected {label} in trustedWorkspaces: {trusted:?}"
        );
        assert_eq!(launched.settings["allowNonWorkspaceAccess"], true);
        assert_eq!(launched.settings["artifactReviewPolicy"], "always-proceed");
        assert!(
            !dir.join(".agents").exists(),
            "{label} must not gain a .agents directory"
        );
        assert!(
            !dir.join(".swarmhub-workspace").exists(),
            "{label} must not gain a .swarmhub-workspace marker"
        );
    }

    let hooks: Value =
        serde_json::from_str(&fs::read_to_string(global_dir.join("hooks.json")).unwrap()).unwrap();
    assert!(hooks.get("user-hook").is_some());
    assert!(hooks.get("swarmhub-helper-reply").is_some());
}

#[test]
fn review_helper_runs_in_sanitized_dir_without_auto_permissions() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), true);
    let review_dir = root.path().join("reviews/review-123");
    fs::create_dir_all(&review_dir).unwrap();

    let mut cmd = run_antigravity(root.path(), &review_dir);
    cmd.env("SWARMHUB_PROJECT_AUTO", "");
    let launched = parse_launch(cmd.output().unwrap());
    assert_eq!(launched.helper, "1");
    assert!(launched.settings.get("allowNonWorkspaceAccess").is_none());
    assert!(!launched.args.iter().any(|a| a == "--dangerously-skip-permissions"));
    assert!(!review_dir.join(".agents").exists());

    // When registered as a --review helper in bot_state, launch fail-closed read-only without prompts.
    let db = rusqlite::Connection::open(root.path().join("journal")).unwrap();
    db.execute("INSERT INTO bot_state(key,value) VALUES (?1,'1')", [format!("review_helper:{KEY}")]).unwrap();
    db.execute("INSERT INTO bot_state(key,value) VALUES (?1,'fp')", [format!("review_check:{KEY}")]).unwrap();
    db.execute("INSERT INTO bot_state(key,value) VALUES (?1,?2)", [format!("review_dir:{KEY}"), review_dir.to_string_lossy().into_owned()]).unwrap();
    let mut review_cmd = run_antigravity(root.path(), &review_dir);
    review_cmd.env("SWARMHUB_PROJECT_AUTO", "");
    let review_launched = parse_launch(review_cmd.output().unwrap());
    assert_eq!(review_launched.settings["allowNonWorkspaceAccess"], false);
    assert_eq!(review_launched.settings["artifactReviewPolicy"], "always-proceed");
    assert_eq!(review_launched.settings["toolPermission"], "request-review");
    assert_eq!(review_launched.settings["permissions"]["allow"], json!(["read_file(*)"]));
    assert!(review_launched.settings["permissions"]["deny"].as_array().unwrap().iter().any(|v| v == "command(*)"));
    assert!(!review_launched.args.iter().any(|a| a == "--dangerously-skip-permissions"));
}

#[test]
fn helper_in_bot_workspace_preserves_parent_browser_plugin_and_hooks() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), true);
    let parent_ws = root.path().join("parent-bot");
    let browser_plugin = parent_ws.join(".agents/plugins/swarmhub");
    fs::create_dir_all(&browser_plugin).unwrap();
    fs::write(parent_ws.join(".swarmhub-workspace"), b"").unwrap();
    let parent_hooks = r#"{"swarmhub-chat-reply":{"Stop":[{"type":"command","command":"parent-hook"}]}}"#;
    fs::write(parent_ws.join(".agents/hooks.json"), parent_hooks).unwrap();
    fs::write(
        browser_plugin.join("plugin.json"),
        r#"{"name":"swarmhub","version":"1.0.0","description":"SwarmHub: this bot's own browser (Browser Box)."}"#,
    )
    .unwrap();
    fs::write(
        browser_plugin.join("mcp_config.json"),
        r#"{"mcpServers":{"browser":{"command":"/opt/swarmhub-herdr","args":["mcp-browser"]}}}"#,
    )
    .unwrap();

    let launched = parse_launch(run_antigravity(root.path(), &parent_ws).output().unwrap());
    assert_eq!(launched.helper, "1");
    assert!(
        browser_plugin.join("mcp_config.json").is_file(),
        "helper --here inside a bot workspace must never delete the parent's browser plugin"
    );
    assert_eq!(
        fs::read_to_string(parent_ws.join(".agents/hooks.json")).unwrap(),
        parent_hooks,
        "helper --here must not overwrite the parent bot's workspace hooks.json"
    );
}

#[test]
fn normal_bot_launch_strips_helper_env_and_uses_workspace_hook() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), false);
    let bot_ws = root.path().join("bot-ws");
    fs::create_dir_all(&bot_ws).unwrap();
    fs::write(bot_ws.join(".swarmhub-workspace"), b"").unwrap();

    let mut cmd = run_antigravity(root.path(), &bot_ws);
    cmd.env("SWARMHUB_ANTIGRAVITY_HELPER", "1")
        .env("SWARMHUB_ANTIGRAVITY_HOOK_EXE", "/stale/binary");
    let launched = parse_launch(cmd.output().unwrap());
    assert_eq!(launched.helper, "");
    assert_eq!(launched.hook_exe, "");
    assert!(bot_ws.join(".agents/hooks.json").is_file());
    assert!(!root.path().join(".gemini/config/hooks.json").exists());
}

#[test]
fn global_helper_hook_command_is_noop_outside_helpers_and_captures_helper_replies() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), true);
    let project_dir = root.path().join("project with spaces");
    fs::create_dir_all(&project_dir).unwrap();

    let launched = parse_launch(run_antigravity(root.path(), &project_dir).output().unwrap());
    let hooks_path = root.path().join(".gemini/config/hooks.json");
    let hooks: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    let session_cmd = hooks["swarmhub-helper-reply"]["UserPromptSubmit"][0]["command"]
        .as_str()
        .unwrap();
    let stop_cmd = hooks["swarmhub-helper-reply"]["Stop"][0]["command"]
        .as_str()
        .unwrap();

    // Non-helper / standalone agy session: prints `{}` and does not touch the journal.
    for cmd in [session_cmd, stop_cmd] {
        let noop = Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(noop.status.success());
        assert_eq!(String::from_utf8(noop.stdout).unwrap().trim(), "{}");
    }

    // Helper session: UserPromptSubmit invokes swarmhub-herdr antigravity-session and binds the conversation.
    let session_payload = json!({
        "conversationId": CONVERSATION,
        "workspacePaths": [&project_dir],
        "prompt": "Say ok"
    })
    .to_string();
    let mut session_child = Command::new("/bin/sh")
        .arg("-c")
        .arg(session_cmd)
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SWARMHUB_JOURNAL", root.path().join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .env("SWARMHUB_ANTIGRAVITY_WORKSPACE", &launched.workspace)
        .env("SWARMHUB_ANTIGRAVITY_HELPER", &launched.helper)
        .env("SWARMHUB_ANTIGRAVITY_HOOK_EXE", &launched.hook_exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    session_child
        .stdin
        .take()
        .unwrap()
        .write_all(session_payload.as_bytes())
        .unwrap();
    let session_out = session_child.wait_with_output().unwrap();
    assert!(
        session_out.status.success(),
        "session hook failed: {}",
        String::from_utf8_lossy(&session_out.stderr)
    );
    assert_eq!(String::from_utf8(session_out.stdout).unwrap().trim(), "{}");
    let bound: String = rusqlite::Connection::open(root.path().join("journal"))
        .unwrap()
        .query_row("SELECT conversation FROM antigravity_sessions WHERE launch=1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bound, CONVERSATION);

    // Helper session: Stop invokes swarmhub-herdr antigravity-reply and saves the reply.
    let logs = root
        .path()
        .join(".gemini/antigravity-cli/brain")
        .join(CONVERSATION)
        .join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let transcript = logs.join("transcript.jsonl");
    fs::write(
        &transcript,
        concat!(
            r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","step_index":0,"created_at":"2026-12-06T23:50:00Z","content":"Say ok"}"#,
            "\n",
            r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":1,"content":"Smoke OK from helper"}"#,
            "\n"
        ),
    )
    .unwrap();
    let payload = json!({
        "conversationId": CONVERSATION,
        "transcriptPath": transcript,
        "workspacePaths": [&project_dir],
        "terminationReason": "NO_TOOL_CALL"
    })
    .to_string();

    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(stop_cmd)
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SWARMHUB_JOURNAL", root.path().join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .env("SWARMHUB_ANTIGRAVITY_WORKSPACE", &launched.workspace)
        .env("SWARMHUB_ANTIGRAVITY_HELPER", &launched.helper)
        .env("SWARMHUB_ANTIGRAVITY_HOOK_EXE", &launched.hook_exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stop hook failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "{}");

    let db = rusqlite::Connection::open(root.path().join("journal")).unwrap();
    let saved: String = db
        .query_row("SELECT text FROM journal WHERE kind='reply'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(saved, "Smoke OK from helper");

    // Quoted HOOK_EXE_ENV with spaces and shell metacharacters invokes the executable safely,
    // while relative paths or non-1 helper flags stay a `{}` no-op.
    let weird_dir = root.path().join("dir with $pecial 'quote'; semi");
    fs::create_dir_all(&weird_dir).unwrap();
    let weird_bin = weird_dir.join("swarmhub-herdr");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_swarmhub-herdr"), &weird_bin).unwrap();
    let mut weird = Command::new("/bin/sh")
        .arg("-c")
        .arg(session_cmd)
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SWARMHUB_JOURNAL", root.path().join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .env("SWARMHUB_ANTIGRAVITY_WORKSPACE", &launched.workspace)
        .env("SWARMHUB_ANTIGRAVITY_HELPER", "1")
        .env("SWARMHUB_ANTIGRAVITY_HOOK_EXE", &weird_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    weird
        .stdin
        .take()
        .unwrap()
        .write_all(session_payload.as_bytes())
        .unwrap();
    let weird_out = weird.wait_with_output().unwrap();
    assert!(
        weird_out.status.success(),
        "weird path hook failed: {}",
        String::from_utf8_lossy(&weird_out.stderr)
    );
    assert_eq!(String::from_utf8(weird_out.stdout).unwrap().trim(), "{}");

    for (helper_val, exe_val) in [("0", "/bin/false"), ("1", "-bad"), ("1", "relative/bin")] {
        let ignored = Command::new("/bin/sh")
            .arg("-c")
            .arg(stop_cmd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SWARMHUB_ANTIGRAVITY_HELPER", helper_val)
            .env("SWARMHUB_ANTIGRAVITY_HOOK_EXE", exe_val)
            .output()
            .unwrap();
        assert!(ignored.status.success());
        assert_eq!(String::from_utf8(ignored.stdout).unwrap().trim(), "{}");
    }
}

#[test]
fn run_antigravity_sets_root_pid_to_execd_process_and_child_hooks_with_wrong_root_pid_are_ignored() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), false);
    let bot_ws = root.path().join("jarvis-ws");
    fs::create_dir_all(&bot_ws).unwrap();
    fs::write(bot_ws.join(".swarmhub-workspace"), b"").unwrap();

    // Verify `run-antigravity` execs with SWARMHUB_ANTIGRAVITY_ROOT_PID equal to the agy process PID ($$).
    let pid_fixture = root.path().join("pid-agy");
    fs::write(
        &pid_fixture,
        "#!/bin/sh\nprintf '%s:%s\\n' \"$$\" \"$SWARMHUB_ANTIGRAVITY_ROOT_PID\"\n",
    )
    .unwrap();
    fs::set_permissions(&pid_fixture, fs::Permissions::from_mode(0o700)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SWARMHUB_ANTIGRAVITY_BIN", &pid_fixture)
        .env("SWARMHUB_JOURNAL", root.path().join("journal"))
        .env("SWARMHUB_LAUNCH_KEY", KEY)
        .current_dir(&bot_ws)
        .arg("run-antigravity")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run-antigravity failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8(out.stdout).unwrap();
    let (self_pid, root_pid) = line.trim().split_once(':').unwrap();
    assert!(!self_pid.is_empty());
    assert_eq!(
        self_pid, root_pid,
        "SWARMHUB_ANTIGRAVITY_ROOT_PID must match the exec'd agy process PID"
    );

    // Prepare a valid transcript and payloads for a child `agy -p` that inherited a different ROOT_PID.
    let logs = root
        .path()
        .join(".gemini/antigravity-cli/brain")
        .join(CONVERSATION)
        .join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let transcript = logs.join("transcript.jsonl");
    fs::write(
        &transcript,
        concat!(
            r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","step_index":0,"created_at":"2026-12-06T23:50:00Z","content":"Benchmark prompt"}"#,
            "\n",
            r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":1,"content":"def prorate_refund(): pass"}"#,
            "\n"
        ),
    )
    .unwrap();

    let session_payload = json!({
        "conversationId": CONVERSATION,
        "workspacePaths": [&bot_ws],
        "prompt": "Benchmark prompt"
    })
    .to_string();
    let stop_payload = json!({
        "conversationId": CONVERSATION,
        "transcriptPath": &transcript,
        "workspacePaths": [&bot_ws],
        "terminationReason": "NO_TOOL_CALL"
    })
    .to_string();

    for (subcmd, payload) in [
        ("antigravity-session", session_payload),
        ("antigravity-reply", stop_payload),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
            .env_clear()
            .env("HOME", root.path())
            .env("PATH", "/usr/bin:/bin")
            .env("SWARMHUB_JOURNAL", root.path().join("journal"))
            .env("SWARMHUB_LAUNCH_KEY", KEY)
            .env("SWARMHUB_ANTIGRAVITY_WORKSPACE", &bot_ws)
            .env("SWARMHUB_ANTIGRAVITY_ROOT_PID", "999999")
            .arg(subcmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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
            "{subcmd} failed: {}",
            String::from_utf8_lossy(&hook_out.stderr)
        );
        assert_eq!(String::from_utf8(hook_out.stdout).unwrap().trim(), "{}");
    }

    let db = rusqlite::Connection::open(root.path().join("journal")).unwrap();
    let session_count: i64 = db
        .query_row("SELECT count(*) FROM antigravity_sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(session_count, 0, "mismatched child session hook must be ignored");
    let reply_count: i64 = db
        .query_row("SELECT count(*) FROM journal WHERE kind='reply'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(reply_count, 0, "mismatched child reply hook must be ignored");
}
