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
            launch_template TEXT DEFAULT 'swarmhub-antigravity',
            parent_bot_id TEXT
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
    db.execute_batch(include_str!("../src/migrate-thread-answers.sql"))
        .unwrap();
    db.execute_batch(include_str!("../src/migrate-reply-to.sql"))
        .unwrap();
    db.execute_batch(include_str!("../src/migrate-helper-review-kind.sql"))
        .unwrap();
    db.execute_batch(include_str!("../src/migrate-dispatch-attempts.sql"))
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

fn global_mcp_config(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(root.join(".gemini/config/mcp_config.json")).unwrap()).unwrap()
}

fn enable_browser_for_bot(root: &Path) {
    let db = rusqlite::Connection::open(root.join("journal")).unwrap();
    db.execute_batch(
        "CREATE TABLE bots(
            id TEXT PRIMARY KEY, name TEXT, agent_name TEXT, main INTEGER,
            template TEXT DEFAULT '', model TEXT DEFAULT '', instructions TEXT DEFAULT '',
            projects TEXT DEFAULT '[]', may_message INTEGER DEFAULT 1,
            takes_messages INTEGER DEFAULT 1, takes_initiative INTEGER DEFAULT 1,
            notifications INTEGER DEFAULT 1, noted_launch TEXT, read_through INTEGER DEFAULT 0,
            created_ms INTEGER DEFAULT 0, updated_ms INTEGER DEFAULT 0,
            sleeping INTEGER DEFAULT 0, removed_ms INTEGER
        );
        CREATE TABLE bot_fallback_off(bot TEXT);
        CREATE TABLE bot_revisions(bot TEXT, revision INTEGER);
        INSERT INTO bots(id,name,agent_name,main) VALUES('bot-id','Browser bot','easy-1-t1',1);",
    ).unwrap();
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
    assert!(!root.path().join(".gemini/config/mcp_config.json").exists());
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
        let dir = dir.canonicalize().unwrap();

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
    let config = global_mcp_config(root.path());
    assert_eq!(config["mcpServers"]["swarmhub"]["args"], json!(["mcp"]));
    assert!(config["mcpServers"].get("swarmhub_browser").is_none());
}

fn register_review(root: &Path, review_dir: &Path) {
    let db = rusqlite::Connection::open(root.join("journal")).unwrap();
    db.execute_batch(
        r#"CREATE TABLE codex_quota(reading TEXT);
           ALTER TABLE helpers ADD COLUMN template TEXT;
           ALTER TABLE helpers ADD COLUMN model TEXT;
           UPDATE helpers SET is_review=1, template='swarmhub-antigravity', model='gemini-4-neon-high';
           UPDATE journal SET launch_runtime=
             '{"harness":"Antigravity CLI","model":"gemini-4-neon-high","model_id":"gemini-4-neon-high"}';"#,
    )
    .unwrap();
    db.execute("INSERT INTO bot_state(key,value) VALUES (?1,'1')", [format!("review_helper:{KEY}")]).unwrap();
    db.execute("INSERT INTO bot_state(key,value) VALUES (?1,'fp')", [format!("review_check:{KEY}")]).unwrap();
    db.execute("INSERT INTO bot_state(key,value) VALUES (?1,?2)", [format!("review_dir:{KEY}"), review_dir.to_string_lossy().into_owned()]).unwrap();
}

/// A CLI of this version. As an ACP server it notes what it was started with, and hangs up.
fn acp_agy(root: &Path, version: &str) -> std::path::PathBuf {
    let fixture = root.join("acp-agy");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = --version ]; then echo {version}; exit 0; fi\n\
         printf '%s\\n' \"$*\" > '{seen}-args'\n\
         printf '%s' \"$HOME\" > '{seen}-home'\n\
         printf '%s' \"${{SWARMHUB_JOURNAL:-}}${{SWARMHUB_LAUNCH_KEY:-}}\" > '{seen}-session'\n\
         cp -R \"$HOME/.gemini\" '{seen}-gemini'\n",
        seen = root.join("seen").display(),
    );
    fs::write(&fixture, script).unwrap();
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o700)).unwrap();
    fixture
}

fn run_hook(command: &str, payload: &Value) -> (Value, bool) {
    let mut child = Command::new("/bin/sh")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/")
        .args(["-c", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    (serde_json::from_slice(&output.stdout).unwrap_or(Value::Null), output.status.success())
}

#[test]
fn an_acp_review_runs_in_a_private_home_and_leaves_the_account_alone() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), true);
    let review_dir = root.path().join("reviews/review-123");
    fs::create_dir_all(&review_dir).unwrap();
    register_review(root.path(), &review_dir);
    rusqlite::Connection::open(root.path().join("journal"))
        .unwrap()
        .execute("INSERT INTO structured_launches(launch_key,turn_transport) VALUES(?1,'agy_acp')", [KEY])
        .unwrap();
    let account = root.path().join(".gemini/antigravity-cli");
    fs::create_dir_all(&account).unwrap();
    fs::write(account.join("antigravity-oauth-token"), "token").unwrap();
    let own_settings = r#"{"toolPermission":"always-proceed"}"#;
    fs::write(account.join("settings.json"), own_settings).unwrap();
    let launch = |version: &str, every_tool: &str| {
        let mut command = run_antigravity(root.path(), &review_dir);
        command
            .env("SWARMHUB_ANTIGRAVITY_BIN", acp_agy(root.path(), version))
            .env("SWARMHUB_REVIEW_EVERY_TOOL", every_tool);
        command.output().unwrap()
    };

    let old = launch("1.5.29", "");
    assert!(!old.status.success());
    assert!(String::from_utf8_lossy(&old.stderr).contains("1.5.30 or newer"), "{old:?}");
    assert!(!root.path().join("seen-args").exists(), "an old CLI is not started");

    // Also when each tool call of the bot is reviewed, a review gets the read-only hook only.
    for every_tool in ["", "1"] {
        assert!(!launch("1.5.30", every_tool).status.success(), "this CLI hangs up");
        let seen = |name: &str| root.path().join(format!("seen-{name}"));
        assert!(fs::read_to_string(seen("args")).unwrap().starts_with("acp --stdio"));
        assert_eq!(fs::read_to_string(seen("session")).unwrap(), "", "a review gets no session");
        let home = std::path::PathBuf::from(fs::read_to_string(seen("home")).unwrap());
        assert!(home.ends_with(format!("helper-tmp/{KEY}/agy-home")), "{home:?}");
        assert!(!home.exists(), "the copied login goes with the wrapper");

        let gemini = seen("gemini");
        assert_eq!(fs::read(gemini.join("antigravity-cli/antigravity-oauth-token")).unwrap(), b"token");
        let read = |file: &str| -> Value { serde_json::from_slice(&fs::read(gemini.join(file)).unwrap()).unwrap() };
        let settings = read("antigravity-cli/settings.json");
        assert_eq!(settings["toolPermission"], "request-review");
        assert_eq!(settings["permissions"]["allow"], json!(["read_file(*)"]));
        let hooks = read("config/hooks.json");
        assert_eq!(hooks.as_object().unwrap().len(), 1);
        let command = hooks["swarmhub-review-read-only"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
        let call = |tool: &str| {
            json!({"hookEventName": "PreToolUse", "cwd": "/tmp", "toolCall": {"name": tool, "args": {}}})
        };
        assert_eq!(run_hook(command, &call("view_file")), (json!({}), true));
        for tool in ["run_command", "write_to_file", "read_url_content", "call_mcp_tool", "some_new_tool"] {
            assert_eq!(run_hook(command, &call(tool)).0["decision"], "deny", "{tool}");
        }
        fs::remove_dir_all(gemini).unwrap();
    }

    assert_eq!(fs::read_to_string(account.join("settings.json")).unwrap(), own_settings);
    assert!(!root.path().join(".gemini/config").exists(), "the account gets no hook");
    assert!(!review_dir.join(".agents").exists());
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

    // When registered as a --review helper with its model and checkout, launch fail-closed read-only without prompts.
    register_review(root.path(), &review_dir);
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
    let config = global_mcp_config(root.path());
    assert_eq!(config["mcpServers"]["swarmhub"]["args"], json!(["mcp"]));
    assert!(config["mcpServers"].get("swarmhub_browser").is_none());
}

#[test]
fn browser_bot_registers_both_global_mcp_servers() {
    let root = tempfile::tempdir().unwrap();
    journal_with_launch(root.path(), false);
    enable_browser_for_bot(root.path());
    fs::write(root.path().join(".swarmhub-workspace"), b"").unwrap();
    parse_launch(run_antigravity(root.path(), root.path()).output().unwrap());
    let config = global_mcp_config(root.path());
    let exe = fs::canonicalize(env!("CARGO_BIN_EXE_swarmhub-herdr")).unwrap();
    assert_eq!(config["mcpServers"], json!({
        "swarmhub": {"command": exe, "args": ["mcp"]},
        "swarmhub_browser": {"command": exe, "args": ["mcp-browser"]}
    }));
}

#[test]
fn disabled_mcp_launches_leave_global_configuration_alone() {
    for helper in [false, true] {
        let root = tempfile::tempdir().unwrap();
        journal_with_launch(root.path(), helper);
        if !helper {
            enable_browser_for_bot(root.path());
            fs::write(root.path().join(".swarmhub-workspace"), b"").unwrap();
        }
        let config_dir = root.path().join(".gemini/config");
        fs::create_dir_all(&config_dir).unwrap();
        let config = config_dir.join("mcp_config.json");
        let existing = r#"{"mcpServers":{"personal":{"command":"personal-mcp"}}}"#;
        fs::write(&config, existing).unwrap();
        parse_launch(run_antigravity(root.path(), root.path())
            .env("SWARMHUB_DISABLE_MCP", "1")
            .output().unwrap());
        assert_eq!(fs::read_to_string(config).unwrap(), existing);
    }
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
    let session_cmd = hooks["swarmhub-helper-reply"]["SessionStart"][0]["command"]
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

    // Helper session: SessionStart invokes swarmhub-herdr antigravity-session and binds the conversation.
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

#[test]
fn managed_agy_status_never_reads_the_host_token() {
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().join("host");
    let account = dir.path().join("account");
    let token = ".gemini/antigravity-cli/antigravity-oauth-token";
    fs::create_dir_all(host.join(".gemini/antigravity-cli")).unwrap();
    fs::write(host.join(token), "stock").unwrap();
    fs::create_dir_all(account.join(".gemini/antigravity-cli")).unwrap();
    fs::write(account.join(".swarmhub-antigravity"), "").unwrap();
    for path in [&account, &account.join(".gemini")] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let agy = dir.path().join("agy");
    fs::write(&agy, "#!/bin/sh\necho 'Usage: agy login'\n").unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    let status = || {
        // Simulate the already-mounted Linux child without requiring namespaces in CI.
        let home = if cfg!(target_os = "macos") { &host } else { &account };
        let out = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
            .env_clear()
            .env("HOME", home)
            .env("SWARMHUB_ANTIGRAVITY_BIN", &agy)
            .env("SWARMHUB_AGY_ROOT", &account)
            .arg("antigravity-account")
            .output()
            .unwrap();
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["state"].clone()
    };
    assert_eq!(status(), "signed_out");
    std::os::unix::fs::symlink(host.join(token), account.join(token)).unwrap();
    assert_eq!(status(), "unreported");
    fs::remove_file(account.join(token)).unwrap();
    fs::write(account.join(token), "managed").unwrap();
    assert_eq!(status(), "unreported");
    fs::write(&agy, r#"#!/bin/sh
[ "$HOME" = "$SWARMHUB_AGY_ROOT" ] || exit 2
case "$*" in
    "help login") echo --status ;;
    "login --status") exit 1 ;;
    *) exit 2 ;;
esac
"#).unwrap();
    assert_eq!(status(), "signed_out");
    fs::write(&agy, "#!/bin/sh\nexit 2\n").unwrap();
    assert_eq!(status(), "unreported");
}

#[cfg(target_os = "macos")]
#[test]
fn managed_agy_model_probe_switches_home_before_exec() {
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().join("host");
    let account = dir.path().join("account");
    fs::create_dir_all(host.join(".local/bin")).unwrap();
    fs::create_dir_all(account.join(".gemini")).unwrap();
    for path in [&account, &account.join(".gemini")] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(account.join(".swarmhub-antigravity"), "").unwrap();
    let agy = host.join(".local/bin/agy");
    fs::write(&agy, r#"#!/bin/sh
[ "$HOME" = "$SWARMHUB_AGY_ROOT" ] && [ "$AGY_CLI_FORCE_FILE_TOKEN_STORAGE" = 1 ] &&
[ "$BROWSER" = /usr/bin/true ] &&
[ "$1" = models ] && echo managed > "$HOME/.gemini/probe"
"#).unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    // Unsigned-in managed account must fail closed without spawning agy.
    let unsigned = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
        .env_clear()
        .env("HOME", &host)
        .env("SWARMHUB_AGY_ROOT", &account)
        .arg("antigravity-models")
        .status()
        .unwrap();
    assert!(!unsigned.success());
    assert!(!account.join(".gemini/probe").exists());

    fs::create_dir_all(account.join(".gemini/antigravity-cli")).unwrap();
    fs::write(account.join(".gemini/antigravity-cli/antigravity-oauth-token-unified"), b"token").unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
        .env_clear()
        .env("HOME", &host)
        .env("SWARMHUB_AGY_ROOT", &account)
        .arg("antigravity-models")
        .status()
        .unwrap();
    assert!(status.success());
    assert!(account.join(".gemini/probe").is_file());
    assert!(!host.join(".gemini").exists());
}

#[test]
fn antigravity_login_exits_and_status_tracks_the_cli_without_exposing_output() {
    let home = tempfile::tempdir().unwrap();
    let agy = home.path().join("agy");
    fs::write(&agy, r#"#!/bin/sh
case "$*" in
    "help login") printf '  --status  Check\n  --no-browser  Print link\n' >&2 ;;
    "login --no-browser") touch "$HOME/signed-in" ;;
    "login --status")
        echo "private details"
        echo "private details" >&2
        test -f "$HOME/signed-in" ;;
    *) exit 2 ;;
esac
"#).unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
            .env_clear()
            .env("HOME", home.path())
            .env("SWARMHUB_ANTIGRAVITY_BIN", &agy)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        output.stdout
    };
    let account = || serde_json::from_slice::<Value>(&run(&["antigravity-account"])).unwrap();
    assert_eq!(account(), json!({"state":"signed_out"}));
    run(&["sign-in", "antigravity"]);
    assert_eq!(account(), json!({"state":"signed_in"}));
}

#[test]
fn antigravity_account_requires_successful_help_before_trusting_a_stale_token() {
    let home = tempfile::tempdir().unwrap();
    let cli = home.path().join(".gemini/antigravity-cli");
    fs::create_dir_all(&cli).unwrap();
    fs::write(cli.join("antigravity-oauth-token"), b"stale").unwrap();
    let agy = home.path().join("agy");
    let account = || {
        let output = Command::new(env!("CARGO_BIN_EXE_swarmhub-herdr"))
            .env_clear()
            .env("HOME", home.path())
            .env("SWARMHUB_ANTIGRAVITY_BIN", &agy)
            .arg("antigravity-account")
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    assert_eq!(account(), json!({"state":"unreported"}));
    fs::write(&agy, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(account(), json!({"state":"unreported"}));
    fs::write(&agy, "#!/bin/sh\nexec /bin/sleep 5\n").unwrap();
    assert_eq!(account(), json!({"state":"unreported"}));
    fs::write(&agy, "#!/bin/sh\necho 'Usage: agy login'\n").unwrap();
    assert_eq!(account(), json!({"state":"unreported"}));
}
