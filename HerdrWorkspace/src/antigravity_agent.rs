//! Antigravity's terminal reports its status to Core. Its workspace Stop hook identifies the
//! transcript and completed conversation so the final model response can also reach the chat.
mod acp;
use crate::{agent, history, session_usage::{Change, SessionUsage}};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

type Error = Box<dyn std::error::Error>;
const WORKSPACE: &str = "SWARMHUB_ANTIGRAVITY_WORKSPACE";
pub(crate) const ROOT_PID_ENV: &str = "SWARMHUB_ANTIGRAVITY_ROOT_PID";
const HOOK: &str = "swarmhub-chat-reply";
const HELPER_HOOK: &str = "swarmhub-helper-reply";
const HELPER_ENV: &str = "SWARMHUB_ANTIGRAVITY_HELPER";
const HELPER_APPROVALS_ENV: &str = "SWARMHUB_ANTIGRAVITY_HELPER_APPROVALS";
const HOOK_EXE_ENV: &str = "SWARMHUB_ANTIGRAVITY_HOOK_EXE";
const LOGS: &str = ".system_generated/logs";
/// Set for the CLI of an ACP session, and so for its hooks. Nobody sees a terminal of such a session.
pub(crate) const ACP_ENV: &str = "SWARMHUB_ANTIGRAVITY_ACP";
/// The home of a review that runs over ACP, in the temporary folder of its helper.
const REVIEW_HOME: &str = "agy-home";
const REVIEW_HOOK: &str = "swarmhub-review-read-only";
type Version = (u64, u64, u64);
/// Older CLIs ignore the `permissions` of settings.json in an ACP session.
const ACP_PERMISSIONS_SINCE: Version = (1, 5, 30);

fn resolve_agy_binary(explicit: Option<std::ffi::OsString>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(bin) = explicit.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(bin));
    }
    let candidate = home?.join(".local/bin/agy");
    fs::metadata(&candidate)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .then_some(candidate)
}

pub(crate) fn agy_command(home: Option<&Path>) -> std::process::Command {
    let mut cmd = match resolve_agy_binary(env::var_os("SWARMHUB_ANTIGRAVITY_BIN"), home) {
        Some(bin) => std::process::Command::new(bin),
        None => crate::service::agent_command("agy", "SWARMHUB_ANTIGRAVITY_BIN"),
    };
    // Bypass interactive user shell wrappers (e.g. ~/bin/agy injecting --continue), because agy --continue resumes
    // the latest conversation globally across workspaces and would collide concurrent SwarmHub bots.
    cmd.env("AGY_RAW", "1").env_remove(crate::TOKEN_ENV);
    cmd
}

pub(crate) const LOGIN_FILES: [&str; 2] = [
    ".gemini/antigravity-cli/antigravity-oauth-token-unified",
    ".gemini/antigravity-cli/antigravity-oauth-token",
];

pub(crate) const UNIFIED_SESSION_MARKER: &str = ".gemini/antigravity-unified-session";
pub(crate) const FILE_STORAGE_UNIFIED_SESSION_MARKER: &str =
    ".gemini/antigravity-cli/antigravity-oauth-token-unified-session";
pub(crate) const UNIFIED_SESSION_MARKERS: [&str; 2] = [
    UNIFIED_SESSION_MARKER,
    FILE_STORAGE_UNIFIED_SESSION_MARKER,
];

/// Whether agy has to read its login from files. For the default account of a Mac, agy 1.6+ fails `session/new` with
/// -32000 (Authentication required) when AGY_CLI_FORCE_FILE_TOKEN_STORAGE is set. A managed account always needs it:
/// agy would otherwise use the Keychain entry of the default account.
pub(crate) fn forces_file_tokens(managed_account: bool) -> bool {
    managed_account || !cfg!(target_os = "macos")
}

/// Writes a new file that only this user can read, in folders that only this user can open.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?
        .write_all(bytes)
}

/// Copies the login of the account in `account` to the private home `home`, and nothing else: no hooks, plugins, MCP
/// servers or instructions. Returns whether the account has a login file. Copies both formats, so that each agy
/// version can use its own, and the empty unified session marker that agy 1.6+ needs to recognize
/// antigravity-oauth-token-unified. Links and files that are too large are skipped.
pub(crate) fn copy_login(account: &Path, home: &Path) -> std::io::Result<bool> {
    const LIMIT: u64 = 64 * 1024;
    let read = |name: &str| -> Option<Vec<u8>> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(account.join(name))
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= LIMIT).then_some(bytes)
    };
    let mut signed_in = false;
    for name in LOGIN_FILES {
        if let Some(token) = read(name).filter(|token| !token.is_empty()) {
            write_private(&home.join(name), &token)?;
            signed_in = true;
        }
    }
    for name in UNIFIED_SESSION_MARKERS {
        if let Some(marker) = read(name) {
            write_private(&home.join(name), &marker)?;
        }
    }
    Ok(signed_in)
}

/// Older CLIs only offer the interactive UI. Never try an unsupported login
/// option as a status probe: its usage error can also exit with code 1.
pub(crate) async fn supports_login_flag(home: Option<&Path>, flag: &str) -> Option<bool> {
    let mut help = tokio::process::Command::from(agy_command(home));
    help.args(["help", "login"])
        .env("BROWSER", "/usr/bin/true")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    // Only successful help output can establish that a flag is absent.
    let output = tokio::time::timeout(std::time::Duration::from_secs(2), help.output())
        .await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    Some([output.stdout, output.stderr].iter().any(|bytes| {
        String::from_utf8_lossy(bytes).lines().any(|line| line.split_whitespace().next() == Some(flag))
    }))
}

fn managed_account_ready(root: Option<&Path>) -> bool {
    root.is_none_or(crate::ai_accounts::agy_signed_in)
}

fn models_command(home: Option<&Path>) -> std::process::Command {
    let mut command = agy_command(home);
    command
        .arg("models")
        .env("BROWSER", "/usr/bin/true")
        .stdin(std::process::Stdio::null());
    command
}

pub fn models() -> Result<(), Error> {
    if env::args_os().nth(2).is_some() {
        return Err("Model discovery does not take arguments.".into());
    }
    let root = env::var_os("SWARMHUB_AGY_ROOT").map(PathBuf::from);
    if !managed_account_ready(root.as_deref()) {
        return Err("Managed Antigravity account is not signed in.".into());
    }
    let home = env::var_os("HOME").map(PathBuf::from);
    Err(models_command(home.as_deref()).exec().into())
}

const HOOK_READ_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);

fn open_readonly(db: &Path) -> rusqlite::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(3))?;
    Ok(conn)
}

fn run_readonly<T>(
    db: &Path,
    retry_busy: bool,
    mut op: impl FnMut(&rusqlite::Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let deadline = std::time::Instant::now() + HOOK_READ_RETRY_BUDGET;
    let mut attempt: u32 = 0;
    loop {
        let conn = match open_readonly(db) {
            Ok(conn) => conn,
            Err(err) if retry_busy && is_sqlite_busy(&err) && std::time::Instant::now() < deadline => {
                attempt = attempt.saturating_add(1);
                std::thread::sleep(std::time::Duration::from_millis((50 * u64::from(attempt)).min(250)));
                continue;
            }
            Err(err) => return Err(err),
        };
        match op(&conn) {
            Ok(val) => return Ok(val),
            Err(err) if retry_busy && is_sqlite_busy(&err) && std::time::Instant::now() < deadline => {
                attempt = attempt.saturating_add(1);
                std::thread::sleep(std::time::Duration::from_millis((50 * u64::from(attempt)).min(250)));
                continue;
            }
            Err(err) => return Err(err),
        }
    }
}

fn is_helper_launch(db: &Path, launch: &str) -> rusqlite::Result<bool> {
    is_helper_launch_with_retry(db, launch, true)
}

fn is_helper_launch_with_retry(db: &Path, launch: &str, retry_busy: bool) -> rusqlite::Result<bool> {
    run_readonly(db, retry_busy, |conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM helpers h JOIN journal j ON j.id=h.launch WHERE j.launch_key=?1)",
            [launch],
            |row| row.get::<_, bool>(0),
        )
    })
}

fn workspace_allowed(db: &Path, launch: &str, folder: &Path) -> rusqlite::Result<bool> {
    if crate::gemini_agent::bridge_made(folder) {
        return Ok(true);
    }
    is_helper_launch(db, launch)
}

pub fn launch() -> Result<(), Error> {
    let (journal, key) = agent::session()?;
    if let Some(tty) = crate::opencode_agent::terminal_path().and_then(|s| s.into_string().ok()) {
        // A telemetry write must never veto starting the CLI.
        let _ = history::connection(&journal).and_then(|db| db.execute(
            "INSERT OR REPLACE INTO antigravity_terminals(launch,tty) SELECT id,?2 FROM journal WHERE launch_key=?1",
            params![key, tty],
        ));
    }
    let folder = env::current_dir()?;
    let role = crate::codex_agent::launch_role(&journal, &key);
    if role == crate::codex_agent::LaunchRole::Unresolved {
        return Err("Cannot verify the Antigravity launch identity.".into());
    }
    let is_helper = matches!(
        role,
        crate::codex_agent::LaunchRole::CodingHelper | crate::codex_agent::LaunchRole::ReviewHelper
    );
    let review_helper = role == crate::codex_agent::LaunchRole::ReviewHelper;
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let mut exe = env::current_exe()?;
    let mut args: Vec<_> = env::args_os().skip(2).collect();
    if review_helper {
        exe = crate::helpers::resolve_review_publisher(&mut args, exe)?;
    }
    let path = exe
        .to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or("Invalid workspace program path.")?;
    let every_tool = env::var(agent::TOOL_REVIEW_ENV).as_deref() == Ok("1");
    let (approvals, plain) = parse_launch_flags(&mut args, every_tool, review_helper)?;
    let agent = crate::runtimes::ModelAgent::Antigravity;
    let pinned_protocol = crate::dispatch::structured::pinned(&history::connection(&journal)?, &key)?;
    if let Some(protocol) = pinned_protocol {
        validate_acp_launch(plain, review_helper, every_tool, protocol, || {
            cli_version(home.as_deref())
        })?;
    }
    let acp_review = review_helper && pinned_protocol.is_some();
    if review_helper {
        if agent.env_model()?.is_none() {
            return Err(crate::helpers::REVIEW_UNVERIFIED.into());
        }
        agent.add_model_arg(&mut args)?;
        crate::helpers::verify_wrapper_review(&journal, &key, agent, plain, &args)?;
    }
    let project_auto = crate::bot_agent_settings::project_auto();
    let auto_mode = plain && project_auto && !review_helper && !every_tool;
    let workspace_approvals = approvals && !auto_mode && !every_tool && !review_helper;
    if !acp_review && let Some(home) = home.as_deref() {
        let _ = seed_launch_defaults(home, &folder);
    }
    // An ACP session takes no `--settings`, so such a review gets a home of its own with its deny list and its hook.
    // Dropping it at the end of this function deletes the copied login. `helpers::tmp` does so for a wrapper that was
    // killed.
    let account = env::var_os("SWARMHUB_AGY_ROOT")
        .filter(|root| !root.is_empty())
        .map(PathBuf::from);
    let file_tokens = forces_file_tokens(account.is_some());
    let private_home = if acp_review {
        let account = account.as_deref().or(home.as_deref()).ok_or("Missing home directory.")?;
        Some(private_review_home(&journal, &key, account, file_tokens, &folder, path)?)
    } else {
        None
    };
    if acp_review {
        // The hook in its private home replaces the shared ones, which need a journal that a review does not get.
    } else if is_helper {
        install_helper_hook(home.as_deref().ok_or("Missing home directory.")?)?;
    } else {
        if !crate::gemini_agent::bridge_made(&folder) {
            return Err("Antigravity needs a SwarmHub bot workspace.".into());
        }
        install_hook(&folder, path, every_tool, workspace_approvals)?;
        remove_legacy_browser_plugin(&folder)?;
    }
    if !review_helper
        && let Some(home) = home.as_deref()
        && env::var("SWARMHUB_DISABLE_MCP").as_deref() != Ok("1")
    {
        install_global_mcp(home, path, crate::browser_box::browser_for(&journal, &key))?;
    }
    let mut cmd = agy_command(home.as_deref());
    cmd
        .env(WORKSPACE, &folder)
        .env(ROOT_PID_ENV, std::process::id().to_string())
        .env_remove(crate::runtimes::MODEL_ENV)
        .env_remove(crate::runtimes::EFFORT_ENV)
        .env_remove(crate::TOKEN_ENV);
    if is_helper {
        cmd.env(HELPER_ENV, "1").env(HOOK_EXE_ENV, path);
        if workspace_approvals {
            cmd.env(HELPER_APPROVALS_ENV, "1");
        } else {
            cmd.env_remove(HELPER_APPROVALS_ENV);
        }
    } else {
        cmd.env_remove(HELPER_ENV)
            .env_remove(HOOK_EXE_ENV)
            .env_remove(HELPER_APPROVALS_ENV);
    }
    cmd.env_remove(ACP_ENV);
    if let Some(private_home) = &private_home {
        cmd.env("HOME", private_home.path());
        if file_tokens {
            cmd.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
        } else {
            cmd.env_remove("AGY_CLI_FORCE_FILE_TOKEN_STORAGE");
        }
    }
    let core_files = crate::service::core_files_directory();
    if pinned_protocol.is_some() {
        let spool = env::var(crate::helpers::SPOOL_ENV)
            .ok()
            .filter(|s| !s.is_empty());
        let acp_mcp = acp_mcp_servers(
            review_helper,
            env::var("SWARMHUB_DISABLE_MCP").as_deref() == Ok("1"),
            path,
            &journal,
            &key,
            spool.as_deref(),
            crate::browser_box::browser_for(&journal, &key),
        );
        let policy = acp_policy(
            review_helper,
            core_files.as_deref(),
            auto_mode,
            workspace_approvals,
            &acp_mcp,
            &journal,
            &key,
            spool.as_deref(),
            private_home.as_ref().map(|home| home.path()),
        );
        return acp::launch(
            cmd,
            &journal,
            &key,
            agent.env_model()?.as_deref(),
            policy,
        );
    }
    if !review_helper {
        agent.add_model_arg(&mut args)?;
    }
    agent.add_effort_arg(&mut args, plain);
    apply_session_args(
        &mut args,
        &folder,
        home.as_deref(),
        plain,
        project_auto,
        review_helper,
        every_tool,
        core_files.as_deref(),
    );
    Err(cmd.args(args).exec().into())
}

fn seed_launch_defaults(home: &Path, folder: &Path) -> std::io::Result<()> {
    let real_home = crate::ai_accounts::agy_real_home().ok();
    let mut trusted_owned = real_home
        .as_deref()
        .map(crate::ai_accounts::default_agy_trusted_workspaces)
        .unwrap_or_default();
    if folder.is_absolute() && !trusted_owned.iter().any(|p| p == folder) {
        trusted_owned.push(folder.to_path_buf());
    }
    let trusted: Vec<&Path> = trusted_owned.iter().map(PathBuf::as_path).collect();
    crate::ai_accounts::seed_agy_cli_defaults(home, &trusted, false)
}

fn parse_launch_flags(
    args: &mut Vec<std::ffi::OsString>,
    every_tool: bool,
    review_helper: bool,
) -> Result<(bool, bool), Error> {
    let approvals = args
        .first()
        .is_some_and(|arg| arg == "--workspace-approvals");
    if approvals {
        args.remove(0);
    }
    if every_tool && !args.is_empty() {
        return Err(
            "Use the standard Antigravity launch arguments when every tool call requires approval."
                .into(),
        );
    }
    let plain = args.is_empty();
    if review_helper && !plain {
        return Err(crate::helpers::REVIEW_UNVERIFIED.into());
    }
    Ok((approvals, plain))
}

fn acp_mcp_servers(
    review_helper: bool,
    disable_mcp: bool,
    exe: &str,
    journal: &Path,
    key: &str,
    spool: Option<&str>,
    browser: bool,
) -> Vec<Value> {
    if !review_helper && !disable_mcp {
        acp::mcp_servers(exe, journal, key, spool, browser)
    } else {
        Vec::new()
    }
}

#[allow(clippy::too_many_arguments)]
fn acp_policy<'a>(
    review_helper: bool,
    core_files: Option<&'a Path>,
    auto_mode: bool,
    workspace_approvals: bool,
    mcp_servers: &'a [Value],
    journal: &'a Path,
    key: &'a str,
    spool: Option<&'a str>,
    private_home: Option<&'a Path>,
) -> acp::Policy<'a> {
    acp::Policy {
        review: review_helper,
        private_home,
        // A review reads its own folder only, as without ACP.
        core_files: core_files.filter(|_| !review_helper),
        auto_mode,
        workspace_approvals,
        mcp_servers,
        session_env: (!review_helper).then_some((journal, key)),
        helper_spool: (!review_helper).then_some(spool).flatten(),
    }
}

fn validate_acp_launch(
    plain: bool,
    review_helper: bool,
    every_tool: bool,
    protocol: crate::dispatch::structured::Protocol,
    version: impl FnOnce() -> Option<Version>,
) -> Result<(), Error> {
    if !plain || protocol != crate::dispatch::structured::Protocol::Acp {
        return Err("Incompatible ACP launch.".into());
    }
    // Both promise more than the provider's own defaults. A CLI that does not tell its version may break that promise.
    if (review_helper || every_tool)
        && version().is_none_or(|version| version < ACP_PERMISSIONS_SINCE)
    {
        let (major, minor, patch) = ACP_PERMISSIONS_SINCE;
        return Err(format!(
            "Reviewed Antigravity sessions need Antigravity CLI {major}.{minor}.{patch} or newer. Update it and try again."
        )
        .into());
    }
    Ok(())
}

/// The first plain `major.minor.patch` in the output of `agy --version`.
fn parse_version(output: &str) -> Option<Version> {
    output.split_whitespace().find_map(|word| {
        let mut parts = word.trim_start_matches('v').split('.').map(|part| part.parse::<u64>().ok());
        let version = (parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    })
}

fn cli_version(home: Option<&Path>) -> Option<Version> {
    let mut command = agy_command(home);
    command.arg("--version").env("BROWSER", "/usr/bin/true");
    let output = run_bounded(command, std::time::Duration::from_secs(10)).ok()?;
    parse_version(&String::from_utf8_lossy(&output))
}

/// The only hook of an ACP review. It needs no journal and no environment, and refuses each tool that does not just
/// read, also when the program is gone or fails.
fn review_hooks(exe: &str) -> Value {
    json!({
        (REVIEW_HOOK): {
            "enabled": true,
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [{
                    "type": "command",
                    "command": format!("{} review-antigravity-read-only || exit 2", agent::shell_quote(exe)),
                    "timeout": 10
                }]
            }]
        }
    })
}

/// Makes the home of an ACP review: the login of `account`, the deny list of a review as its settings, and the
/// read-only hook. It is in the temporary folder of the helper `key`, which `helpers::tmp` deletes with the helper.
/// Without that folder the review does not start, because its copied login could stay behind.
fn private_review_home(
    journal: &Path,
    key: &str,
    account: &Path,
    login_required: bool,
    folder: &Path,
    exe: &str,
) -> Result<tempfile::TempDir, Error> {
    let dir = crate::helpers::tmp::create(journal, key)?.canonicalize()?;
    let home = tempfile::Builder::new()
        .prefix(REVIEW_HOME)
        .rand_bytes(0)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dir)?;
    if !copy_login(account, home.path())? && login_required {
        return Err("The Antigravity account of this review is not signed in.".into());
    }
    // It trusts its own folder only, not those that the account trusts.
    let settings = session_settings(folder, None, false, true, false, None);
    write_private(&home.path().join(".gemini/antigravity-cli/settings.json"), settings.as_bytes())?;
    write_private(
        &home.path().join(".gemini/config/hooks.json"),
        review_hooks(exe).to_string().as_bytes(),
    )?;
    Ok(home)
}

pub(crate) fn working(agent: &crate::core::Terminal) -> bool {
    agent.require_live().is_ok()
        && agent.status.as_ref().is_some_and(|s| {
            s.app == "antigravity" && matches!(s.state.as_str(), "working" | "running")
        })
}

/// Match the complete bordered composer so clearing a stranded steer preserves any other draft.
pub(crate) fn composer_contains_only(screen: &str, message: &str) -> bool {
    use crate::core::{is_composer_footer, is_horizontal_rule};
    let mut bottom = screen.lines().rev().map(str::trim).skip_while(|line| {
        line.is_empty() || (!is_horizontal_rule(line) && is_composer_footer(line))
    });
    if !bottom.next().is_some_and(is_horizontal_rule) {
        return false;
    }
    let mut draft = Vec::new();
    for line in bottom {
        if is_horizontal_rule(line) {
            let text = draft.iter().rev().copied().collect::<Vec<&str>>().join("");
            return text.strip_prefix('>').is_some_and(|text| {
                text.split_whitespace().collect::<String>()
                    == message.split_whitespace().collect::<String>()
            });
        }
        draft.push(line);
    }
    false
}

/// Detects Antigravity CLI's queued-message indicator in the bottom composer/footer tail
/// while a turn is active, which means a mid-turn steer is waiting for `alt+m` to fire immediately.
pub(crate) fn has_queued_steer(screen: &str) -> bool {
    screen
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(12)
        .any(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("press up to edit queued messages")
                || (line.starts_with('▸') && lower.contains("(alt+m to send immediately)"))
        })
}

pub(crate) fn artifact_footer(agent: &crate::core::Terminal) -> bool {
    agent.require_live().is_ok() && agent.status.as_ref().is_some_and(|s|
        s.state == "blocked" && s.app == "antigravity" && s.kind.as_deref() == Some("permission")
            && s.msg == "Approve plan")
}

fn idle_artifacts(screen: &str) -> bool {
    let mut lines = screen.lines().rev().map(str::trim).filter(|s| !s.is_empty())
        .skip_while(|line| {
            !line.to_ascii_lowercase().contains("/artifact")
                && crate::core::is_composer_footer(line)
        });
    if lines.next() != Some(">") { return false; }
    let mut lines = lines.skip_while(|line| crate::core::is_horizontal_rule(line));
    lines.next().and_then(|line| line.split_once(" · ")).is_some_and(|(count, action)| {
        action == "/artifact to review" && count.split_once(' ').is_some_and(|(n, word)|
            n.parse::<u32>().is_ok_and(|n| n > 0) && matches!(word, "artifact" | "artifacts"))
    })
}

/// Detects Antigravity CLI's live background-task status footer (e.g. `1 task(s)`, `2 task(s)`)
/// in the bottom lines of the terminal screen.
pub(crate) fn has_running_tasks_footer(screen: &str) -> bool {
    screen
        .lines()
        .rev()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(6)
        .any(line_has_running_tasks)
}

fn line_has_running_tasks(line: &str) -> bool {
    running_tasks(line).is_some()
}

/// The number of background commands in a status footer (`2 task(s)`), when `line` is one and it is not zero.
pub(crate) fn running_tasks(line: &str) -> Option<u32> {
    let lower_line = line.to_ascii_lowercase();
    let has_cli_hint = lower_line.contains("/tasks")
        || lower_line.contains("for shortcuts")
        || lower_line.contains("esc to cancel")
        || lower_line.contains("esc to interrupt");
    // Ordinary Markdown bullet prose (`• Completed 2 tasks.`) or table rows (`| Status | 3 tasks |`)
    // are never CLI running-task footers unless they carry an explicit CLI status hint.
    if !has_cli_hint && (line.starts_with(['•', '|']) || line.ends_with('|')) {
        return None;
    }
    let has_strong_context = has_cli_hint || crate::core::is_composer_footer(line);
    let has_sep = line.contains('·') || line.contains('•') || line.contains('|');
    if !has_strong_context && !has_sep {
        return None;
    }
    let positive_count = |tok: &str| {
        tok.trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
    };
    let mut prev2: Option<&str> = None;
    let mut prev: Option<&str> = None;
    for token in line.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let is_task_paren_s = lower
            .strip_prefix("task(s)")
            .is_some_and(|rest| rest.chars().all(|c| !c.is_ascii_alphanumeric()));
        let is_plain_tasks = ["tasks", "task"].iter().any(|word| {
            lower
                .strip_prefix(word)
                .is_some_and(|rest| rest.chars().all(|c| !c.is_ascii_alphanumeric()))
        });
        if is_task_paren_s || is_plain_tasks {
            let has_bg_qualifier = prev.is_some_and(|p| {
                matches!(p.to_ascii_lowercase().as_str(), "background" | "running" | "bg")
            });
            if has_bg_qualifier && let Some(count) = prev2.and_then(positive_count) {
                return Some(count);
            }
            if (has_strong_context || is_task_paren_s) && let Some(count) = prev.and_then(positive_count) {
                return Some(count);
            }
        }
        prev2 = prev;
        prev = Some(token);
    }
    None
}

fn is_braille_or_quadrant_spinner(ch: char) -> bool {
    matches!(
        ch,
        '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏'
            | '⣾' | '⣽' | '⣻' | '⢿' | '⡿' | '⣟' | '⣯' | '⣷'
            | '◐' | '◓' | '◑' | '◒' | '◴' | '◷' | '◶' | '◵'
    )
}

fn is_box_continuation(line: &str) -> bool {
    line.trim_start()
        .starts_with(['│', '┃', '├', '└', '╰', '╵', '║', '⎿'])
}

fn starts_with_word_prefix(lower: &str, word: &str) -> bool {
    lower.strip_prefix(word).is_some_and(|rest| {
        rest.is_empty() || rest.starts_with(|c: char| !c.is_ascii_alphanumeric())
    })
}

fn is_active_turn_line(line: &str, immediate: bool) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || crate::core::is_background_task_banner(trimmed) {
        return false;
    }
    let stripped = trimmed.trim_start_matches(|c: char| {
        matches!(c, '│' | '┃' | '├' | '└' | '╰' | '╭' | '─') || c.is_whitespace()
    });
    if stripped.is_empty() {
        return false;
    }
    if stripped.chars().take(3).any(is_braille_or_quadrant_spinner) {
        return true;
    }
    if immediate {
        if stripped.chars().take(3).any(|ch| ch == '⏳') {
            return true;
        }
        if let Some(after_bullet) =
            stripped.strip_prefix(['●', '•', '⏺', '▸', '⏵', '✦', '◆', '⧖'])
        {
            let lower = after_bullet.trim_start().to_ascii_lowercase();
            if [
                "thinking",
                "thought for",
                "running",
                "executing",
                "working",
                "generating",
                "streaming",
                "reasoning",
                "calling",
                "searching",
                "reading",
                "writing",
                "editing",
                "waiting for",
            ]
            .iter()
            .any(|verb| starts_with_word_prefix(&lower, verb))
            {
                return true;
            }
        }
        let lower = stripped.to_ascii_lowercase();
        if lower.starts_with("thought for ")
            || lower.ends_with("esc to interrupt")
            || lower.ends_with("esc to cancel")
        {
            return true;
        }
        if let Some(rest) = lower.strip_prefix("thinking") {
            let rest = rest.trim_start();
            if rest.is_empty()
                || rest.starts_with("...")
                || rest.starts_with('…')
                || rest.starts_with('(')
                || rest.starts_with('·')
            {
                return true;
            }
        }
        if let Some(rest) = lower.strip_prefix("running") {
            let rest = rest.trim_start();
            if rest.is_empty()
                || rest.starts_with("...")
                || rest.starts_with('…')
                || rest.starts_with('(')
                || rest.starts_with(':')
                || rest.starts_with('·')
                || ["command", "tool", "bash", "shell", "tests", "build"]
                    .iter()
                    .any(|noun| starts_with_word_prefix(rest, noun))
            {
                return true;
            }
        }
        for verb in ["working", "generating", "streaming", "executing", "reasoning"] {
            if let Some(rest) = lower.strip_prefix(verb) {
                let rest = rest.trim_start();
                if rest.is_empty()
                    || rest.starts_with("...")
                    || rest.starts_with('…')
                    || rest.starts_with('(')
                    || rest.starts_with('·')
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_safe_below_composer_footer_line(line: &str) -> bool {
    if line.is_empty() {
        return true;
    }
    if line.starts_with(['>', '❯', '$']) {
        return false;
    }
    if line.chars().take(3).any(is_braille_or_quadrant_spinner) {
        return false;
    }
    // Reject interactive numbered menus / approval choices (e.g. `1. Allow`, `2. Deny`).
    let bytes = line.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_digit() && matches!(bytes[1], b'.' | b')') {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    if lower.contains("press up to edit queued messages")
        || lower.contains("(alt+m to send immediately)")
        || lower.contains("approve")
        || lower.contains("[y/n]")
        || lower.contains("(y/n)")
    {
        return false;
    }
    true
}

fn locate_idle_composer_box(tail: &[&str]) -> Option<usize> {
    if tail.iter().any(|raw| {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        lower.contains("press up to edit queued messages")
            || (trimmed.starts_with('▸') && lower.contains("(alt+m to send immediately)"))
    }) {
        return None;
    }

    // Strategy 1: strip known footer lines from the bottom directly up to the composer prompt.
    let mut bottom = tail.len();
    while bottom > 0 {
        let line = tail[bottom - 1].trim();
        if line.is_empty() || crate::core::is_composer_footer(line) {
            bottom -= 1;
        } else {
            break;
        }
    }
    let mut prompt_idx = if bottom > 0 {
        let prompt_line = tail[bottom - 1].trim();
        prompt_line
            .strip_prefix(['>', '❯'])
            .filter(|rest| crate::core::is_composer_placeholder(rest))
            .map(|_| bottom - 1)
    } else {
        None
    };

    // Strategy 2: if an unrecognized CLI footer/tip/context/wrapped-banner line sits below
    // a bordered composer (`────\n> [placeholder]\n────`), locate that bordered composer within
    // the bottom 12 lines while ensuring no interactive prompt/choice/spinner sits below it.
    if prompt_idx.is_none() {
        let scan_start = tail.len().saturating_sub(12);
        for rule_idx in (scan_start..tail.len()).rev() {
            if !crate::core::is_horizontal_rule(tail[rule_idx].trim()) {
                continue;
            }
            if !tail[rule_idx + 1..]
                .iter()
                .all(|raw| is_safe_below_composer_footer_line(raw.trim()))
            {
                break;
            }
            let Some(cand_idx) = (0..rule_idx).rev().find(|&i| !tail[i].trim().is_empty()) else {
                continue;
            };
            let cand = tail[cand_idx].trim();
            let Some(rest) = cand.strip_prefix(['>', '❯']) else {
                continue;
            };
            if !crate::core::is_composer_placeholder(rest) {
                continue;
            }
            let has_top_rule = (0..cand_idx)
                .rev()
                .find(|&i| !tail[i].trim().is_empty())
                .is_some_and(|i| crate::core::is_horizontal_rule(tail[i].trim()));
            if has_top_rule {
                prompt_idx = Some(cand_idx);
                break;
            }
        }
    }

    prompt_idx
}

fn has_active_turn_above(tail: &[&str], prompt_idx: usize, shortcuts_idle_footer: bool) -> bool {
    // Inspect the nearest content lines right above the composer box (skipping rules and
    // background-task banners) so an active mid-turn spinner/thinking/tool call is never
    // mistaken for an idle composer. Keep raw lines so indented or terminal-wrapped
    // continuation output lines underneath an active `● Running ...` / `⏳ ...` header keep
    // `still_immediate = true`, while an unindented reply prose line flips it to `false`.
    let mut above: Vec<(usize, &str, &str)> = Vec::new();
    for (idx, raw) in tail[..prompt_idx].iter().enumerate().rev() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || crate::core::is_horizontal_rule(trimmed)
            || crate::core::is_background_task_banner(trimmed)
        {
            continue;
        }
        above.push((idx, raw, trimmed));
        if above.len() == 16 {
            break;
        }
    }
    let mut still_immediate = true;
    for (idx, raw, trimmed) in above {
        if shortcuts_idle_footer {
            // After a reply is already recorded AND the CLI itself restored the idle
            // `? for shortcuts` bar (without `esc to cancel`/`esc to interrupt`), completed
            // `▸ Thought for Xs` / `● Reading ...` / indented markdown reply blocks above the
            // composer are historical output from the finished turn. Still fail closed on any
            // live spinner, hourglass, or cancel hint.
            let stripped = trimmed.trim_start_matches(|c: char| {
                matches!(c, '│' | '┃' | '├' | '└' | '╰' | '╭' | '─') || c.is_whitespace()
            });
            if stripped.chars().take(3).any(is_braille_or_quadrant_spinner) {
                return true;
            }
            if still_immediate {
                let lower = stripped.to_ascii_lowercase();
                if stripped.chars().take(3).any(|ch| ch == '⏳')
                    || lower.contains("esc to interrupt")
                    || lower.contains("esc to cancel")
                {
                    return true;
                }
            }
        } else if is_active_turn_line(trimmed, still_immediate) {
            return true;
        }
        let indented_or_box = is_box_continuation(trimmed) || raw.starts_with([' ', '\t']);
        let hard_wrapped_from_active_header = idx > 0
            && !trimmed.starts_with(['▸', '>', '❯'])
            && !trimmed.ends_with(['.', '!', '?'])
            && {
                let prev_raw = tail[idx - 1];
                let prev_trimmed = prev_raw.trim();
                prev_raw.chars().count() >= 72 && is_active_turn_line(prev_trimmed, true)
            };
        if !indented_or_box && !hard_wrapped_from_active_header {
            still_immediate = false;
        }
    }
    false
}

fn find_idle_composer_index(tail: &[&str]) -> Option<usize> {
    let prompt_idx = locate_idle_composer_box(tail)?;
    if has_active_turn_above(tail, prompt_idx, false) {
        return None;
    }
    Some(prompt_idx)
}

/// Detects an Antigravity CLI screen whose LLM turn has finished (idle bare/placeholder composer,
/// no active spinner/thinking/tool indicator above the composer) while one or more background
/// shell commands are still running (`1 task(s) · /tasks` footer below the composer).
pub(crate) fn idle_with_background_tasks(screen: &str) -> bool {
    let mut tail: Vec<_> = screen.trim_end().lines().rev().take(30).collect();
    tail.reverse();
    let Some(prompt_idx) = find_idle_composer_index(&tail) else {
        return false;
    };
    tail[prompt_idx + 1..]
        .iter()
        .map(|l| l.trim())
        .any(|l| !l.is_empty() && line_has_running_tasks(l))
}

/// Detects an idle CLI composer after the latest dispatched turn has ALREADY published its reply,
/// even if the background-task count was clipped/reformatted off the footer or Core stayed
/// `working` after the reply. Fails closed on any active spinner/thinking/tool indicator,
/// typed composer text, queued steer, or active-turn `esc to cancel` / `esc to interrupt` footer.
pub(crate) fn idle_composer_after_reply(screen: &str) -> bool {
    let mut tail: Vec<_> = screen.trim_end().lines().rev().take(30).collect();
    tail.reverse();
    let Some(prompt_idx) = locate_idle_composer_box(&tail) else {
        return false;
    };
    let footer = &tail[prompt_idx + 1..];
    let has_cli_footer = footer
        .iter()
        .map(|l| l.trim())
        .any(|l| !l.is_empty() && crate::core::is_composer_footer(l));
    if !has_cli_footer {
        return false;
    }
    let footer_has_cancel = footer.iter().any(|raw| {
        let lower = raw.trim().to_ascii_lowercase();
        lower.contains("esc to cancel") || lower.contains("esc to interrupt")
    });
    let footer_has_shortcuts = footer
        .iter()
        .any(|raw| raw.trim().to_ascii_lowercase().contains("? for shortcuts"));
    let footer_has_running_tasks = footer
        .iter()
        .map(|l| l.trim())
        .any(|l| !l.is_empty() && line_has_running_tasks(l));
    if !footer_has_running_tasks && footer_has_cancel {
        return false;
    }
    let shortcuts_idle_footer = footer_has_shortcuts && !footer_has_cancel;
    if has_active_turn_above(&tail, prompt_idx, shortcuts_idle_footer) {
        return false;
    }
    true
}

/// Detects Antigravity CLI's inline feedback survey banner at the bottom overlay
/// (e.g. `How's the CLI experience so far? Help us improve:` with `[0] Skip`) when no
/// active turn/spinner/tool indicator is running above it. Fails closed if the banner text
/// only appears in scrollback above a composer/reply or while a turn is active.
pub(crate) fn has_feedback_survey_banner(screen: &str) -> bool {
    let mut tail: Vec<_> = screen.trim_end().lines().rev().take(30).collect();
    tail.reverse();
    if tail.is_empty() {
        return false;
    }
    if tail.iter().any(|raw| {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        lower.contains("press up to edit queued messages")
            || (trimmed.starts_with('▸') && lower.contains("(alt+m to send immediately)"))
    }) {
        return false;
    }

    // Strip trailing empty lines, horizontal rules, and non-cancelling CLI footer lines.
    // Fail closed if the footer reports an active cancellable turn.
    let mut bottom = tail.len();
    while bottom > 0 {
        let line = tail[bottom - 1].trim();
        if line.is_empty() || crate::core::is_horizontal_rule(line) {
            bottom -= 1;
            continue;
        }
        if crate::core::is_composer_footer(line) {
            let lower = line.to_ascii_lowercase();
            if lower.contains("esc to cancel") || lower.contains("esc to interrupt") {
                return false;
            }
            bottom -= 1;
            continue;
        }
        break;
    }
    if bottom == 0 {
        return false;
    }

    fn strip_box(raw: &str) -> &str {
        raw.trim()
            .trim_matches(|c: char| matches!(c, '│' | '┃' | '║'))
            .trim()
    }
    let bottom_line = strip_box(tail[bottom - 1]);
    if bottom_line.starts_with(['>', '❯', '$']) {
        return false;
    }
    if !bottom_line.to_ascii_lowercase().contains("[0] skip") {
        return false;
    }

    let scan_start = bottom.saturating_sub(5);
    let mut banner_start = None;
    for idx in (scan_start..bottom).rev() {
        let trimmed = strip_box(tail[idx]);
        if idx + 1 < bottom
            && (crate::core::is_horizontal_rule(trimmed)
                || trimmed.starts_with(['>', '❯', '$']))
        {
            break;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("how's the cli experience so far?")
            || lower.contains("how\u{2019}s the cli experience so far?")
        {
            banner_start = Some(idx);
            break;
        }
    }
    let Some(banner_start) = banner_start else {
        return false;
    };

    // Reject any live spinner or cancel hint inside the banner lines themselves.
    if tail[banner_start..bottom].iter().any(|raw| {
        let trimmed = strip_box(raw);
        let lower = trimmed.to_ascii_lowercase();
        trimmed.chars().take(3).any(is_braille_or_quadrant_spinner)
            || lower.contains("esc to cancel")
            || lower.contains("esc to interrupt")
    }) {
        return false;
    }

    !has_active_turn_above(&tail, banner_start, false)
}

/// Detects an announcement that Antigravity CLI shows right above its empty message box (for example
/// `Introducing Gemini Helium` with `esc to dismiss`), whatever it announces. Escape also cancels a turn, so
/// this fails closed on typed text, a queued steer, a spinner or tool line, and an `esc to cancel` footer.
pub(crate) fn has_startup_notice(screen: &str) -> bool {
    let mut tail: Vec<_> = screen.trim_end().lines().rev().take(30).collect();
    tail.reverse();
    let Some(prompt_idx) = find_idle_composer_index(&tail) else {
        return false;
    };
    // The hint closes the notice. Allow a tip line between it and the message box.
    !shows_cancel_hint(&tail)
        && tail[..prompt_idx]
            .iter()
            .rev()
            .filter(|raw| raw.chars().any(char::is_alphanumeric))
            .take(3)
            .any(|raw| is_dismiss_hint(raw))
}

fn shows_cancel_hint(lines: &[&str]) -> bool {
    lines.iter().any(|raw| {
        let lower = raw.to_ascii_lowercase();
        lower.contains("esc to cancel") || lower.contains("esc to interrupt")
    })
}

/// Whether the screen still is what Antigravity CLI opens with: its header, at most announcements, and an empty
/// message box. Version 1.6.5 can report `working` while it loads, so Core counts a turn before anybody typed.
/// This tells that count from a turn that ran, which leaves its prompt and reply between the header and the box.
/// Any line it does not know there fails closed.
pub(crate) fn untouched_welcome(screen: &str) -> bool {
    let lines: Vec<&str> = screen.trim_end().lines().collect();
    let Some(prompt_idx) = find_idle_composer_index(&lines) else {
        return false;
    };
    if shows_cancel_hint(&lines) {
        return false;
    }
    let is_art = |line: &str| line.starts_with(['▀', '▄', '█']);
    let Some(title_idx) = lines[..prompt_idx].iter().position(|raw| {
        raw.trim()
            .trim_start_matches(|c: char| matches!(c, '▀' | '▄' | '█') || c.is_whitespace())
            .starts_with("Antigravity CLI ")
    }) else {
        return false;
    };
    // Nothing but the logo is above the title.
    if !lines[..title_idx].iter().map(|raw| raw.trim()).all(|line| line.is_empty() || is_art(line)) {
        return false;
    }
    // With a long folder name the account, model and folder stand below the title instead of beside the logo.
    let mut details = if is_art(lines[title_idx].trim()) { 0 } else { 3 };
    // A framed block is an announcement only when it uses one border glyph contiguously and ends with its dismiss hint.
    let mut open_frame: Option<char> = None;
    for raw in &lines[title_idx + 1..prompt_idx] {
        let line = raw.trim();
        if let Some(ch) = line.chars().next().filter(|c| matches!(c, '┃' | '│')) {
            if open_frame.is_some_and(|prev| prev != ch) {
                return false;
            }
            details = 0;
            open_frame = if is_dismiss_hint(line) { None } else { Some(ch) };
        } else if open_frame.is_some() {
            return false;
        } else if line.is_empty() {
            details = 0;
        } else if is_art(line) || crate::core::is_horizontal_rule(line) {
            details = 0;
        } else if details > 0 && !line.starts_with(['>', '❯']) {
            details -= 1;
        } else {
            return false;
        }
    }
    open_frame.is_none()
}

/// A line that says only that Escape closes something, so prose that mentions the key does not count.
fn is_dismiss_hint(raw: &str) -> bool {
    let lower = raw
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    let hint = lower.strip_prefix("press ").unwrap_or(&lower);
    hint.strip_prefix("esc to ")
        .or_else(|| hint.strip_prefix("escape to "))
        .is_some_and(|action| matches!(action, "dismiss" | "close" | "hide"))
}

/// Polls and outbox preflight must not correct an old status across an in-flight send.
pub(crate) async fn recover_footer_if_free(w: &crate::Workspace, agent: &crate::core::Terminal) -> Option<crate::core::Terminal> {
    let _turn = crate::terminal_gate(w, &agent.address, agent.created_ms, crate::TerminalAccess::Task)
        .try_write_owned().ok()?;
    recover_footer(w, agent).await
}

/// Correct Core's own state so its send-time permission gate still protects every send.
/// Re-read the launch after inspecting the screen. A different prompt or turn wins.
pub(crate) async fn recover_footer(w: &crate::Workspace, agent: &crate::core::Terminal) -> Option<crate::core::Terminal> {
    // Both repairs read a screen and go through the terminal. A holder session has neither: its structured
    // transport says whether it works.
    if agent.is_holder() { return None; }
    if artifact_footer(agent) {
        return recover_artifact_footer(w, agent).await;
    }
    if working(agent) {
        return recover_feedback_survey(w, agent).await;
    }
    None
}

async fn recover_artifact_footer(w: &crate::Workspace, agent: &crate::core::Terminal) -> Option<crate::core::Terminal> {
    let key = agent.launch_key()?;
    if !artifact_footer(agent) || !crate::core::local_address(&agent.address)
        || w.approvals.waits_on(key).ok()? { return None; }
    let screen = w.output(agent).await.ok()?;
    if !idle_artifacts(&screen.text) { return None; }
    let tty: Option<String> = w.history.reader().ok()?.query_row(
        "SELECT tty FROM antigravity_terminals t JOIN journal j ON j.id=t.launch WHERE j.launch_key=?",
        [key], |r| r.get(0)).optional().ok()?;
    let path = tty.map(PathBuf::from);
    // Launches already running at upgrade predate the terminal registration.
    #[cfg(target_os = "linux")]
    let path = path.or_else(|| fs::read_link(format!("/proc/{}/fd/1", agent.pid?)).ok());
    let path = path?;
    if !path.starts_with("/dev") || path.components().any(|c| c == std::path::Component::ParentDir) { return None; }
    let current = w.refresh_agent(agent).await.ok()?;
    if !artifact_footer(&current) || current.launch_key() != Some(key) || current.turn() != agent.turn()
        || current.pid != agent.pid || w.approvals.waits_on(key).ok()? { return None; }
    crate::gemini_agent::status::write(&path, "done", None).ok()?;
    for _ in 0..5 {
        let current = w.refresh_agent(agent).await.ok()?;
        if current.launch_key() != Some(key) { return None; }
        if !artifact_footer(&current) { return Some(current); }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    None
}

/// Defense-in-depth fallback for already-running or future Antigravity CLI sessions wedged
/// in `working` on the inline feedback survey banner (`How's the CLI experience so far? ... [0] Skip`).
/// Fails closed on active drafts, pending approvals, incomplete screens, or active turn/spinner lines,
/// and re-verifies terminal identity/turn immediately before sending key `0` (Skip).
async fn recover_feedback_survey(w: &crate::Workspace, agent: &crate::core::Terminal) -> Option<crate::core::Terminal> {
    let key = agent.launch_key()?;
    // The holder keeps no screen, and only Core presses the key.
    if agent.is_holder()
        || !working(agent)
        || w.approvals.waits_on(key).unwrap_or(true)
        || w.drafts.has_agent_draft(key).unwrap_or(true)
    {
        return None;
    }
    let screen = w.output(agent).await.ok()?;
    if !screen.is_complete() || !has_feedback_survey_banner(&screen.text) {
        return None;
    }
    let hello = w.core.identify().await.ok()?;
    if !hello.supports("terminal.keys") {
        return None;
    }
    let current = w.refresh_agent(agent).await.ok()?;
    if !working(&current)
        || current.launch_key() != Some(key)
        || current.turn() != agent.turn()
        || current.pid != agent.pid
        || w.approvals.waits_on(key).unwrap_or(true)
        || w.drafts.has_agent_draft(key).unwrap_or(true)
    {
        return None;
    }
    w.core.dismiss_antigravity_survey(&current).await.ok()?;
    for _ in 0..5 {
        let current = w.refresh_agent(agent).await.ok()?;
        if current.launch_key() != Some(key) {
            return None;
        }
        if !working(&current) {
            return Some(current);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    None
}

fn has_settings_arg(args: &[std::ffi::OsString]) -> bool {
    args.iter().any(|arg| {
        arg == "--settings"
            || arg
                .to_str()
                .is_some_and(|text| text.starts_with("--settings="))
    })
}

fn existing_trusted_workspaces(home: Option<&Path>) -> Vec<String> {
    let Some(path) = home.map(|h| h.join(".gemini/antigravity-cli/settings.json")) else {
        return Vec::new();
    };
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return Vec::new();
    }
    let Ok(settings) = serde_json::from_reader::<_, Value>(file) else {
        return Vec::new();
    };
    settings["trustedWorkspaces"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn push_unique_path(paths: &mut Vec<String>, path: &Path) {
    if let Some(text) = path.to_str()
        && !text.is_empty()
        && !paths.iter().any(|existing| existing == text)
    {
        paths.push(text.to_owned());
    }
}

fn apply_core_files_readonly(settings: &mut Value, core_files: &Path) {
    let paths = crate::service::safe_core_files_paths(core_files);
    if paths.is_empty() {
        return;
    }
    let perms = settings
        .as_object_mut()
        .expect("settings object")
        .entry("permissions")
        .or_insert_with(|| json!({}));
    let perms_obj = perms.as_object_mut().expect("permissions object");
    {
        let deny = perms_obj
            .entry("deny")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("permissions.deny array");
        for path in &paths {
            for rule in [
                format!("write_file({path}/**)"),
                format!("edit_file({path}/**)"),
            ] {
                if !deny.iter().any(|v| v.as_str() == Some(rule.as_str())) {
                    deny.push(json!(rule));
                }
            }
        }
    }
    {
        let allow = perms_obj
            .entry("allow")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("permissions.allow array");
        for path in &paths {
            let read_rule = format!("read_file({path}/**)");
            if !allow.iter().any(|v| v.as_str() == Some(read_rule.as_str())) {
                allow.push(json!(read_rule));
            }
        }
    }
}

fn session_settings(
    folder: &Path,
    home: Option<&Path>,
    auto_mode: bool,
    review_helper: bool,
    every_tool: bool,
    core_files: Option<&Path>,
) -> String {
    let mut trusted = existing_trusted_workspaces(home);
    push_unique_path(&mut trusted, folder);
    if let Ok(real) = folder.canonicalize() {
        push_unique_path(&mut trusted, &real);
    }
    let mut settings = json!({
        "trustedWorkspaces": trusted,
        "showFeedbackSurvey": false,
    });
    if review_helper {
        settings["allowNonWorkspaceAccess"] = json!(false);
        settings["artifactReviewPolicy"] = json!("always-proceed");
        // Fail closed for any unknown/mutating tool while auto-allowing read_file and hard-denying
        // shell, writes, network and MCP so an untrusted diff can neither execute nor stall on prompts.
        settings["toolPermission"] = json!("request-review");
        settings["permissions"] = json!({
            "deny": [
                "command(*)",
                "write_file(*)",
                "read_url(*)",
                "execute_url(*)",
                "download_url(*)",
                "mcp(*)"
            ],
            "allow": ["read_file(*)"]
        });
    } else {
        if every_tool {
            settings["toolPermission"] = json!("request-review");
        } else if auto_mode {
            settings["allowNonWorkspaceAccess"] = json!(true);
            settings["artifactReviewPolicy"] = json!("always-proceed");
            settings["toolPermission"] = json!("always-proceed");
        }
        if let Some(files) = core_files {
            apply_core_files_readonly(&mut settings, files);
        }
    }
    settings.to_string()
}

fn apply_session_args(
    args: &mut Vec<std::ffi::OsString>,
    folder: &Path,
    home: Option<&Path>,
    plain: bool,
    auto: bool,
    review: bool,
    every_tool: bool,
    core_files: Option<&Path>,
) {
    let review_helper = plain && review;
    let review_all = plain && every_tool && !review_helper;
    let auto_mode = plain && auto && !review_helper && !review_all;
    if !has_settings_arg(args) {
        let settings =
            session_settings(folder, home, auto_mode, review_helper, review_all, core_files);
        args.extend(["--settings".into(), settings.into()]);
    }
    if auto_mode {
        args.extend([
            "--mode".into(),
            "auto".into(),
            "--dangerously-skip-permissions".into(),
        ]);
    }
}

fn ensure_private_dir(path: &Path, error: &str) -> Result<(), Error> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if !path.symlink_metadata()?.is_dir() {
                return Err(error.into());
            }
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

const HOOKS_MAX_BYTES: usize = 256 * 1024;
const HOOKS_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn lock_advisory_file(
    file: &fs::File,
    timeout: std::time::Duration,
    timeout_error: &str,
) -> Result<(), Error> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return Err(timeout_error.into());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

fn lock_hooks_file(file: &fs::File, timeout: std::time::Duration) -> Result<(), Error> {
    lock_advisory_file(
        file,
        timeout,
        "Timed out waiting for Antigravity hooks.json lock.",
    )
}

fn install_hook_in(
    dir: &Path,
    name: &str,
    definition: Value,
    dir_error: &str,
    file_error: &str,
) -> Result<(), Error> {
    ensure_private_dir(dir, dir_error)?;
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(".swarmhub-hooks.lock"))?;
    lock_advisory_file(
        &lock_file,
        HOOKS_LOCK_TIMEOUT,
        "Timed out waiting for Antigravity hooks.json lock.",
    )?;
    let path = dir.join("hooks.json");
    let mut hooks: serde_json::Map<String, Value> = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => {
            let meta = file.metadata()?;
            if !meta.is_file() || meta.len() > HOOKS_MAX_BYTES as u64 {
                return Err(file_error.into());
            }
            let mut text = String::new();
            file.take(HOOKS_MAX_BYTES as u64 + 1)
                .read_to_string(&mut text)?;
            if text.len() > HOOKS_MAX_BYTES {
                return Err(file_error.into());
            }
            if text.trim().is_empty() {
                Default::default()
            } else {
                serde_json::from_str(&text)?
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(e) => return Err(e.into()),
    };
    if hooks.get(name) == Some(&definition) {
        return Ok(());
    }
    hooks.insert(name.to_owned(), definition);
    let serialized = serde_json::to_vec_pretty(&hooks)?;
    if serialized.len() > HOOKS_MAX_BYTES {
        return Err(file_error.into());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serialized)?;
    tmp.flush()?;
    tmp.persist(path)?;
    Ok(())
}

const APPROVAL_TOOL_MATCHER: &str = "run_command|write_file|edit_file|write_to_file|replace_file_content|multi_replace_file_content|call_mcp_tool|read_url_content";

fn install_hook(folder: &Path, exe: &str, every_tool: bool, approvals: bool) -> Result<(), Error> {
    let dir = folder.join(".agents");
    let quoted = agent::shell_quote(exe);
    let activity = format!("{quoted} tool-activity");
    let mut pre_all = vec![json!({
        "type": "command",
        "command": activity,
        "timeout": agent::TOOL_HOOK_SECONDS
    })];
    if every_tool {
        pre_all.push(json!({
            "type": "command",
            "command": format!("{quoted} review-antigravity-tool || exit 2"),
            "timeout": 55
        }));
    }
    let mut pre_tool = vec![json!({
        "matcher": "*",
        "hooks": pre_all
    })];
    if approvals && !every_tool {
        pre_tool.push(json!({
            "matcher": APPROVAL_TOOL_MATCHER,
            "hooks": [{
                "type": "command",
                "command": format!("{quoted} review-antigravity-permission"),
                "timeout": 55
            }]
        }));
    }
    let definition = json!({
        "SessionStart": [{
            "type": "command",
            "command": format!("{quoted} antigravity-session"),
            "timeout": 10
        }],
        "PreToolUse": pre_tool,
        "PostToolUse": [{
            "matcher": "*",
            "hooks": [{
                "type": "command",
                "command": format!("{quoted} tool-activity"),
                "timeout": agent::TOOL_HOOK_SECONDS
            }]
        }],
        "Stop": [{
            "type": "command",
            "command": format!("{quoted} antigravity-reply"),
            "timeout": agent::REPLY_HOOK_SECONDS
        }]
    });
    install_hook_in(
        &dir,
        HOOK,
        definition,
        "Expected a workspace .agents directory.",
        "Unable to read workspace hooks.json.",
    )
}

fn helper_hook_command(subcommand: &str) -> String {
    format!(
        "case \"${{{HELPER_ENV}}}:${{{HOOK_EXE_ENV}}}\" in 1:/*) exec \"${HOOK_EXE_ENV}\" {subcommand};; *) printf '{{}}\\n';; esac"
    )
}

fn helper_tool_review_command() -> String {
    let review_env = agent::TOOL_REVIEW_ENV;
    format!(
        "case \"${{{HELPER_ENV}}}:${{{review_env}}}:${{{HOOK_EXE_ENV}}}\" in 1:1:/*) \"${HOOK_EXE_ENV}\" review-antigravity-tool || exit 2;; 1:1:*) printf '{{\"decision\":\"deny\",\"reason\":\"SwarmHub could not locate its approval hook.\"}}\\n';; *) printf '{{}}\\n';; esac"
    )
}

fn helper_permission_command() -> String {
    let review_env = agent::TOOL_REVIEW_ENV;
    format!(
        "case \"${{{HELPER_ENV}}}:${{{HELPER_APPROVALS_ENV}}}:${{{review_env}}}:${{{HOOK_EXE_ENV}}}\" in 1:1:1:*) printf '{{}}\\n';; 1:1:*:/*) exec \"${HOOK_EXE_ENV}\" review-antigravity-permission;; *) printf '{{}}\\n';; esac"
    )
}

/// Installs an opt-in helper hook in `~/.gemini/config/hooks.json` so helper launches in
/// default agent folders, `--here` project checkouts, `--worktree` repos, or `--review`
/// folders capture replies without writing `.agents/` files into those directories.
/// Non-helper Antigravity sessions do not set `SWARMHUB_ANTIGRAVITY_HELPER` and skip it.
fn install_helper_hook(home: &Path) -> Result<(), Error> {
    if !home.is_absolute() {
        return Err("Missing home directory.".into());
    }
    let gemini = home.join(".gemini");
    ensure_private_dir(&gemini, "Expected a ~/.gemini directory.")?;
    let config = gemini.join("config");
    let definition = json!({
        "SessionStart": [{
            "type": "command",
            "command": helper_hook_command("antigravity-session"),
            "timeout": 10
        }],
        "PreToolUse": [
            {
                "matcher": "*",
                "hooks": [
                    {
                        "type": "command",
                        "command": helper_hook_command("tool-activity"),
                        "timeout": agent::TOOL_HOOK_SECONDS
                    },
                    {
                        "type": "command",
                        "command": helper_tool_review_command(),
                        "timeout": 55
                    }
                ]
            },
            {
                "matcher": APPROVAL_TOOL_MATCHER,
                "hooks": [{
                    "type": "command",
                    "command": helper_permission_command(),
                    "timeout": 55
                }]
            }
        ],
        "PostToolUse": [{
            "matcher": "*",
            "hooks": [{
                "type": "command",
                "command": helper_hook_command("tool-activity"),
                "timeout": agent::TOOL_HOOK_SECONDS
            }]
        }],
        "Stop": [{
            "type": "command",
            "command": helper_hook_command("antigravity-reply"),
            "timeout": agent::REPLY_HOOK_SECONDS
        }]
    });
    install_hook_in(
        &config,
        HELPER_HOOK,
        definition,
        "Expected a ~/.gemini/config directory.",
        "Unable to read ~/.gemini/config/hooks.json.",
    )
}

const BROWSER_PLUGIN: &str = "swarmhub";

fn browser_manifest() -> Value {
    json!({"name": BROWSER_PLUGIN, "version": "1.0.0", "description": "SwarmHub: this bot's own browser (Browser Box)."})
}

/// Whether the plugin folder holds only what SwarmHub's legacy workspace plugin wrote: the person may have
/// a plugin of their own called `swarmhub`, and that one is never changed or removed.
fn browser_plugin_is_ours(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    let read = |name: &str| fs::read(dir.join(name)).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { return false };
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    // A temporary file left by a write that stopped halfway is ours too.
    if names.iter().any(|name| !matches!(name.as_str(), "plugin.json" | "mcp_config.json") && !name.starts_with(".tmp")) {
        return false;
    }
    let manifest_ok = !names.iter().any(|n| n == "plugin.json") || read("plugin.json") == Some(browser_manifest());
    let config_ok = !names.iter().any(|n| n == "mcp_config.json")
        || read("mcp_config.json").is_some_and(|config| {
            let servers = &config["mcpServers"];
            config.as_object().is_some_and(|o| o.len() == 1)
                && servers.as_object().is_some_and(|o| o.len() == 1)
                && servers["browser"]["command"].is_string()
                && servers["browser"]["args"] == json!(["mcp-browser"])
        });
    manifest_ok && config_ok
}

static GLOBAL_MCP_CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const MCP_CONFIG_MAX_BYTES: usize = 1024 * 1024;

/// Antigravity reads the global MCP config even when its workspace plugin loader
/// requires sign-in. Each SwarmHub MCP server enforces its own session access.
fn install_global_mcp(home: &Path, exe: &str, browser: bool) -> Result<(), Error> {
    if !home.is_absolute() {
        return Err("Missing home directory.".into());
    }
    let _guard = GLOBAL_MCP_CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let gemini = home.join(".gemini");
    ensure_private_dir(&gemini, "Expected a ~/.gemini directory.")?;
    let config_dir = gemini.join("config");
    ensure_private_dir(&config_dir, "Expected a ~/.gemini/config directory.")?;
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(config_dir.join(".swarmhub-mcp-config.lock"))?;
    lock_advisory_file(
        &lock_file,
        HOOKS_LOCK_TIMEOUT,
        "Timed out waiting for Antigravity mcp_config.json lock.",
    )?;
    let path = config_dir.join("mcp_config.json");
    let (existing_perms, mut root) = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => {
            let meta = file.metadata()?;
            if !meta.is_file() || meta.len() > MCP_CONFIG_MAX_BYTES as u64 {
                eprintln!(
                    "Antigravity: {} is not a regular file within {} bytes; skipping MCP registration.",
                    path.display(),
                    MCP_CONFIG_MAX_BYTES,
                );
                return Ok(());
            }
            let perms = meta.permissions();
            let mut bytes = Vec::new();
            file.take(MCP_CONFIG_MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MCP_CONFIG_MAX_BYTES {
                eprintln!(
                    "Antigravity: {} exceeds {} bytes; skipping MCP registration.",
                    path.display(),
                    MCP_CONFIG_MAX_BYTES,
                );
                return Ok(());
            }
            let root = if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                json!({})
            } else {
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(val) => val,
                    Err(err) => {
                        eprintln!(
                            "Antigravity: {} contains malformed JSON ({err}); skipping MCP registration.",
                            path.display(),
                        );
                        return Ok(());
                    }
                }
            };
            (Some(perms), root)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (None, json!({})),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            eprintln!(
                "Antigravity: {} is a symlink; skipping MCP registration.",
                path.display(),
            );
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };
    let Some(root_obj) = root.as_object_mut() else {
        eprintln!(
            "Antigravity: {} is not a JSON object; skipping MCP registration.",
            path.display(),
        );
        return Ok(());
    };
    let Some(servers) = root_obj
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        eprintln!(
            "Antigravity: mcpServers in {} is not a JSON object; skipping MCP registration.",
            path.display(),
        );
        return Ok(());
    };
    let mut changed = false;
    for (name, subcommand) in [("swarmhub", "mcp"), (crate::browser_box::SERVER, "mcp-browser")] {
        if name == crate::browser_box::SERVER && !browser {
            continue;
        }
        let args = json!([subcommand]);
        let desired = json!({"command": exe, "args": args});
        if let Some(existing) = servers.get(name) {
            if existing == &desired {
                continue;
            }
            if existing.get("args") != Some(&args) {
                eprintln!("Antigravity: custom MCP entry {name} in {} was preserved.", path.display());
                continue;
            }
        }
        servers.insert(name.to_string(), desired);
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(&config_dir)?;
    serde_json::to_writer_pretty(&mut tmp, &root)?;
    tmp.flush()?;
    if let Some(perms) = existing_perms {
        tmp.as_file().set_permissions(perms)?;
    }
    tmp.persist(path)?;
    Ok(())
}

/// Removes the legacy workspace browser plugin so it cannot collide with the global entry.
fn remove_legacy_browser_plugin(folder: &Path) -> Result<(), Error> {
    let dir = folder.join(".agents/plugins").join(BROWSER_PLUGIN);
    if dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        if browser_plugin_is_ours(&dir) {
            fs::remove_dir_all(&dir)?;
        } else {
            eprintln!("Antigravity: {} is not SwarmHub's browser plugin; left as it is.", dir.display());
        }
    }
    Ok(())
}

/// Whether `agent` is an Antigravity CLI launch.
pub(crate) fn is_antigravity_launch(
    history: &history::History,
    agent: &crate::core::Terminal,
) -> bool {
    if agent
        .template
        .as_deref()
        .is_some_and(|t| t == crate::runtimes::ANTIGRAVITY_TEMPLATE || t == "antigravity" || crate::ai_accounts::stock_template(t) == Some(crate::runtimes::ANTIGRAVITY_TEMPLATE))
    {
        return true;
    }
    let Some(key) = agent.launch_key() else {
        return false;
    };
    history.db().is_ok_and(|db| {
        db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM journal l
                WHERE l.launch_key = ?1
                  AND (
                      l.launch_template = ?2
                      OR json_extract(CASE WHEN json_valid(l.launch_runtime) THEN l.launch_runtime END, '$.harness') = 'Antigravity CLI'
                      OR EXISTS(SELECT 1 FROM antigravity_terminals t WHERE t.launch = l.id)
                  )
            )",
            params![key, crate::runtimes::ANTIGRAVITY_TEMPLATE],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
    })
}

/// Whether this launch is an Antigravity bot that expects `swarmhub_browser` MCP tools to load.
pub(crate) fn browser_mcp_expected(
    history: &history::History,
    agent: &crate::core::Terminal,
) -> bool {
    let Some(key) = agent.launch_key() else {
        return false;
    };
    is_antigravity_launch(history, agent) && crate::browser_box::browser_for(history.file(), key)
}

/// Number of `.json` tool schema files in `~/.gemini/antigravity-cli/mcp/<server>/` modified at or after `created_ms`.
pub(crate) fn mcp_cache_fresh_count(home: &Path, server: &str, created_ms: u64) -> usize {
    let dir = home.join(".gemini/antigravity-cli/mcp").join(server);
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let since = std::time::UNIX_EPOCH + std::time::Duration::from_millis(created_ms);
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".json")
                && !name.starts_with(".tmp")
                && entry
                    .metadata()
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .is_some_and(|mtime| mtime >= since)
        })
        .count()
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    conversation_id: String,
    #[serde(default)]
    workspace_paths: Vec<PathBuf>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default, alias = "userPrompt", alias = "lastUserInput")]
    prompt: Option<String>,
}

impl Session {
    fn belongs_to(&self, db: &Path, launch: &str, folder: &Path) -> bool {
        let in_workspace = folder.canonicalize().is_ok_and(|real| {
            if !self.workspace_paths.is_empty() {
                self.workspace_paths
                    .iter()
                    .any(|p| p.canonicalize().is_ok_and(|path| path == real))
            } else {
                self.cwd
                    .as_ref()
                    .is_some_and(|p| p.canonicalize().is_ok_and(|path| path == real))
            }
        });
        valid_id(&self.conversation_id)
            && in_workspace
            && workspace_allowed(db, launch, folder).unwrap_or(false)
    }
}

fn recorded_terminal_tty(db: &Path, launch: &str) -> Option<String> {
    run_readonly(db, true, |conn| {
        conn.query_row(
            "SELECT tty FROM antigravity_terminals t JOIN journal j ON j.id=t.launch WHERE j.launch_key=?1",
            [launch],
            |r| r.get::<_, String>(0),
        )
        .optional()
    })
    .ok()
    .flatten()
}

fn hook_process_allowed(db: &Path, launch: &str) -> bool {
    let tty = recorded_terminal_tty(db, launch);
    let matcher =
        agent::process_guard::AgentMatcher::antigravity(env::var_os("SWARMHUB_ANTIGRAVITY_BIN"));
    agent::process_guard::verify_current_process(ROOT_PID_ENV, tty.as_deref(), &matcher)
}

#[cfg(test)]
fn hook_ancestry_allowed(
    db: &Path,
    launch: &str,
    ancestors: &[agent::process_guard::ProcessInfo],
    root_pid_env: Option<std::ffi::OsString>,
    bin_env: Option<std::ffi::OsString>,
) -> bool {
    let Ok(expected_root_pid) = agent::process_guard::parse_root_pid(root_pid_env) else {
        return false;
    };
    let tty = recorded_terminal_tty(db, launch);
    let matcher = agent::process_guard::AgentMatcher::antigravity(bin_env);
    agent::process_guard::verify_ancestry(ancestors, expected_root_pid, tty.as_deref(), &matcher)
}

/// A new conversation has no Stop/usage snapshot yet. Bind only the session
/// supplied by the hook running inside this launch's own allowed workspace.
pub fn session_hook() -> Result<(), Error> {
    // Start telemetry is optional. A busy database must not veto a user prompt.
    if !matches!(record_session_hook(), Ok(false)) {
        refresh_usage();
    }
    println!("{{}}");
    Ok(())
}

fn record_session_hook() -> Result<bool, Error> {
    let Ok((db, launch)) = agent::session() else {
        return Ok(true);
    };
    let Some(folder) = env::var_os(WORKSPACE).map(PathBuf::from) else {
        return Ok(true);
    };
    if !hook_process_allowed(&db, &launch) {
        return Ok(false);
    }
    let Ok(raw) = agent::read_input(1024 * 1024) else {
        return Ok(true);
    };
    let home = PathBuf::from(env::var_os("HOME").ok_or("Missing home directory.")?);
    record_session_input(&db, &launch, &folder, &home, &raw)?;
    Ok(true)
}

fn record_session_input(
    db: &Path,
    launch: &str,
    folder: &Path,
    home: &Path,
    raw: &str,
) -> Result<(), Error> {
    if let Ok(session) = serde_json::from_str::<Session>(raw)
        && session.belongs_to(db, launch, folder)
    {
        bind_session(db, launch, &session, home)?;
    }
    Ok(())
}

fn upsert_antigravity_session(
    tx: &rusqlite::Transaction<'_>,
    launch: &str,
    conversation_id: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO antigravity_sessions(launch,conversation) SELECT id,?2 FROM journal WHERE launch_key=?1
         ON CONFLICT(launch) DO UPDATE SET conversation=excluded.conversation",
        params![launch, conversation_id],
    )?;
    Ok(())
}

fn bind_session(db: &Path, launch: &str, session: &Session, home: &Path) -> Result<(), Error> {
    run_hook_write(db, true, |connection| {
        if !acp::matches_session(connection, launch, &session.conversation_id)? {
            return Err("Wrong ACP conversation".into());
        }
        let snapshot = snapshot(home, &session.conversation_id);
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        upsert_antigravity_session(&tx, launch, &session.conversation_id)?;
        if let Some((cursor, last_input)) = snapshot {
            let now_ms = history::now();
            if let Some(prompt) = session.prompt.as_deref().filter(|p| !p.is_empty()) {
                let hash = format!("{:x}", Sha256::digest(prompt));
                let existing = last_input.filter(|input| input.hash == hash);
                // Providers may run the session/submit hook before or after appending USER_INPUT.
                // If that input demonstrably postdates dispatch (or is step 0 of a brand-new
                // conversation within the same whole second), include it in the scan.
                // A same-second pre-existing later input has ambiguous ordering; keep the cursor.
                tx.execute(
                    "UPDATE antigravity_dispatches SET conversation=?2,
                         after_step=CASE WHEN ?6>=dispatched_ms OR (?7=0 AND ?6>=dispatched_ms-999) THEN ?7-1 ELSE ?5 END
                     WHERE task=(SELECT min(d.task) FROM antigravity_dispatches d JOIN journal t ON t.id=d.task
                         WHERE d.launch=?1 AND d.conversation IS NULL AND d.prompt_hash=?3
                           AND d.dispatched_ms BETWEEN ?4-135000 AND ?4 AND t.state IN ('pending','start_not_observed','sent')
                           AND NOT EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=d.task)
                           AND NOT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=d.task)
                           AND NOT EXISTS (SELECT 1 FROM journal WHERE answers_task=d.task)
                         HAVING count(*)=1)",
                    params![launch, session.conversation_id, hash, now_ms, cursor,
                        existing.as_ref().map(|i| i.at_ms), existing.as_ref().map(|i| i.index)],
                )?;
            } else if let Some(input) = last_input {
                // SessionStart in agy 1.5.31 may fire after step 0 USER_INPUT without repeating the prompt.
                tx.execute(
                    "UPDATE antigravity_dispatches SET conversation=?2,
                         after_step=CASE WHEN ?5>=dispatched_ms OR (?6=0 AND ?5>=dispatched_ms-999) THEN ?6-1 ELSE ?7 END
                     WHERE task=(SELECT min(d.task) FROM antigravity_dispatches d JOIN journal t ON t.id=d.task
                         WHERE d.launch=?1 AND d.conversation IS NULL AND d.prompt_hash=?3
                           AND d.dispatched_ms BETWEEN ?4-135000 AND ?4 AND t.state IN ('pending','start_not_observed','sent')
                           AND NOT EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=d.task)
                           AND NOT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=d.task)
                           AND NOT EXISTS (SELECT 1 FROM journal WHERE answers_task=d.task)
                         HAVING count(*)=1)",
                    params![launch, session.conversation_id, input.hash, now_ms, input.at_ms, input.index, cursor],
                )?;
            } else if cursor == -1 {
                // Brand-new conversation before transcript creation: bind the sole recent unbound dispatch
                // with after_step = -1 so step 0 is unambiguously recognized as post-dispatch.
                tx.execute(
                    "UPDATE antigravity_dispatches SET conversation=?2, after_step=-1
                     WHERE task=(SELECT min(d.task) FROM antigravity_dispatches d JOIN journal t ON t.id=d.task
                         WHERE d.launch=?1 AND d.conversation IS NULL
                           AND d.dispatched_ms BETWEEN ?3-135000 AND ?3 AND t.state IN ('pending','start_not_observed','sent')
                           AND NOT EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=d.task)
                           AND NOT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=d.task)
                           AND NOT EXISTS (SELECT 1 FROM journal WHERE answers_task=d.task)
                         HAVING count(*)=1)",
                    params![launch, session.conversation_id, now_ms],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    })
}

const START_LIMIT: u64 = 128 * 1024;

fn transcript_path(home: &Path, id: &str) -> Option<PathBuf> {
    if !valid_id(id) {
        return None;
    }
    Some(
        home.join(".gemini/antigravity-cli/brain")
            .canonicalize()
            .ok()?
            .join(id)
            .join(LOGS)
            .join("transcript.jsonl"),
    )
}

fn compact_path(home: &Path, id: &str) -> Option<PathBuf> {
    let path = transcript_path(home, id)?;
    (path.canonicalize().ok().as_ref() == Some(&path)).then_some(path)
}

fn snapshot(home: &Path, id: &str) -> Option<(i64, Option<Input>)> {
    snapshot_with_input(home, id, true)
}

fn snapshot_cursor(home: &Path, id: &str) -> Option<i64> {
    snapshot_with_input(home, id, false).map(|(index, _)| index)
}

fn snapshot_with_input(home: &Path, id: &str, include_input: bool) -> Option<(i64, Option<Input>)> {
    if !valid_id(id) {
        return None;
    }
    let brain = match home.join(".gemini/antigravity-cli/brain").canonicalize() {
        Ok(real) => real,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some((-1, None)),
        Err(_) => return None,
    };
    let path = brain.join(id).join(LOGS).join("transcript.jsonl");
    match path.canonicalize() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some((-1, None)),
        Ok(real) if real == path => (),
        _ => return None,
    }
    let log = Transcript::read(&path, START_LIMIT).ok()??;
    if log.bytes.is_empty() {
        return Some((-1, None));
    }
    if !log.bytes.ends_with(b"\n") {
        return None;
    }
    let last = log.lines().rev().find(|line| !line.is_empty())?;
    let step = serde_json::from_slice::<Value>(last).ok()?;
    let index = step["step_index"].as_i64()?;
    // SessionStart can fire after step 1+ has already been appended; inspect earlier
    // lines via turn_input so a matching step 0 USER_INPUT is not masked by cursor >= 1.
    let last_input = if include_input {
        turn_input(&log, index, &path)
    } else {
        None
    };
    Some((index, last_input))
}

struct Input {
    index: i64,
    at_ms: i64,
    hash: String,
}

fn user_input(step: &Value) -> Option<Input> {
    if step["type"] != "USER_INPUT" || step["source"] != "USER_EXPLICIT" || step["status"] != "DONE"
    {
        return None;
    }
    let raw = step["content"].as_str()?;
    // The compact transcript may truncate later settings while retaining the
    // entire user request. A clipped request cannot match the dispatch hash.
    let text = if let Some(request) = raw.strip_prefix("<USER_REQUEST>\n") {
        request.rsplit_once("\n</USER_REQUEST>")?.0
    } else {
        raw
    };
    let at = chrono::DateTime::parse_from_rfc3339(step["created_at"].as_str()?).ok()?;
    Some(Input {
        index: step["step_index"].as_i64().filter(|n| *n >= 0)?,
        at_ms: at.timestamp_millis(),
        hash: format!("{:x}", Sha256::digest(text)),
    })
}

/// Newest input on or before a specific model step. An unreadable intervening
/// record could be another user turn, so it breaks the chain of evidence.
fn input_step(log: &Transcript, end: i64) -> Option<Value> {
    for line in log.lines().rev().filter(|l| !l.is_empty()) {
        let step: Value = serde_json::from_slice(line).ok()?;
        if step["step_index"].as_i64()? > end {
            continue;
        }
        if step["type"].as_str()? == "USER_INPUT" {
            return Some(step);
        }
    }
    None
}

fn turn_input(log: &Transcript, end: i64, compact: &Path) -> Option<Input> {
    let step = input_step(log, end)?;
    if !step["truncated_fields"]
        .as_array()
        .is_some_and(|fields| fields.iter().any(|f| f == "content"))
    {
        return user_input(&step);
    }
    let full = compact.with_file_name("transcript_full.jsonl");
    if full.canonicalize().ok().as_ref() != Some(&full) {
        return None;
    }
    let full_log = Transcript::read(&full, REPLY_LIMIT).ok()??;
    let index = step["step_index"].as_i64()?;
    let full_step = input_step(&full_log, index)?;
    if full_step["step_index"] != index
        || full_step["created_at"] != step["created_at"]
        || full_step["truncated_fields"]
            .as_array()
            .is_some_and(|f| f.iter().any(|v| v == "content"))
    {
        return None;
    }
    user_input(&full_step)
}

/// The input that began the turn `end` belongs to. A guardrail typed into a running turn is a `USER_INPUT`
/// too, but it never had a dispatch: a reply after it still answers the request before it.
fn root_input(log: &Transcript, mut end: i64, compact: &Path) -> Option<Input> {
    loop {
        let step = input_step(log, end)?;
        let index = step["step_index"].as_i64()?;
        if !is_mid_turn_guard_steer(step["content"].as_str()) {
            return turn_input(log, index, compact);
        }
        end = index.checked_sub(1)?;
    }
}

/// Whether `input` is the first request after a dispatch's pre-send step, so its turn is that dispatch's turn.
fn first_request_after(log: &Transcript, after_step: i64, input: &Input) -> bool {
    let mut parsed = log
        .lines()
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .peekable();
    if log.partial {
        // If truncation dropped steps after `after_step`, an intervening USER_INPUT may be missing.
        let Some(first_index) = parsed.peek().and_then(|step| step["step_index"].as_i64()) else {
            return false;
        };
        if first_index > after_step + 1 {
            return false;
        }
    }
    parsed
        .filter(|step| step["type"] == "USER_INPUT" && !is_mid_turn_guard_steer(step["content"].as_str()))
        .filter_map(|step| step["step_index"].as_i64())
        .find(|index| *index > after_step)
        == Some(input.index)
}

pub(crate) struct Dispatch {
    launch: String,
    conversation: Option<String>,
    home: PathBuf,
    task: Option<i64>,
    after_step: Option<i64>,
    at_ms: i64,
    hash: String,
}

pub(crate) fn account_home(journal: &Path, template: Option<&str>, home: &Path) -> PathBuf {
    template.filter(|name| crate::ai_accounts::stock_template(name) == Some(crate::runtimes::ANTIGRAVITY_TEMPLATE))
        .and_then(|name| crate::ai_accounts::credential_dir(journal, name))
        .unwrap_or_else(|| home.to_owned())
}

/// The home with the transcripts of a launch: its private one while an ACP review runs, else that of its account.
pub(crate) fn transcript_home(journal: &Path, key: Option<&str>, template: Option<&str>, home: &Path) -> PathBuf {
    key.filter(|key| crate::helpers::tmp::valid_id(key))
        .map(|key| crate::helpers::tmp::root_dir(journal).join(key).join(REVIEW_HOME))
        .filter(|private| private.symlink_metadata().is_ok_and(|meta| meta.is_dir()))
        .and_then(|private| private.canonicalize().ok())
        .unwrap_or_else(|| account_home(journal, template, home))
}

/// Records the initial cold-launch prompt in `antigravity_dispatches` for Antigravity CLI
/// sessions (including helpers and non-warm bots) so transcript recovery (`recover_replies`)
/// can deterministically recover a completed turn if the `Stop` hook misses or fails.
pub(crate) fn record_launch_dispatch(
    history: &history::History,
    launch_key: &str,
    task: i64,
    prompt: &str,
) {
    if prompt.is_empty() {
        return;
    }
    let hash = format!("{:x}", Sha256::digest(prompt));
    let at_ms = history::now();
    if let Err(err) = history::run_queued_write_with_budget(
        history.file(),
        HOOK_WRITE_RETRY_BUDGET,
        |conn| {
            let is_antigravity: bool = conn.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM journal
                     WHERE id = ?1 AND launch_key = ?2
                       AND (
                           launch_template = ?3
                           OR json_extract(CASE WHEN json_valid(launch_runtime) THEN launch_runtime END, '$.harness') = 'Antigravity CLI'
                       )
                 )",
                params![task, launch_key, crate::runtimes::ANTIGRAVITY_TEMPLATE],
                |r| r.get(0),
            )?;
            if !is_antigravity {
                return Ok(());
            }
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT OR REPLACE INTO antigravity_dispatches(task,launch,conversation,dispatched_ms,after_step,prompt_hash)
                 VALUES (?1,?2,NULL,?3,-1,?4)",
                params![task, launch_key, at_ms, hash],
            )?;
            tx.commit()
        },
    ) {
        eprintln!(
            "Antigravity: failed to record cold-launch dispatch for task {task} ({launch_key}): {err}"
        );
    }
}

impl Dispatch {
    pub(crate) fn begin(
        history: &history::History,
        agent: &crate::core::Terminal,
        task: Option<i64>,
        prompt: &str,
    ) -> Option<Self> {
        Self::begin_at(
            history,
            agent.launch_key()?,
            task,
            prompt,
            account_home(history.file(), agent.template.as_deref(), Path::new(&env::var_os("HOME")?)),
        )
    }

    fn begin_at(
        history: &history::History,
        key: &str,
        task: Option<i64>,
        prompt: &str,
        home: PathBuf,
    ) -> Option<Self> {
        let db = history.db().ok()?;
        let conversation: Option<String> = db
            .query_row(
                "SELECT coalesce(s.conversation,l.usage_thread) FROM journal l
             LEFT JOIN antigravity_sessions s ON s.launch=l.id
             WHERE l.launch_key=? AND json_extract(CASE WHEN json_valid(l.launch_runtime)
                THEN l.launch_runtime END,'$.harness')='Antigravity CLI'",
                [key],
                |r| r.get(0),
            )
            .optional()
            .ok()??;
        drop(db);
        let after_step = conversation.as_deref().and_then(|id| snapshot_cursor(&home, id));
        // after_step proves input ordering only. Drain completed turns before
        // another USER_INPUT can hide the last reply from a late Stop.
        if let Some(id) = conversation.as_deref()
            && let Some(path) = compact_path(&home, id)
            && let Err(err) = drain_replies(history.file(), key, id, &path)
        {
            // Keep the dispatch boundary, but invalidate cached scans even if
            // only the full transcript changes before the next poll.
            RECOVERY_RETRY.fetch_add(1, Ordering::Relaxed);
            eprintln!("Antigravity reply recovery before dispatch will retry on poll: {err}");
        }
        let hash = format!("{:x}", Sha256::digest(prompt));
        let at_ms = history::now();
        if let Some(task) = task {
            history.db().ok()?.execute(
                "INSERT OR REPLACE INTO antigravity_dispatches(task,launch,conversation,dispatched_ms,after_step,prompt_hash)
                 VALUES (?,?,?,?,?,?)", params![task,key,conversation,at_ms,after_step,hash],
            ).ok()?;
        }
        Some(Self {
            launch: key.into(),
            conversation,
            home,
            task,
            after_step,
            at_ms,
            hash,
        })
    }

    pub(crate) fn observed(&self, history: &history::History) -> bool {
        let bound = history.db().ok().and_then(|db| db.query_row(
            "SELECT coalesce(s.conversation,l.usage_thread) FROM journal l LEFT JOIN antigravity_sessions s ON s.launch=l.id
             WHERE l.launch_key=?", [&self.launch], |r| r.get::<_,Option<String>>(0),
        ).ok().flatten());
        let Some(id) = bound.filter(|id| self.conversation.as_ref().is_none_or(|old| old == id))
        else {
            return false;
        };
        let Some(path) = compact_path(&self.home, &id) else {
            return false;
        };
        let Some(log) = Transcript::read(&path, START_LIMIT).ok().flatten() else {
            return false;
        };
        // Require a complete appended record. The provider timestamps to seconds.
        if !log.bytes.ends_with(b"\n") {
            return false;
        }
        let after_step = self.after_step.or_else(|| history.db().ok()?.query_row(
            "SELECT after_step FROM antigravity_dispatches WHERE task=? AND launch=? AND conversation=? AND dispatched_ms=?",
            params![self.task,self.launch,id,self.at_ms], |r| r.get::<_,Option<i64>>(0),
        ).optional().ok().flatten().flatten());
        turn_input(&log, i64::MAX, &path).is_some_and(|input| {
            input.hash == self.hash
                && input.at_ms <= history::now()
                && input.at_ms >= self.at_ms - 999
                && after_step.map_or(input.at_ms >= self.at_ms || input.index == 0, |n| input.index > n)
        })
    }
}

/// How long a send that Core lost track of may take to show up in the transcript, and between two looks.
const LATE_INPUT_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
const LATE_INPUT_LOOK: std::time::Duration = std::time::Duration::from_millis(200);

impl Dispatch {
    /// `observed`, for a send whose outcome Core could not tell. Waits a moment for the input, but only in a
    /// conversation that already had steps to read before the send: a first turn has no transcript to wait for.
    pub(crate) async fn observed_late(&self, history: &history::History) -> bool {
        let waits = self.after_step.is_some_and(|step| step >= 0);
        let until = tokio::time::Instant::now() + LATE_INPUT_WAIT;
        loop {
            if self.observed(history) {
                return true;
            }
            if !waits || tokio::time::Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(LATE_INPUT_LOOK).await;
        }
    }
}

fn pending_truncated_user_input(log: &Transcript, after_step: i64) -> bool {
    let Some(step) = input_step(log, i64::MAX) else {
        return false;
    };
    step["source"] == "USER_EXPLICIT"
        && step["status"] == "DONE"
        && step["step_index"].as_i64().is_some_and(|n| n > after_step)
        && step["truncated_fields"]
            .as_array()
            .is_some_and(|fields| fields.iter().any(|f| f == "content"))
}

fn file_ends_with_newline(path: &Path) -> bool {
    let Ok(mut file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    if file.seek(SeekFrom::End(-1)).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).is_ok() && byte[0] == b'\n'
}

/// Lightweight, DB-free transcript acceptance probe owned by the `agy_acp` sole writer
/// (`dispatch::structured::serve`). Proves that `agy acp --stdio` has received and durably
/// committed this exact `session/prompt` turn as a complete `USER_INPUT` record
/// (`source == "USER_EXPLICIT"`, `status == "DONE"`, exact SHA-256 prompt match, and
/// `step_index` strictly greater than the pre-send cursor) before the first LLM token arrives.
///
/// Fails closed on any missing file, incomplete line, symlink mismatch, stale step, or hash mismatch.
pub(crate) struct AcpAcceptProbe {
    home: PathBuf,
    session: String,
    after_step: i64,
    dispatched_ms: i64,
    hash: String,
    last_len: u64,
    awaiting_full: bool,
    last_full_len: u64,
}

impl AcpAcceptProbe {
    pub(crate) fn begin(home: PathBuf, session: &str, prompt: &str) -> Option<Self> {
        if !valid_id(session) {
            return None;
        }
        let after_step = snapshot_cursor(&home, session)?;
        let last_len = match transcript_path(&home, session) {
            Some(path) => match fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink()
                        || !meta.file_type().is_file()
                        || path.canonicalize().ok().as_ref() != Some(&path)
                    {
                        return None;
                    }
                    meta.len()
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
                Err(_) => return None,
            },
            None => 0,
        };
        Some(Self {
            home,
            session: session.to_owned(),
            after_step,
            dispatched_ms: history::now(),
            hash: format!("{:x}", Sha256::digest(prompt)),
            last_len,
            awaiting_full: false,
            last_full_len: 0,
        })
    }

    pub(crate) fn observed(&mut self) -> bool {
        let Some(path) = compact_path(&self.home, &self.session) else {
            return false;
        };
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return false;
        }
        let len = meta.len();
        if len == 0 {
            return false;
        }
        let full_path = path.with_file_name("transcript_full.jsonl");
        let full_len = if self.awaiting_full {
            fs::symlink_metadata(&full_path)
                .ok()
                .filter(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                .map_or(0, |m| m.len())
        } else {
            0
        };
        if len == self.last_len && (!self.awaiting_full || full_len == self.last_full_len) {
            return false;
        }
        let Some(log) = Transcript::read(&path, START_LIMIT).ok().flatten() else {
            self.last_len = len;
            self.awaiting_full = false;
            return false;
        };
        if !log.bytes.ends_with(b"\n") {
            return false;
        }
        let Some(input) = turn_input(&log, i64::MAX, &path) else {
            self.last_len = len;
            if pending_truncated_user_input(&log, self.after_step) {
                let current_full_len = fs::symlink_metadata(&full_path)
                    .ok()
                    .filter(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                    .map_or(0, |m| m.len());
                self.awaiting_full = true;
                if current_full_len == 0 || file_ends_with_newline(&full_path) {
                    self.last_full_len = current_full_len;
                }
            } else {
                self.awaiting_full = false;
            }
            return false;
        };
        let now = history::now();
        if input.at_ms > now {
            return false;
        }
        let matched = input.hash == self.hash
            && input.at_ms >= self.dispatched_ms - 999
            && input.index > self.after_step;
        if !matched {
            self.last_len = len;
            self.awaiting_full = false;
        }
        matched
    }
}

/// Proves that an Antigravity CLI dispatch never started on a terminal that has since exited.
///
/// Safety invariant (fail-closed — returns `false` on any ambiguity so a started turn is never
/// double-delivered):
/// 1. Caller MUST have already verified `delivery.started == Some(false)` AND that the target
///    terminal incarnation `(address, created_ms, launch_key)` is provably dead/exited with an
///    unchanged `turn` counter (never `live`, never unreachable/uncertain).
/// 2. `antigravity_dispatches` has a row for `(task, launch_key)` with a concrete bound
///    `conversation` AND a non-negative pre-send `after_step >= 0` (excluding Turn 1 before a
///    transcript exists).
/// 3. The launch's currently bound conversation in SQLite is still that exact `conversation`.
/// 4. The compact transcript file is currently readable on disk, ends on a complete newline
///    boundary, parses its last step cleanly, and its latest `step_index` is still strictly
///    equal to the pre-send `after_step` (no `USER_INPUT` or later step was appended).
/// 5. No reply receipt (`task_reply_receipts`), reply link (`journal_reply_links`), or reply
///    for `launch_key` answering `task` or arriving at/after `dispatched_ms` exists in SQLite.
pub(crate) fn dispatch_unstarted_after_exit(
    history: &history::History,
    agent: &crate::core::Terminal,
    task: i64,
) -> bool {
    let Some(key) = agent.launch_key() else {
        return false;
    };
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return false;
    };
    dispatch_unstarted_after_exit_in(history, key, agent.template.as_deref(), task, &home)
}

fn dispatch_unstarted_after_exit_in(
    history: &history::History,
    launch_key: &str,
    template: Option<&str>,
    task: i64,
    home: &Path,
) -> bool {
    let Ok(db) = history.reader() else {
        return false;
    };
    let Ok(Some((conversation, dispatched_ms, after_step, bound_conversation))) = db
        .query_row(
            "SELECT d.conversation, d.dispatched_ms, d.after_step, coalesce(s.conversation, l.usage_thread)
             FROM antigravity_dispatches d
             JOIN journal l ON l.launch_key = d.launch
             LEFT JOIN antigravity_sessions s ON s.launch = l.id
             WHERE d.task = ?1 AND d.launch = ?2",
            params![task, launch_key],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
    else {
        return false;
    };
    let (Some(conv_id), Some(before_step)) = (conversation, after_step) else {
        return false;
    };
    if before_step < 0 || bound_conversation.as_deref() != Some(conv_id.as_str()) {
        return false;
    }
    let answered = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM task_reply_receipts WHERE task=?1)
                 OR EXISTS(SELECT 1 FROM journal_reply_links WHERE task_id=?1)
                 OR EXISTS(SELECT 1 FROM journal WHERE reply_for=?2 AND kind='reply'
                     AND detail IS NOT 'fast_desk' AND detail IS NOT 'quota_choice'
                     AND (reply_to_id=?1 OR (id>?1 AND at_ms>=?3)))",
            params![task, launch_key, dispatched_ms],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(true);
    if answered {
        return false;
    }
    drop(db);
    let root = account_home(history.file(), template, home);
    snapshot(&root, &conv_id).is_some_and(|(current_step, _)| current_step == before_step)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stop {
    conversation_id: String,
    transcript_path: PathBuf,
    workspace_paths: Vec<PathBuf>,
    termination_reason: String,
    #[serde(default)]
    fully_idle: Option<bool>,
}

pub fn capture() -> Result<(), Error> {
    let captured = capture_from_env();
    if !matches!(captured, Ok(false)) {
        refresh_usage();
    }
    captured?;
    println!("{{}}");
    Ok(())
}

/// Readings younger than this are not asked for again.
const USAGE_EVERY_MS: i64 = 60_000;
/// `agy usage` answered in about 4 s on a Mac; one that hangs is ended.
const USAGE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Asks for the account's usage limits in the background (`read_usage`): the hook answers at once, and
/// a slow or failed reading changes nothing for the agent.
fn refresh_usage() {
    if agent::session().is_err() {
        return;
    }
    let Ok(exe) = env::current_exe() else { return };
    let _ = std::process::Command::new(exe)
        .arg("antigravity-usage")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn();
}

fn usage_command(home: Option<&Path>) -> std::process::Command {
    let mut command = agy_command(home);
    command
        .args(["usage", "--json"])
        .env("BROWSER", "/usr/bin/true");
    command
}

fn login_status_command(home: Option<&Path>) -> std::process::Command {
    let mut command = agy_command(home);
    command
        .args(["login", "--status"])
        .env("BROWSER", "/usr/bin/true");
    command
}

/// Parses the non-secret signed-in email printed by `agy login --status`
/// (e.g. `"Signed in as user@example.com (Google OAuth)."`).
pub(crate) fn parse_agy_login_email(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let Some(idx) = lower.find("signed in as ") else { continue };
        let rest = &trimmed[idx + "signed in as ".len()..];
        for token in rest.split_whitespace() {
            let candidate = token.trim_matches(|c: char| matches!(c, '(' | ')' | '<' | '>' | '.' | ',' | ';' | ':' | '"' | '\''));
            if crate::ai_quota::is_safe_email(candidate) {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

fn read_login_email(command: std::process::Command, wait: std::time::Duration) -> Option<String> {
    let text = run_bounded(command, wait).ok()?;
    let output = std::str::from_utf8(&text).ok()?;
    parse_agy_login_email(output)
}

/// `antigravity-usage`: runs `agy usage --json`, which reads the signed-in account's quota without a model call,
/// and saves its groups for this launch's core (`ai_quota`). One attempt at a time, at most once a minute,
/// whether the last one worked or not (`claim_antigravity`, beside the journal).
pub fn read_usage() -> Result<(), Error> {
    let (journal, launch) = agent::session()?;
    let root = env::var_os("SWARMHUB_AGY_ROOT").map(PathBuf::from);
    if !managed_account_ready(root.as_deref()) {
        return Ok(());
    }
    let claim_file = root.as_deref().or_else(|| journal.parent()).ok_or("No journal folder.")?.join("antigravity-usage.claim");
    let Some(_claim) = crate::ai_quota::claim_antigravity(&claim_file, history::now(), USAGE_EVERY_MS) else {
        return Ok(());
    };
    let home = env::var_os("HOME").map(PathBuf::from);
    let command = usage_command(home.as_deref());
    let text = run_bounded(command, USAGE_WAIT)?;
    let usage: Value = serde_json::from_slice(&text)?;
    let email = read_login_email(login_status_command(home.as_deref()), std::time::Duration::from_secs(5));
    crate::ai_quota::save_antigravity_with_email(&journal, &launch, &usage, email.as_deref())
}

const QUOTA_PROBE_STARTUP_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
const QUOTA_PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Slightly shorter than `QUOTA_PROBE_EVERY` (9m vs 10m) so runtime or clock jitter across
/// sequential account probes never causes an account to skip every other 10-minute cycle.
const QUOTA_PROBE_CLAIM_WINDOW_MS: i64 = 9 * 60 * 1_000;
const QUOTA_PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
const LOGIN_STATUS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Proactive zero-token Antigravity quota probe: refreshes both the default Antigravity subscription
/// and all signed-in managed Antigravity accounts via `agy usage --json` so every connected account
/// appears in `/api/workspace`'s `ai_quota` even before a bot runs a turn on it.
pub(crate) fn start_quota_probe(workspace: crate::Workspace) {
    tokio::spawn(async move {
        tokio::time::sleep(QUOTA_PROBE_STARTUP_DELAY).await;
        loop {
            probe_all_accounts(&workspace).await;
            tokio::time::sleep(QUOTA_PROBE_EVERY).await;
        }
    });
}

async fn probe_all_accounts(workspace: &crate::Workspace) {
    let Ok(core) = workspace.core_id().await else {
        return;
    };
    let journal = workspace.history.file().to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        let now_ms = history::now();
        if let Ok(real_home) = crate::ai_accounts::agy_real_home()
            && crate::ai_accounts::agy_signed_in(&real_home)
            && let Some(folder) = journal.parent()
        {
            let claim = folder.join("antigravity-usage.claim");
            let command = usage_command(Some(&real_home));
            let status_cmd = login_status_command(Some(&real_home));
            let _ = probe_and_save_for_template_with_status(
                &journal,
                &core,
                None,
                command,
                Some(status_cmd),
                &claim,
                now_ms,
                QUOTA_PROBE_CLAIM_WINDOW_MS,
                QUOTA_PROBE_WAIT,
            );
        }
        for account in crate::ai_accounts::antigravity_accounts(&journal).unwrap_or_default() {
            if !crate::ai_accounts::agy_signed_in(&account.cred_dir) {
                continue;
            }
            let Some(command) = managed_usage_command(&account.template_name, &account.cred_dir) else {
                continue;
            };
            let status_cmd = managed_login_status_command(&account.template_name, &account.cred_dir);
            let claim = account.cred_dir.join("antigravity-usage.claim");
            let _ = probe_and_save_for_template_with_status(
                &journal,
                &core,
                Some(&account.template_name),
                command,
                status_cmd,
                &claim,
                history::now(),
                QUOTA_PROBE_CLAIM_WINDOW_MS,
                QUOTA_PROBE_WAIT,
            );
        }
    })
    .await;
}

fn managed_usage_command(template: &str, cred_dir: &Path) -> Option<std::process::Command> {
    managed_agy_command(template, cred_dir, &["usage", "--json"])
}

fn managed_login_status_command(template: &str, cred_dir: &Path) -> Option<std::process::Command> {
    managed_agy_command(template, cred_dir, &["login", "--status"])
}

fn managed_agy_command(template: &str, cred_dir: &Path, args: &[&str]) -> Option<std::process::Command> {
    let real_home = crate::ai_accounts::agy_real_home().ok()?;
    if cfg!(target_os = "macos") {
        return managed_agy_command_isolated_home(template, cred_dir, &real_home, args);
    }
    let mount = crate::ai_accounts::agy_mount(cred_dir).ok()?;
    managed_agy_command_linux(template, cred_dir, &real_home, mount, args)
}

#[cfg(test)]
fn managed_usage_command_isolated_home(
    template: &str,
    cred_dir: &Path,
    real_home: &Path,
) -> Option<std::process::Command> {
    managed_agy_command_isolated_home(template, cred_dir, real_home, &["usage", "--json"])
}

fn managed_agy_command_isolated_home(
    template: &str,
    cred_dir: &Path,
    real_home: &Path,
    args: &[&str],
) -> Option<std::process::Command> {
    crate::ai_accounts::prepare_agy_home(cred_dir, real_home).ok()?;
    let mut command = agy_command(Some(real_home));
    command
        .args(args)
        .env("BROWSER", "/usr/bin/true")
        .envs(crate::ai_accounts::environment(template, cred_dir))
        .env("HOME", cred_dir)
        .env("SWARMHUB_AGY_REAL_HOME", real_home)
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
    if let Some(state_home) = crate::ai_accounts::agy_shadow_xdg_state_home(
        real_home,
        std::env::var_os("XDG_STATE_HOME").as_deref(),
    ) {
        command.env("XDG_STATE_HOME", state_home);
    }
    Some(command)
}

#[cfg(test)]
fn managed_usage_command_linux(
    template: &str,
    cred_dir: &Path,
    real_home: &Path,
    mount: Option<std::process::Command>,
) -> Option<std::process::Command> {
    managed_agy_command_linux(template, cred_dir, real_home, mount, &["usage", "--json"])
}

fn managed_agy_command_linux(
    template: &str,
    cred_dir: &Path,
    real_home: &Path,
    mount: Option<std::process::Command>,
    args: &[&str],
) -> Option<std::process::Command> {
    // Fail closed when mount isolation is unavailable so default account quota can never be
    // misattributed to a managed account.
    let mut bwrap = mount?;
    let base = usage_command(Some(real_home));
    bwrap
        .arg(base.get_program())
        .args(args)
        .envs(crate::ai_accounts::environment(template, cred_dir))
        .env("BROWSER", "/usr/bin/true")
        .env("AGY_RAW", "1")
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
        .env_remove(crate::TOKEN_ENV);
    Some(bwrap)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn probe_and_save_for_template(
    journal: &Path,
    core: &str,
    template: Option<&str>,
    command: std::process::Command,
    claim_file: &Path,
    now_ms: i64,
    every_ms: i64,
    wait: std::time::Duration,
) -> bool {
    probe_and_save_for_template_with_status(
        journal, core, template, command, None, claim_file, now_ms, every_ms, wait,
    )
}

#[allow(clippy::too_many_arguments)]
fn probe_and_save_for_template_with_status(
    journal: &Path,
    core: &str,
    template: Option<&str>,
    command: std::process::Command,
    status_command: Option<std::process::Command>,
    claim_file: &Path,
    now_ms: i64,
    every_ms: i64,
    wait: std::time::Duration,
) -> bool {
    let Some(_claim) = crate::ai_quota::claim_antigravity(claim_file, now_ms, every_ms) else {
        return false;
    };
    let Ok(text) = run_bounded(command, wait) else {
        return false;
    };
    let Ok(usage) = serde_json::from_slice::<Value>(&text) else {
        return false;
    };
    let email = status_command.and_then(|cmd| read_login_email(cmd, LOGIN_STATUS_WAIT.min(wait)));
    crate::ai_quota::save_antigravity_for_template_with_email(
        journal,
        core,
        &usage,
        template,
        email.as_deref(),
    )
    .is_ok()
}

/// Runs a command in its own process group and returns its output (up to 1 MiB). Past `wait` the whole group
/// is ended, and the output is given up on even if a leftover holds the pipe open.
fn run_bounded(mut command: std::process::Command, wait: std::time::Duration) -> Result<Vec<u8>, Error> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;
    let group = i32::try_from(child.id())?;
    let mut stdout = child.stdout.take().ok_or("No output.")?;
    let (sent, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = (&mut stdout).take(1024 * 1024).read_to_end(&mut text);
        let _ = sent.send(text);
    });
    let deadline = std::time::Instant::now() + wait;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            // SAFETY: the group is the child's own, made by `process_group(0)`, and the child is not yet reaped.
            unsafe { libc::killpg(group, libc::SIGKILL) };
            let _ = child.wait();
            return Err("The command did not answer in time.".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    // Anything the command left behind in its group goes with it.
    // SAFETY: the group id is the reaped child's own; with no member left this is ESRCH and harmless.
    unsafe { libc::killpg(group, libc::SIGKILL) };
    let left = deadline.saturating_duration_since(std::time::Instant::now()).max(std::time::Duration::from_secs(1));
    let text = output.recv_timeout(left).map_err(|_| "The command's output did not end.")?;
    if !status.success() {
        return Err("The command failed.".into());
    }
    Ok(text)
}

fn capture_from_env() -> Result<bool, Error> {
    let Ok((db, launch)) = agent::session() else {
        return Ok(true);
    };
    let Some(folder) = env::var_os(WORKSPACE).map(PathBuf::from) else {
        return Ok(true);
    };
    if !hook_process_allowed(&db, &launch) {
        return Ok(false);
    }
    let home = PathBuf::from(env::var_os("HOME").ok_or("Missing home directory.")?);
    let raw = agent::read_input(1024 * 1024)?;
    capture_stop(&db, &launch, &folder, &home, &raw)?;
    Ok(true)
}

/// For a non-helper bot launch, if `antigravity_sessions` already binds this launch to a
/// conversation, refuse a `Stop` for a different conversation unless there is a matching
/// dispatch in `antigravity_dispatches` (by `conversation` or by `prompt_hash` in the
/// recent dispatch window). Legitimate `/new` / `/clear` inside the same root `agy`
/// updates `antigravity_sessions` during `UserPromptSubmit`, so `bound == conversation_id` passes.
fn conversation_allowed_for_stop(
    conn: &rusqlite::Connection,
    launch: &str,
    conversation_id: &str,
    input: Option<&Input>,
) -> rusqlite::Result<bool> {
    if !acp::matches_session(conn, launch, conversation_id)? { return Ok(false); }
    let bound: Option<String> = conn
        .query_row(
            "SELECT s.conversation
             FROM antigravity_sessions s
             JOIN journal l ON l.id = s.launch
             WHERE l.launch_key = ?1",
            [launch],
            |r| r.get(0),
        )
        .optional()?;
    let Some(bound) = bound else {
        return Ok(true);
    };
    if bound == conversation_id {
        return Ok(true);
    }
    let has_conv_dispatch: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM antigravity_dispatches
             WHERE launch = ?1 AND conversation = ?2
         )",
        params![launch, conversation_id],
        |r| r.get(0),
    )?;
    if has_conv_dispatch {
        return Ok(true);
    }
    if let Some(input) = input {
        let has_prompt_dispatch: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM antigravity_dispatches
                 WHERE launch = ?1
                   AND prompt_hash = ?2
                   AND dispatched_ms BETWEEN ?3 - 135000 AND ?3 + 999
             )",
            params![launch, input.hash, input.at_ms],
            |r| r.get(0),
        )?;
        if has_prompt_dispatch {
            return Ok(true);
        }
    }
    Ok(false)
}

fn capture_stop(
    db: &Path,
    launch: &str,
    folder: &Path,
    home: &Path,
    raw: &str,
) -> Result<(), Error> {
    let stop: Stop = serde_json::from_str(raw)?;
    if !workspace_allowed(db, launch, folder)? {
        return Ok(());
    }
    let folder_real = folder.canonicalize().ok();
    let in_workspace = stop.workspace_paths.iter().any(|path| {
        path == folder
            || folder_real
                .as_ref()
                .is_some_and(|real| path.canonicalize().ok().as_ref() == Some(real))
    });
    if !matches!(
        stop.termination_reason.as_str(),
        "model_stop" | "NO_TOOL_CALL"
    ) || !in_workspace
    {
        return Ok(());
    }
    let id = stop.conversation_id;
    if !valid_id(&id) {
        return Ok(());
    }
    let reported = stop
        .transcript_path
        .strip_prefix("~")
        .map(|p| home.join(p))
        .unwrap_or(stop.transcript_path);
    let Some(name) = reported.file_name().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    if !matches!(name, "transcript.jsonl" | "transcript_full.jsonl") {
        return Ok(());
    }
    let brain = home.join(".gemini/antigravity-cli/brain");
    let Ok(brain_real) = brain.canonicalize() else {
        return Ok(());
    };
    let expected = brain.join(&id).join(LOGS).join(name);
    let expected_real = brain_real.join(&id).join(LOGS).join(name);
    let Ok(reported_real) = reported.canonicalize() else {
        return Ok(());
    };
    if (reported != expected && reported != expected_real)
        || reported_real != expected_real
        || expected_real.canonicalize().ok().as_ref() != Some(&expected_real)
    {
        return Ok(());
    }
    let Some(transcript) = Transcript::read(&expected_real, if name == "transcript.jsonl" { USAGE_LIMIT } else { REPLY_LIMIT })? else {
        return Ok(());
    };
    let Some(found) = final_step(transcript.lines().rev()) else {
        // An input typed right after the reply hides it from this Stop. Save it from its own turn instead.
        if name == "transcript.jsonl" && !is_helper_launch(db, launch)? {
            return recover_replies(db, launch, &id, &expected_real, &transcript);
        }
        return Ok(());
    };
    save_final(db, launch, id, &expected_real, &transcript, found, None, stop.fully_idle)
}

/// Saves the finished replies of a conversation before its next request is typed. A busy journal is tried
/// again a few times, so the wait stays bounded; the poll keeps retrying after that.
fn drain_replies(db: &Path, launch: &str, id: &str, path: &Path) -> Result<(), Error> {
    let mut attempt = 0;
    loop {
        let result = Transcript::read(path, STEPS_READ_LIMIT).and_then(|log| {
            let log = log.ok_or("Antigravity transcript is unavailable.")?;
            recover_replies(db, launch, id, path, &log)
        });
        match result {
            Err(err) if attempt < DRAIN_RETRIES
                && err.downcast_ref::<rusqlite::Error>().is_some_and(is_sqlite_busy) =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(100 * u64::from(attempt)));
            }
            result => return result,
        }
    }
}

const DRAIN_RETRIES: u32 = 2;
/// A reply that was not the last of its turn is saved late only while it is this fresh. Older ones, for
/// example from before an update, would show up as new messages long after the talk moved on.
const EARLIER_REPLY_MS: i64 = 15 * 60 * 1_000;

/// What a reply found in the transcript answers.
struct Recovered {
    input: Input,
    /// The turn's request when another reply of the same turn already answered it.
    answered: Option<i64>,
}

/// `text` as two captures of one reply are compared. The transcript keeps the line break at the end of a reply and
/// the ACP wrapper cuts it, and SQLite's `trim` cuts only spaces.
fn bare(text: &str) -> String {
    history::parse_reply_to_tag(text).1.split_whitespace().collect()
}

/// When the step `index` was begun.
fn begun_ms(log: &Transcript, index: u64) -> Option<i64> {
    log.lines()
        .rev()
        .find(|line| serde_json::from_slice::<Value>(line).is_ok_and(|step| step["step_index"] == index))
        .and_then(step_ms)
}

/// The reply that the ACP wrapper saved for the turn of a step begun at `begun_ms`, when `text` is in it, and whether
/// it has its usage. The wrapper saves everything that a turn said as one reply when the turn ends, so the first one
/// saved after the step began is that of its turn. A step that began later is a reply of its own. A `text` without any
/// words is in every reply, so it matches none.
fn wrapper_reply(
    conn: &rusqlite::Connection,
    launch: &str,
    id: &str,
    text: &str,
    begun_ms: Option<i64>,
) -> rusqlite::Result<Option<(i64, bool)>> {
    let text = bare(text);
    let Some(begun_ms) = begun_ms.filter(|_| !text.is_empty()) else { return Ok(None) };
    let found: Option<(i64, String, bool)> = conn
        .query_row(
            "SELECT id,text,usage_thread IS NOT NULL FROM journal
             WHERE reply_for=?1 AND event_key>=?2||':' AND event_key<?2||';' AND kind='reply' AND at_ms>=?3
             ORDER BY id LIMIT 1",
            params![launch, format!("agy-acp:{id}"), begun_ms],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(found
        .filter(|(_, saved, _)| bare(saved).contains(&text))
        .map(|(reply, _, counted)| (reply, counted)))
}

/// The reply that the transcript already gave for the turn of `task`, when it is what `text`, all that the turn said,
/// ends with. For the ACP wrapper, which would save it a second time. A saved reply without any words matches nothing.
pub(crate) fn transcript_reply(
    conn: &rusqlite::Connection,
    launch: &str,
    id: &str,
    task: i64,
    text: &str,
) -> rusqlite::Result<Option<i64>> {
    let prefix = format!("agy:{id}:");
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT j.id,j.text FROM antigravity_dispatches d JOIN journal j ON j.reply_for=d.launch
             WHERE d.task=?1 AND d.launch=?2 AND j.kind='reply' AND substr(j.event_key,1,length(?3))=?3
               AND CAST(substr(j.event_key,length(?3)+1) AS INTEGER)>d.after_step
             ORDER BY CAST(substr(j.event_key,length(?3)+1) AS INTEGER) DESC LIMIT 1",
            params![task, launch, prefix],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(found
        .filter(|(_, saved)| {
            let saved = bare(saved);
            !saved.is_empty() && bare(text).ends_with(&saved)
        })
        .map(|(reply, _)| reply))
}

/// The dispatch whose turn `input` began, when another reply already answered it. `None` when the match is
/// not unique, or the same text was already saved for it.
fn answered_dispatch(
    conn: &rusqlite::Connection,
    launch: &str,
    id: &str,
    input: &Input,
    log: &Transcript,
    text: &str,
) -> rusqlite::Result<Option<i64>> {
    let mut query = conn.prepare(
        "SELECT d.task, d.after_step FROM antigravity_dispatches d
         JOIN journal j ON j.id=d.task
         WHERE d.launch=?1 AND d.prompt_hash=?2 AND d.conversation=?3
           AND d.dispatched_ms BETWEEN ?4-135000 AND ?4+999 AND d.after_step<?5
           AND j.kind='task' AND j.state!='not_sent'
           AND (EXISTS(SELECT 1 FROM journal_reply_links WHERE task_id=d.task)
                OR EXISTS(SELECT 1 FROM task_reply_receipts WHERE task=d.task)
                OR EXISTS(SELECT 1 FROM journal WHERE answers_task=d.task))",
    )?;
    let found = query
        .query_map(params![launch, input.hash, id, input.at_ms, input.index], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let [(task, after_step)] = found[..] else { return Ok(None) };
    if !first_request_after(log, after_step, input) {
        return Ok(None);
    }
    let text = bare(text);
    let mut replies = conn.prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' AND id>?2")?;
    for saved in replies.query_map(params![launch, task], |r| r.get::<_, String>(0))? {
        if bare(&saved?) == text {
            return Ok(None);
        }
    }
    Ok(Some(task))
}

// Stop can run while the last visible planner step still has tool calls.
// Check completed turns independently, even if a later input has already
// arrived. Only an exact dispatch match can authorize hookless publication.
fn recover_replies(
    db: &Path,
    launch: &str,
    id: &str,
    path: &Path,
    log: &Transcript,
) -> Result<(), Error> {
    let conn = history::connection(db)?;
    let is_helper = is_helper_launch(db, launch)?;
    let fresh_after = history::now() - EARLIER_REPLY_MS;
    let mut existing = conn.prepare("SELECT 1 FROM journal WHERE reply_for=? AND event_key=?")?;
    let mut expanded = None;
    let mut failure: Option<Error> = None;
    let lines: Vec<_> = log.lines().filter(|line| !line.is_empty()).collect();
    for turn in lines.split(|line| {
        serde_json::from_slice::<Value>(line)
            .is_ok_and(|s| s["type"] == "USER_INPUT" && !is_mid_turn_guard_steer(s["content"].as_str()))
    }) {
        // A helper reports once, with its last reply. A bot's turn can hold several finished replies: a system
        // message or a guardrail can start it again after one, and each of them was written for the person.
        let last = final_step(turn.iter().rev().copied()).map(|found| found.index);
        for line in turn {
            let Some(mut found) = final_step(std::iter::once(*line)) else { continue };
            let newest = last == Some(found.index);
            if !newest && (is_helper || step_ms(line).is_none_or(|at| at < fresh_after)) {
                continue;
            }
            if existing.exists(params![launch, format!("agy:{id}:{}", found.index)])? {
                continue;
            }
            if log.partial && expanded.is_none() {
                expanded = Transcript::read(path, USAGE_LIMIT)?;
            }
            let transcript = expanded.as_ref().unwrap_or(log);
            let Some(input) = root_input(transcript, i64::try_from(found.index)?, path) else {
                // The compact input can precede its full, untruncated record.
                failure.get_or_insert_with(|| format!("Missing Antigravity input for step {}.", found.index).into());
                continue;
            };
            if found.truncated && path.file_name().is_some_and(|n| n == "transcript.jsonl") {
                found = expand_truncated_final_step(path, found, false);
            }
            // Avoid usage scans and write transactions for unrelated history.
            let answered = if matching_recovery_task(&conn, launch, id, &input)?.is_some() {
                None
            } else if let Some((_, counted)) = wrapper_reply(&conn, launch, id, &found.text, step_ms(line))? {
                // `save_final` only adds the usage, which ACP does not report.
                if counted || step_ms(line).is_none_or(|at| at < fresh_after) {
                    continue;
                }
                None
            } else if !is_helper
                && !found.truncated
                && step_ms(line).is_some_and(|at| at >= fresh_after)
                && let Some(task) = answered_dispatch(&conn, launch, id, &input, transcript, &found.text)?
            {
                Some(task)
            } else {
                continue;
            };
            let recovered = Recovered { input, answered };
            if let Err(err) = save_final(db, launch, id.to_owned(), path, transcript, found, Some(recovered), None) {
                failure.get_or_insert(err);
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

fn step_ms(line: &[u8]) -> Option<i64> {
    let step: Value = serde_json::from_slice(line).ok()?;
    Some(chrono::DateTime::parse_from_rfc3339(step["created_at"].as_str()?).ok()?.timestamp_millis())
}

/// Fallback for a helper's initial cold-launch turn when `antigravity_sessions` explicitly
/// binds `h.launch` to `id` and step 0 is the conversation's first prompt. Handles helpers
/// launched without an `antigravity_dispatches` row (e.g., pre-upgrade) or whose cold boot
/// exceeded the 135 s dispatch window, without ever bypassing an existing mismatched hash.
fn matching_helper_launch_task(
    conn: &rusqlite::Connection,
    launch: &str,
    id: &str,
    input: &Input,
) -> rusqlite::Result<Option<i64>> {
    if input.index != 0 {
        return Ok(None);
    }
    conn.query_row(
        "SELECT h.launch
         FROM helpers h
         JOIN journal l ON l.id = h.launch
         JOIN antigravity_sessions s ON s.launch = h.launch
         WHERE l.launch_key = ?1
           AND s.conversation = ?2
           AND l.state != 'not_sent'
           AND l.at_ms <= ?3 + 999
           AND NOT EXISTS (
               SELECT 1 FROM antigravity_dispatches d
               WHERE d.task = h.launch
                 AND (
                     d.prompt_hash IS NOT ?4
                     OR d.after_step >= 0
                     OR (d.conversation IS NOT NULL AND d.conversation != ?2)
                 )
           )
           AND NOT EXISTS (SELECT 1 FROM task_reply_receipts WHERE task = h.launch)
           AND NOT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id = h.launch)
           AND NOT EXISTS (SELECT 1 FROM journal WHERE answers_task = h.launch)
           AND NOT EXISTS (
               SELECT 1 FROM helper_replies
               WHERE reply_for = ?1 AND id > h.launch AND boundary >= h.launch
           )",
        params![launch, id, input.at_ms, input.hash],
        |r| r.get(0),
    )
    .optional()
}

fn matching_recovery_task(
    conn: &rusqlite::Connection,
    launch: &str,
    id: &str,
    input: &Input,
) -> rusqlite::Result<Option<i64>> {
    if let Some(task) = matching_dispatch(conn, launch, id, input)? {
        return Ok(Some(task));
    }
    matching_helper_launch_task(conn, launch, id, input)
}

// Stop can precede the transport result or be replayed days later. Bind
// only a unique dispatch of this exact input in this launch and time window.
fn matching_dispatch(
    conn: &rusqlite::Connection,
    launch: &str,
    id: &str,
    input: &Input,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT min(d.task) FROM antigravity_dispatches d
         WHERE launch=?1 AND prompt_hash=?2 AND (conversation IS NULL OR conversation=?3)
           AND dispatched_ms BETWEEN ?4-135000 AND ?4+999
           AND (
               after_step<?5
               OR (
                   after_step IS NULL
                   AND (
                       dispatched_ms<=?4
                       OR ?5=0
                       OR (
                           d.conversation IS NULL
                           AND NOT EXISTS (
                               SELECT 1 FROM antigravity_dispatches d2
                               WHERE d2.launch=d.launch
                                 AND d2.prompt_hash=d.prompt_hash
                                 AND d2.task<d.task
                                 AND d2.dispatched_ms>=?4-1000
                           )
                       )
                   )
               )
           )
           AND NOT EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=d.task)
           AND NOT EXISTS (SELECT 1 FROM journal_reply_links WHERE task_id=d.task)
           AND NOT EXISTS (SELECT 1 FROM journal WHERE answers_task=d.task)
         HAVING count(*)=1",
        params![launch, input.hash, id, input.at_ms, input.index],
        |r| r.get(0),
    ).optional()
}

const HOOK_WRITE_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(22);

fn expand_truncated_final_step(
    expected_real: &Path,
    mut found: FinalStep,
    wait_for_full: bool,
) -> FinalStep {
    let full_real = expected_real.with_file_name("transcript_full.jsonl");
    let attempts = if wait_for_full { 6 } else { 1 };
    for attempt in 0..attempts {
        if full_real.canonicalize().ok().as_ref() == Some(&full_real)
            && let Ok(Some(full_log)) = Transcript::read(&full_real, REPLY_LIMIT)
            && let Some(full) = full_log
                .lines()
                .rev()
                .filter_map(|line| final_step(std::iter::once(line)))
                .find(|step| step.index == found.index)
            && !full.truncated
        {
            found = full;
            break;
        }
        if attempt + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    found
}

fn is_sqlite_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

fn run_hook_write<T>(
    db: &Path,
    retry_busy: bool,
    mut op: impl FnMut(&mut rusqlite::Connection) -> Result<T, Error>,
) -> Result<T, Error> {
    let deadline = std::time::Instant::now() + HOOK_WRITE_RETRY_BUDGET;
    let mut attempt: u32 = 0;
    loop {
        let mut conn = match if retry_busy {
            history::queued_writer(db)
        } else {
            history::connection(db)
        } {
            Ok(conn) => conn,
            Err(err) if retry_busy && is_sqlite_busy(&err) && std::time::Instant::now() < deadline => {
                attempt = attempt.saturating_add(1);
                std::thread::sleep(std::time::Duration::from_millis((50 * u64::from(attempt)).min(250)));
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        match op(&mut conn) {
            Ok(val) => return Ok(val),
            Err(err) => {
                let busy = err
                    .downcast_ref::<rusqlite::Error>()
                    .is_some_and(is_sqlite_busy);
                if retry_busy && busy && std::time::Instant::now() < deadline {
                    attempt = attempt.saturating_add(1);
                    std::thread::sleep(std::time::Duration::from_millis((50 * u64::from(attempt)).min(250)));
                    continue;
                }
                return Err(err);
            }
        }
    }
}

fn save_final(
    db: &Path,
    launch: &str,
    id: String,
    expected_real: &Path,
    transcript: &Transcript,
    mut found: FinalStep,
    recovered: Option<Recovered>,
    fully_idle: Option<bool>,
) -> Result<(), Error> {
    let recovery = recovered.is_some();
    let answered = recovered.as_ref().and_then(|found| found.answered);
    let compact_log = expected_real.file_name().is_some_and(|n| n == "transcript.jsonl");
    if found.truncated && compact_log {
        found = expand_truncated_final_step(expected_real, found, !recovery);
    }
    let key = format!("agy:{id}:{}", found.index);
    let compact;
    let usage_log = if compact_log {
        Some(transcript)
    } else {
        let path = expected_real.with_file_name("transcript.jsonl");
        compact = if path.canonicalize().ok().as_ref() == Some(&path) {
            Transcript::read(&path, USAGE_LIMIT).ok().flatten()
        } else { None };
        compact.as_ref()
    };
    if recovery && found.truncated {
        // Wait for the full transcript instead of winning the event key with a clipped reply.
        return Err("Full Antigravity reply is not available yet.".into());
    }
    let (session, turn) = usage_log.map(|log| log.usage(found.index)).unwrap_or_default();
    let is_helper = is_helper_launch_with_retry(db, launch, !recovery)?;
    let background_active = is_helper
        && match fully_idle {
            Some(true) => false,
            Some(false) => true,
            None => has_active_background_tasks(usage_log.unwrap_or(transcript), found.index),
        };
    if background_active {
        run_hook_write(db, !recovery, |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if !acp::matches_session(&tx, launch, &id)? {
                return Ok(());
            }
            let prefix = format!("agy:{id}:");
            let newer_reply: bool = tx.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM journal WHERE reply_for=?1
                       AND substr(event_key, 1, length(?2)) = ?2
                       AND CAST(substr(event_key, length(?2)+1) AS INTEGER) > ?3
                 )",
                rusqlite::params![launch, prefix, found.index],
                |r| r.get(0),
            )?;
            if !newer_reply {
                upsert_antigravity_session(&tx, launch, &id)?;
                Change::Start(id.clone(), None).save_to(&tx, launch)?;
                if let Some(report) = session.clone() {
                    Change::Report(id.clone(), report).save_to(&tx, launch)?;
                }
            }
            tx.commit()?;
            Ok(())
        })?;
        return Ok(());
    }
    let input = recovered.map(|found| found.input).or_else(|| {
        usage_log.and_then(|log| root_input(log, i64::try_from(found.index).ok()?, expected_real))
    });
    let notified = run_hook_write(db, !recovery, |conn| {
        let snapshot = if is_helper {
            history::capture_hook_snapshot(conn, launch, "Antigravity CLI", &found.text, Some(&key))
        } else {
            None
        };
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !is_helper && !conversation_allowed_for_stop(&tx, launch, &id, input.as_ref())? {
            return Ok(false);
        }
        if is_helper && !acp::matches_session(&tx, launch, &id)? {
            return Ok(false);
        }
        let existing: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM journal WHERE reply_for=? AND event_key=?)",
            params![launch, key], |r| r.get(0))?;
        if recovery && existing {
            return Ok(false);
        }
        let task = input
            .as_ref()
            .map(|input| {
                if recovery {
                    matching_recovery_task(&tx, launch, &id, input)
                } else {
                    matching_dispatch(&tx, launch, &id, input)
                }
            })
            .transpose()?
            .flatten();
        if task.is_none()
            && !existing
            && let Some((reply, counted)) = wrapper_reply(&tx, launch, &id, &found.text, begun_ms(transcript, found.index))?
        {
            // A later look can see less of the transcript than the one that told the usage.
            if counted {
                return Ok(false);
            }
            tx.execute(
                "UPDATE journal SET usage_thread=?2, session_usage=?3 WHERE id=?1",
                params![reply, id, turn.as_ref().map(|report| json!(report).to_string())],
            )?;
            let latest: bool = tx.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM journal WHERE reply_for=?1 AND event_key GLOB 'agy*' AND id>?2)",
                params![launch, reply],
                |r| r.get(0),
            )?;
            if latest {
                report_session(&tx, launch, &id, session.clone())?;
            }
            tx.commit()?;
            return Ok(false);
        }
        let task = task.or(answered);
        let (saved, evidence) = if recovery {
            let Some(task) = task else { return Ok(false) };
            history::publish_recovered_hook_reply_on(
                &tx, launch, "Antigravity CLI", &found.text, &key, task, snapshot,
            )?
        } else {
            history::publish_hook_reply_on(
                &tx, launch, "Antigravity CLI", &found.text, Some(&key), snapshot,
            )?
        };
        if !saved {
            return Err("Unknown bot launch.".into());
        }
        if !existing && let Some(task) = task {
            tx.execute(
                "INSERT OR IGNORE INTO task_reply_receipts(task,reply)
                 SELECT ?1,id FROM journal WHERE reply_for=?2 AND event_key=?3",
                params![task, launch, key],
            )?;
            if let Some(reply_id) = tx
                .query_row(
                    "SELECT id FROM journal WHERE reply_for=?1 AND event_key=?2",
                    params![launch, key],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            {
                history::link_reply_to_task(&tx, reply_id, task)?;
            }
        }
        if let Some(report) = turn.as_ref() {
            tx.execute("UPDATE journal SET usage_thread=?3, session_usage=?4 WHERE reply_for=?1 AND event_key=?2",
                rusqlite::params![launch, key, id, json!(report).to_string()])?;
        }
        // A repeated Stop can revisit an older event. Only the current reply owns the launch snapshot.
        let prefix = format!("agy:{id}:");
        let latest: bool = tx.query_row(
            "SELECT event_key=?2 AND NOT EXISTS (
                 SELECT 1 FROM journal WHERE reply_for=?1 AND event_key GLOB ?3||'*'
                   AND CAST(substr(event_key,length(?3)+1) AS INTEGER)>?4
             ) FROM journal WHERE reply_for=?1 AND event_key LIKE 'agy:%' ORDER BY id DESC LIMIT 1",
            rusqlite::params![launch, key, prefix, found.index], |r| r.get(0),
        )?;
        if latest {
            report_session(&tx, launch, &id, session.clone())?;
        }
        history::commit_hook_reply(tx, db, launch, evidence)?;
        Ok(true)
    })?;
    if notified {
        crate::live_reply::notify_reply(db, launch);
        crate::bots::desk::kick();
    }
    Ok(())
}

/// Saves what the newest reply of a launch tells about its whole session.
fn report_session(
    tx: &rusqlite::Transaction<'_>,
    launch: &str,
    id: &str,
    session: Option<SessionUsage>,
) -> rusqlite::Result<()> {
    upsert_antigravity_session(tx, launch, id)?;
    Change::Start(id.to_owned(), None).save_to(tx, launch)?;
    if let Some(report) = session {
        Change::Report(id.to_owned(), report).save_to(tx, launch)?;
    } else {
        // A bounded tail may cover the whole turn but only part of the session.
        tx.execute("UPDATE journal SET session_usage=NULL WHERE launch_key=?", [launch])?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct FinalStep {
    index: u64,
    text: String,
    truncated: bool,
}

const REPLY_LIMIT: u64 = 4 * 1024 * 1024;
const USAGE_LIMIT: u64 = 32 * 1024 * 1024;

struct Transcript {
    bytes: Vec<u8>,
    partial: bool,
}

impl Transcript {
    fn read(path: &Path, limit: u64) -> Result<Option<Self>, Error> {
        let mut file = fs::OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() { return Ok(None); }
        let offset = metadata.len().saturating_sub(limit);
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(limit).read_to_end(&mut bytes)?;
        Ok(Some(Self { bytes, partial: offset != 0 }))
    }

    fn lines(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        let mut lines = self.bytes.split(|b| *b == b'\n');
        if self.partial { lines.next(); }
        lines
    }

    fn usage(&self, end: u64) -> (Option<SessionUsage>, Option<SessionUsage>) {
        let mut session = SessionUsage::default();
        let mut turn = SessionUsage::default();
        let mut complete_turn = !self.partial;
        let mut last = None;
        for line in self.lines() {
            let Ok(step) = serde_json::from_slice::<Value>(line) else { continue };
            let index = step["step_index"].as_u64();
            if index.is_some_and(|i| i > end) { break; }
            if step["type"] == "USER_INPUT" {
                turn = SessionUsage::default();
                complete_turn = true;
            }
            let Some(index) = index else { continue };
            if step["type"] != "PLANNER_RESPONSE" || step["source"] != "MODEL"
                || step["status"] != "DONE" || last.is_some_and(|n| index <= n) { continue; }
            let count = |field: &str| step[field].as_i64().filter(|n| *n >= 0);
            let (Some(uncached), Some(output)) = (count("input_tokens"), count("output_tokens")) else { continue };
            // Antigravity reports newly processed input separately from cache reads.
            let cached = count("cache_read_tokens").unwrap_or(0);
            let input = uncached.saturating_add(cached);
            let total = input.saturating_add(output);
            for usage in [&mut session, &mut turn] {
                for (field, n) in [(&mut usage.input_tokens, input), (&mut usage.cache_read_tokens, cached),
                    (&mut usage.uncached_input_tokens, uncached), (&mut usage.output_tokens, output)] {
                    *field = Some(field.unwrap_or(0).saturating_add(n));
                }
                usage.context_tokens = Some(total);
                usage.total_tokens = usage.total_tokens.saturating_add(total);
                usage.model = step["model"].as_str().map(str::to_owned);
            }
            last = Some(index);
            if index == end { break; }
        }
        // Never label a bounded tail as a complete conversation or attribute it to a different Stop.
        if last != Some(end) { return (None, None); }
        ((!self.partial).then_some(session), complete_turn.then_some(turn))
    }
}

fn is_terminal_step_status(status: &str) -> bool {
    matches!(
        status.to_ascii_uppercase().as_str(),
        "DONE" | "ERROR" | "FAILED" | "CANCELLED" | "CANCELED" | "KILLED" | "COMPLETED" | "EXITED"
    )
}

fn is_running_step_status(status: &str) -> bool {
    matches!(
        status.to_ascii_uppercase().as_str(),
        "RUNNING" | "IN_PROGRESS"
    )
}

/// Extracts `<task_id>` from Antigravity's background task launch output:
/// `Tool is running as a background task with task id: <task_id>`
fn extract_started_background_task_id(content: &str) -> Option<&str> {
    const MARKER: &str = "Tool is running as a background task with task id:";
    let (_, rest) = content.split_once(MARKER)?;
    let id = rest.trim_start().split_whitespace().next()?;
    (!id.is_empty()).then_some(id)
}

/// Extracts `(task_id, status)` from `manage_task` status output:
/// `Task: <task_id>\nStatus: <STATUS>`
fn extract_manage_task_status(content: &str) -> Option<(&str, &str)> {
    let mut task_id = None;
    let mut status = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Task:") {
            let id = rest.trim().split_whitespace().next();
            if id.is_some_and(|s| !s.is_empty()) {
                task_id = id;
            }
        } else if let Some(rest) = trimmed.strip_prefix("Status:") {
            let st = rest.trim().split_whitespace().next();
            if st.is_some_and(|s| !s.is_empty()) {
                status = st;
            }
        }
    }
    task_id.zip(status)
}

/// Extracts completed task IDs from a `SYSTEM_MESSAGE` step (ignoring "is still running" progress alerts).
fn extract_completed_system_task_ids(content: &str) -> Vec<&str> {
    let mut completed = Vec::new();
    for line in content.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("is still running") {
            continue;
        }
        let mut cursor = line;
        while let Some((_, after)) = cursor.split_once("Task id \"") {
            if let Some((id, rest)) = after.split_once('"') {
                let rest_lower = rest.to_ascii_lowercase();
                if !id.is_empty()
                    && (rest_lower.contains("finished")
                        || rest_lower.contains("completed")
                        || rest_lower.contains("failed")
                        || rest_lower.contains("cancelled")
                        || rest_lower.contains("canceled")
                        || rest_lower.contains("killed")
                        || rest_lower.contains("exited")
                        || rest_lower.contains("stopped")
                        || rest_lower.contains("error"))
                {
                    completed.push(id);
                }
                cursor = rest;
            } else {
                break;
            }
        }
        if completed.is_empty()
            && let Some((_, after_sender)) = line.split_once("sender=")
            && let Some(id) = after_sender.split_whitespace().next()
            && !id.is_empty()
            && (lower.contains("finished")
                || lower.contains("completed")
                || lower.contains("failed")
                || lower.contains("cancelled")
                || lower.contains("canceled")
                || lower.contains("killed")
                || lower.contains("exited"))
        {
            completed.push(id);
        }
    }
    completed
}

fn task_step_index_suffix(task_id: &str) -> Option<u64> {
    task_id.rsplit_once("/task-")?.1.parse::<u64>().ok()
}

fn extract_system_message_senders(content: &str) -> Vec<&str> {
    let mut senders = Vec::new();
    for line in content.lines() {
        let Some(rest) = line.trim_start().strip_prefix("[Message]") else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let mut sender = None;
        let mut saw_content = false;
        for token in rest.split_whitespace() {
            if token.starts_with("content=") {
                saw_content = true;
                break;
            }
            if sender.is_none()
                && let Some(id) = token.strip_prefix("sender=")
                && !id.is_empty()
            {
                sender = Some(id);
            }
        }
        if saw_content && let Some(id) = sender {
            senders.push(id);
        }
    }
    senders
}

fn is_oneshot_timer_launch(content: &str) -> bool {
    content.lines().any(|line| line.trim_start().starts_with("Task Description: Timer:"))
}

fn has_positive_duration_seconds(args: &Value) -> bool {
    let Some(val) = args
        .get("DurationSeconds")
        .or_else(|| args.get("duration_seconds"))
    else {
        return false;
    };
    if let Some(n) = val.as_u64() {
        return n > 0;
    }
    if let Some(n) = val.as_i64() {
        return n > 0;
    }
    if let Some(n) = val.as_f64() {
        return n.is_finite() && n > 0.0;
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim().trim_matches('"').trim();
        if let Ok(n) = trimmed.parse::<i64>() {
            return n > 0;
        }
        if let Ok(n) = trimmed.parse::<f64>() {
            return n.is_finite() && n > 0.0;
        }
    }
    false
}

fn is_oneshot_schedule_args(args: &Value) -> bool {
    let has_cron = args
        .get("CronExpression")
        .or_else(|| args.get("cron_expression"))
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_matches('"').trim())
        .is_some_and(|s| !s.is_empty());
    !has_cron && has_positive_duration_seconds(args)
}

fn parse_timer_condition(args: &Value) -> Option<String> {
    let raw = args
        .get("TimerCondition")
        .or_else(|| args.get("timer_condition"))
        .and_then(Value::as_str)?;
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("never") {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Inspects transcript steps since the last `USER_INPUT` (up to `end`) for backgrounded
/// `RUN_COMMAND` / async task tool calls or non-`DONE` command steps without a subsequent
/// completion notification.
fn has_active_background_tasks(log: &Transcript, end: u64) -> bool {
    let mut active_tasks: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut completed_tasks: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut active_timers: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut seen_timer_launches: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut pending_timer_conditions: std::collections::VecDeque<Option<String>> =
        std::collections::VecDeque::new();
    let mut active_unnamed: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut completed_unnamed: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for line in log.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let step_index = step["step_index"].as_u64();
        if step_index.is_some_and(|i| i > end) {
            continue;
        }
        let step_type = step["type"].as_str().unwrap_or("");
        if step_type == "USER_INPUT" {
            active_tasks.clear();
            completed_tasks.clear();
            active_timers.clear();
            seen_timer_launches.clear();
            pending_timer_conditions.clear();
            active_unnamed.clear();
            completed_unnamed.clear();
            continue;
        }
        if step_type == "PLANNER_RESPONSE" {
            // Any unlaunched/failed schedule calls from an earlier planner turn are finished
            // before the next planner response; clearing prevents stale conditions leaking.
            pending_timer_conditions.clear();
            if let Some(calls) = step["tool_calls"].as_array() {
                for call in calls {
                    if call["name"].as_str() == Some("schedule")
                        && is_oneshot_schedule_args(&call["args"])
                    {
                        pending_timer_conditions.push_back(parse_timer_condition(&call["args"]));
                    }
                }
            }
            continue;
        }
        let status = step["status"].as_str().unwrap_or("");
        let content = step["content"].as_str().unwrap_or("");
        if step_type == "SYSTEM_MESSAGE" {
            let done_ids = extract_completed_system_task_ids(content);
            for id in &done_ids {
                active_tasks.remove(*id);
                active_timers.remove(*id);
                completed_tasks.insert((*id).to_owned());
                if let Some(idx) = task_step_index_suffix(id) {
                    active_unnamed.remove(&idx);
                    completed_unnamed.insert(idx);
                }
            }
            // One-shot schedule timers emit their prompt as `content=` without a "finished" phrase,
            // and any matching wakeup message cancels timers carrying a matching TimerCondition.
            let senders = extract_system_message_senders(content);
            for sender in &senders {
                if active_timers.remove(*sender).is_some() {
                    active_tasks.remove(*sender);
                    completed_tasks.insert((*sender).to_owned());
                    if let Some(idx) = task_step_index_suffix(sender) {
                        active_unnamed.remove(&idx);
                        completed_unnamed.insert(idx);
                    }
                }
                let cancelled: Vec<String> = active_timers
                    .iter()
                    .filter(|(_, cond)| {
                        cond.as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case("any") || c == *sender)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for timer_id in cancelled {
                    active_timers.remove(&timer_id);
                    active_tasks.remove(&timer_id);
                    if let Some(idx) = task_step_index_suffix(&timer_id) {
                        active_unnamed.remove(&idx);
                        completed_unnamed.insert(idx);
                    }
                    completed_tasks.insert(timer_id);
                }
            }
            if !done_ids.is_empty()
                && active_tasks.is_empty()
                && done_ids.iter().all(|id| task_step_index_suffix(id).is_none())
            {
                active_unnamed.clear();
            }
            continue;
        }
        if matches!(step_type, "GENERIC" | "RUN_COMMAND" | "TOOL_CALL") {
            if let Some(id) = extract_started_background_task_id(content) {
                let is_timer = is_oneshot_timer_launch(content);
                // Always consume the queued condition once per unique timer launch ID, even if
                // already completed out of order, so stale conditions never shift onto later timers.
                let cond = if is_timer && seen_timer_launches.insert(id.to_owned()) {
                    pending_timer_conditions.pop_front().flatten()
                } else {
                    None
                };
                if !completed_tasks.contains(id) {
                    active_tasks.insert(id.to_owned());
                    if is_timer {
                        active_timers.entry(id.to_owned()).or_insert(cond);
                    }
                }
                continue;
            }
            if (step["name"].as_str() == Some("schedule")
                || step["tool_name"].as_str() == Some("schedule"))
                && is_terminal_step_status(status)
                && step
                    .get("args")
                    .is_none_or(|args| args.is_null() || is_oneshot_schedule_args(args))
            {
                pending_timer_conditions.pop_front();
            }
            if let Some((id, task_status)) = extract_manage_task_status(content) {
                if is_terminal_step_status(task_status) {
                    active_tasks.remove(id);
                    active_timers.remove(id);
                    completed_tasks.insert(id.to_owned());
                    if let Some(idx) = task_step_index_suffix(id) {
                        active_unnamed.remove(&idx);
                        completed_unnamed.insert(idx);
                    }
                } else if is_running_step_status(task_status) && !completed_tasks.contains(id) {
                    active_tasks.insert(id.to_owned());
                }
            }
            if is_terminal_step_status(status) {
                if let Some(idx) = step_index {
                    active_unnamed.remove(&idx);
                    completed_unnamed.insert(idx);
                }
                if let Some(id) = step["task_id"].as_str().filter(|s| !s.is_empty()) {
                    active_tasks.remove(id);
                    active_timers.remove(id);
                    completed_tasks.insert(id.to_owned());
                }
                let lower = content.to_ascii_lowercase();
                if lower.contains("killed") || lower.contains("cancelled") || lower.contains("canceled") {
                    let matched: Vec<String> = active_tasks
                        .iter()
                        .filter(|id| content.contains(id.as_str()))
                        .cloned()
                        .collect();
                    for id in matched {
                        active_tasks.remove(&id);
                        active_timers.remove(&id);
                        completed_tasks.insert(id);
                    }
                }
            } else if is_running_step_status(status) {
                if let Some(id) = step["task_id"].as_str().filter(|s| !s.is_empty()) {
                    if !completed_tasks.contains(id) {
                        active_tasks.insert(id.to_owned());
                    }
                } else if let Some(idx) = step_index
                    && !completed_unnamed.contains(&idx)
                {
                    active_unnamed.insert(idx);
                }
            }
        }
    }
    !active_tasks.is_empty() || !active_unnamed.is_empty()
}

fn final_step<'a>(lines: impl Iterator<Item = &'a [u8]>) -> Option<FinalStep> {
    for line in lines.filter(|l| !l.is_empty()) {
        let step: Value = serde_json::from_slice(line).ok()?;
        match step["type"].as_str()? {
            "USER_INPUT" => return None,
            "PLANNER_RESPONSE" => {
                let text = step["content"].as_str()?;
                let truncated = step["truncated_fields"]
                    .as_array()
                    .is_some_and(|fields| fields.iter().any(|field| field == "content"));
                return (step["source"] == "MODEL"
                    && step["status"] == "DONE"
                    && step["tool_calls"].as_array().is_none_or(Vec::is_empty)
                    && !text.trim().is_empty()
                    && text.len() <= 128 * 1024)
                    .then_some(FinalStep {
                        index: step["step_index"].as_u64()?,
                        text: text.to_owned(),
                        truncated,
                    });
            }
            _ => {}
        }
    }
    None
}

const STEPS_READ_LIMIT: u64 = 512 * 1024;
const STEPS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// Extracts visible intermediate or streaming assistant text from the active turn in
/// `transcript.jsonl` so SwarmHub can render it immediately in chat before trailing tool calls
/// finish. Returns `None` once the turn ends in a completed non-tool `PLANNER_RESPONSE` so no
/// stale draft lingers after the final reply commits.
fn latest_transcript_draft(log: &Transcript) -> Option<crate::live_reply::Draft> {
    let mut turn_id: u64 = 0;
    let mut parts: Vec<(Option<u64>, String)> = Vec::new();
    let mut turn_live = false;

    for line in log.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match step["type"].as_str() {
            Some("USER_INPUT") => {
                if !is_mid_turn_guard_steer(step["content"].as_str()) {
                    turn_id = step["step_index"].as_u64().unwrap_or(0);
                    parts.clear();
                    turn_live = false;
                }
            }
            Some("PLANNER_RESPONSE") => {
                let is_model = step["source"].as_str().is_none_or(|s| s == "MODEL");
                let cancelled = matches!(step["status"].as_str(), Some("CANCELLED" | "CANCELED"));
                if cancelled {
                    if let Some(step_idx) = step["step_index"].as_u64() {
                        parts.retain(|(i, _)| *i != Some(step_idx));
                    }
                    turn_live = false;
                } else if is_model {
                    if let Some(text) = step["content"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let idx = step["step_index"].as_u64();
                        if let Some(step_idx) = idx
                            && let Some((_, existing)) =
                                parts.iter_mut().find(|(i, _)| *i == Some(step_idx))
                        {
                            *existing = text.to_owned();
                        } else {
                            parts.push((idx, text.to_owned()));
                        }
                    }
                    let has_tools = step["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| !calls.is_empty());
                    let running = step["status"].as_str().is_some_and(is_running_step_status);
                    turn_live = running || has_tools;
                }
            }
            Some("TOOL_CALL" | "RUN_COMMAND" | "GENERIC") => {
                let status = step["status"].as_str();
                if matches!(status, Some("CANCELLED" | "CANCELED")) {
                    turn_live = false;
                } else if status.is_some_and(is_running_step_status) {
                    turn_live = true;
                }
            }
            _ => {}
        }
    }

    if !turn_live || parts.is_empty() {
        return None;
    }
    let text = parts
        .into_iter()
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(crate::live_reply::Draft {
        id: format!("agy-turn-{turn_id}"),
        text,
    })
}

/// Scans `transcript.jsonl` backwards within the current turn (stopping at `USER_INPUT`)
/// and returns the latest `update_steps` checklist from a `PLANNER_RESPONSE`'s `tool_calls`.
fn latest_transcript_steps(log: &Transcript) -> Option<Vec<crate::todo_steps::TodoStep>> {
    for line in log.lines().rev().filter(|l| !l.is_empty()) {
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match step["type"].as_str() {
            Some("USER_INPUT") => return None,
            Some("PLANNER_RESPONSE") => {
                if let Some(calls) = step["tool_calls"].as_array() {
                    for call in calls.iter().rev() {
                        if call["name"].as_str() == Some("update_steps")
                            && let Some(steps) =
                                crate::todo_steps::parse_tool_steps("update_steps", &call["args"])
                        {
                            return Some(steps);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// The shell commands a session called for lately, newest first, each with the `toolSummary` that says what it is for.
pub(crate) fn launched_commands(
    history: &history::History,
    launch_key: &str,
    template: Option<&str>,
    home: &Path,
) -> Vec<crate::background_commands::Launched> {
    antigravity_conversation_for_launch(history, launch_key)
        .and_then(|conversation| compact_path(&account_home(history.file(), template, home), &conversation))
        .and_then(|path| Transcript::read(&path, STEPS_READ_LIMIT).ok().flatten())
        .map(|log| transcript_commands(&log))
        .unwrap_or_default()
}

fn transcript_commands(log: &Transcript) -> Vec<crate::background_commands::Launched> {
    // The log keeps a text argument as JSON of its own: `"CommandLine":"\"cargo test\""`.
    let text = |args: &Value, key: &str| {
        let raw = args[key].as_str()?;
        Some(serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_owned()))
    };
    let mut commands = Vec::new();
    for line in log.lines().rev().filter(|line| !line.is_empty()) {
        let Ok(step) = serde_json::from_slice::<Value>(line) else { continue };
        if step["type"] != "PLANNER_RESPONSE" {
            continue;
        }
        for call in step["tool_calls"].as_array().into_iter().flatten().rev().filter(|call| call["name"] == "run_command") {
            if let Some(command) = text(&call["args"], "CommandLine") {
                commands.push(crate::background_commands::Launched { command, summary: text(&call["args"], "toolSummary") });
            }
        }
    }
    commands
}

fn antigravity_conversation_for_launch(
    history: &history::History,
    launch_key: &str,
) -> Option<String> {
    let db = history.db().ok()?;
    db.query_row(
        "SELECT coalesce(s.conversation, l.usage_thread)
         FROM journal l
         LEFT JOIN antigravity_sessions s ON s.launch = l.id
         WHERE l.launch_key = ?1
           AND json_extract(CASE WHEN json_valid(l.launch_runtime) THEN l.launch_runtime END, '$.harness') = 'Antigravity CLI'",
        [launch_key],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
}

/// Whether the newest model step of the agent's conversation is a finished reply. Core can still show the agent
/// as working for a moment (or while a background command runs), but a guardrail typed now would start a new
/// turn after the answer. False for an agent that is not Antigravity's or whose transcript cannot be read.
pub(crate) fn reply_finished(history: &history::History, agent: &crate::core::Terminal) -> bool {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else { return false };
    reply_finished_in(history, agent, &home)
}

fn reply_finished_in(history: &history::History, agent: &crate::core::Terminal, home: &Path) -> bool {
    agent
        .launch_key()
        .and_then(|key| antigravity_conversation_for_launch(history, key))
        .and_then(|id| compact_path(&account_home(history.file(), agent.template.as_deref(), home), &id))
        .and_then(|path| Transcript::read(&path, STEPS_READ_LIMIT).ok().flatten())
        .is_some_and(|log| final_step(log.lines().rev()).is_some())
}

/// How long the model of an ACP session has rested since the reply that ended its work on the turn begun at `since_ms`.
/// At most background tasks of that turn still run then. `None` while the model works, and when nothing shows that it
/// does not. Unlike for `reply_finished`, any later step counts: the end of a background task starts the model again.
pub(crate) fn resting(
    history: &history::History,
    agent: &crate::core::Terminal,
    conversation: &str,
    since_ms: i64,
    home: &Path,
) -> Option<std::time::Duration> {
    let home = transcript_home(history.file(), agent.launch_key(), agent.template.as_deref(), home);
    let path = compact_path(&home, conversation)?;
    let log = Transcript::read(&path, STEPS_READ_LIMIT).ok().flatten()?;
    if !rests(&log, since_ms) {
        return None;
    }
    // Asked after the read: a step written in between makes the rest shorter, never longer.
    fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()
}

fn rests(log: &Transcript, since_ms: i64) -> bool {
    if !log.bytes.ends_with(b"\n") {
        return false;
    }
    let Some(reply) = final_step(log.lines().rev()) else { return false };
    // Only the order of the lines tells what is newer. The news that a background task ended can have a lower index
    // than the reply before it. After the reply, only news of a tool call from before it leaves the model at rest.
    // Anything else, also a line that cannot be read, means that it may work.
    for line in log.lines().rev().filter(|line| !line.is_empty()) {
        let Ok(step) = serde_json::from_slice::<Value>(line) else { return false };
        let index = step["step_index"].as_u64();
        match step["type"].as_str() {
            Some("PLANNER_RESPONSE") if index == Some(reply.index) => {
                // The transcript keeps whole seconds.
                return step_ms(line).is_some_and(|at| at + 999 >= since_ms);
            }
            Some("GENERIC" | "RUN_COMMAND" | "TOOL_CALL") if index.is_some_and(|index| index < reply.index) => {}
            _ => return false,
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct HelperBudgetMetrics {
    pub(crate) llm_calls: u32,
    pub(crate) context_tokens: i64,
    pub(crate) consecutive_polls: u32,
}

fn has_ascii_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|tok| tok == word)
}

fn is_task_log_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains(".system_generated/tasks/")
        || (lower.contains("task-") && lower.ends_with(".log"))
}

fn is_polling_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    if has_ascii_word(&lower, "ps") {
        return true;
    }
    if has_ascii_word(&lower, "while") && has_ascii_word(&lower, "sleep") {
        return true;
    }
    let has_log_target = lower.contains(".system_generated/tasks/")
        || (lower.contains("task-") && lower.contains(".log"));
    has_log_target
        && (has_ascii_word(&lower, "grep")
            || has_ascii_word(&lower, "tail")
            || has_ascii_word(&lower, "head")
            || has_ascii_word(&lower, "cat"))
}

fn is_pure_poll_tool(name: &str, args: &Value, fallback_content: Option<&str>) -> bool {
    match name {
        "manage_task" => {
            let action = args["Action"]
                .as_str()
                .or_else(|| args["action"].as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            matches!(action.as_str(), "status" | "list")
        }
        "read_file" => {
            let path = args["Path"]
                .as_str()
                .or_else(|| args["path"].as_str())
                .or_else(|| args["file_path"].as_str())
                .unwrap_or("");
            is_task_log_path(path)
        }
        "run_command" => {
            let cmd = args["CommandLine"]
                .as_str()
                .or_else(|| args["command_line"].as_str())
                .or_else(|| args["command"].as_str())
                .or(fallback_content)
                .unwrap_or("");
            is_polling_command(cmd)
        }
        _ => false,
    }
}

fn parse_budget_metrics(log: &Transcript, session_usage_ctx: Option<i64>) -> HelperBudgetMetrics {
    let mut llm_calls: u32 = 0;
    let mut context_tokens: i64 = session_usage_ctx.unwrap_or(0).max(0);
    let mut consecutive_polls: u32 = 0;
    let mut pending_planner_calls: usize = 0;
    let mut seen_planner_indices = std::collections::HashSet::new();
    let mut seen_exec_indices = std::collections::HashSet::new();

    for line in log.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let step_type = step["type"].as_str().unwrap_or("");
        match step_type {
            "USER_INPUT" => {
                consecutive_polls = 0;
                pending_planner_calls = 0;
            }
            "PLANNER_RESPONSE" => {
                let is_model = step["source"].as_str().is_none_or(|s| s == "MODEL");
                let counted = if is_model {
                    let counted = match step["step_index"].as_u64() {
                        Some(idx) => seen_planner_indices.insert(idx),
                        None => true,
                    };
                    if counted {
                        llm_calls = llm_calls.saturating_add(1);
                    }
                    if let Some(ctx) = step["context_tokens"].as_i64().filter(|n| *n >= 0) {
                        context_tokens = context_tokens.max(ctx);
                    }
                    let count = |field: &str| step[field].as_i64().filter(|n| *n >= 0);
                    if let (Some(uncached), Some(output)) =
                        (count("input_tokens"), count("output_tokens"))
                    {
                        let cached = count("cache_read_tokens").unwrap_or(0);
                        let total = uncached.saturating_add(cached).saturating_add(output);
                        context_tokens = context_tokens.max(total);
                    }
                    counted
                } else {
                    true
                };
                if counted {
                    if let Some(calls) = step["tool_calls"].as_array() {
                        pending_planner_calls = calls.len();
                        for call in calls {
                            let name = call["name"]
                                .as_str()
                                .or_else(|| call["tool_name"].as_str())
                                .unwrap_or("");
                            if is_pure_poll_tool(name, &call["args"], None) {
                                consecutive_polls = consecutive_polls.saturating_add(1);
                            } else {
                                consecutive_polls = 0;
                            }
                        }
                    } else {
                        pending_planner_calls = 0;
                    }
                }
            }
            "TOOL_CALL" | "RUN_COMMAND" | "GENERIC" => {
                let unseen = match step["step_index"].as_u64() {
                    Some(idx) => seen_exec_indices.insert(idx),
                    None => true,
                };
                if !unseen {
                    continue;
                }
                if pending_planner_calls > 0 {
                    pending_planner_calls -= 1;
                    continue;
                }
                if let Some(name) = step["name"]
                    .as_str()
                    .or_else(|| step["tool_name"].as_str())
                {
                    if is_pure_poll_tool(name, &step["args"], step["content"].as_str()) {
                        consecutive_polls = consecutive_polls.saturating_add(1);
                    } else {
                        consecutive_polls = 0;
                    }
                } else if step_type == "RUN_COMMAND" {
                    let cmd = step["content"].as_str().unwrap_or("");
                    if is_polling_command(cmd) {
                        consecutive_polls = consecutive_polls.saturating_add(1);
                    } else {
                        consecutive_polls = 0;
                    }
                }
            }
            _ => {}
        }
    }

    HelperBudgetMetrics {
        llm_calls,
        context_tokens,
        consecutive_polls,
    }
}

/// Bounded, read-only inspection of an Antigravity helper's `transcript.jsonl` for call count,
/// context size, and trailing consecutive pure-poll tool calls.
pub(crate) fn helper_budget_metrics(
    home: &Path,
    conversation_id: &str,
    session_usage_ctx: Option<i64>,
) -> Option<HelperBudgetMetrics> {
    let log = compact_path(home, conversation_id)
        .and_then(|path| Transcript::read(&path, USAGE_LIMIT).ok().flatten());
    match log {
        Some(log) => Some(parse_budget_metrics(&log, session_usage_ctx)),
        None => session_usage_ctx.map(|ctx| HelperBudgetMetrics {
            llm_calls: 0,
            context_tokens: ctx.max(0),
            consecutive_polls: 0,
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct MainTurnMetrics {
    pub(crate) input_index: Option<i64>,
    pub(crate) input_ms: Option<i64>,
    pub(crate) tool_running: bool,
    pub(crate) tool_calls: u32,
    pub(crate) llm_calls: u32,
    pub(crate) context_tokens: i64,
    pub(crate) consecutive_polls: u32,
}

fn is_mid_turn_guard_steer(content: Option<&str>) -> bool {
    let Some(text) = content else {
        return false;
    };
    let text = text.trim_start().strip_prefix("<USER_REQUEST>").unwrap_or(text).trim_start();
    text.starts_with(crate::bots::turn_guard::MARATHON_STEER_PREFIX)
        || text.starts_with("[From SwarmHub] Your main session has been running inline tools")
        || text.starts_with("[From SwarmHub] A message from the person is waiting while this background turn runs")
        || text.starts_with("[From SwarmHub] Human waiting.")
        || text.starts_with("[From SwarmHub] URGENT — A human message")
        || text.starts_with("[From SwarmHub] URGENT — A new message from the person")
}

fn parse_main_turn_metrics(log: &Transcript, session_usage_ctx: Option<i64>) -> MainTurnMetrics {
    let mut input_index = None;
    let mut input_ms = None;
    let mut running = std::collections::HashSet::new();
    let mut tool_calls: u32 = 0;
    let mut llm_calls: u32 = 0;
    let mut turn_context_tokens: i64 = 0;
    let mut consecutive_polls: u32 = 0;
    let mut pending_planner_calls: usize = 0;
    let mut mid_tool_loop = false;
    let mut seen_planner_indices = std::collections::HashSet::new();
    let mut seen_planner_tool_indices = std::collections::HashSet::new();
    let mut seen_exec_indices = std::collections::HashSet::new();

    for line in log.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let step_type = step["type"].as_str().unwrap_or("");
        match step_type {
            "USER_INPUT" => {
                pending_planner_calls = 0;
                if !is_mid_turn_guard_steer(step["content"].as_str()) {
                    input_index = step["step_index"].as_i64();
                    input_ms = step["created_at"].as_str()
                        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                        .map(|at| at.timestamp_millis());
                    running.clear();
                    tool_calls = 0;
                    llm_calls = 0;
                    turn_context_tokens = 0;
                    consecutive_polls = 0;
                    mid_tool_loop = false;
                    seen_planner_indices.clear();
                    seen_planner_tool_indices.clear();
                    seen_exec_indices.clear();
                }
            }
            "PLANNER_RESPONSE" => {
                // A planner response is no longer an executing tool, including the final
                // answer before the Stop hook has published it to the journal.
                running.clear();
                let is_model = step["source"].as_str().is_none_or(|s| s == "MODEL");
                if is_model {
                    let counted = match step["step_index"].as_u64() {
                        Some(idx) => seen_planner_indices.insert(idx),
                        None => true,
                    };
                    if counted {
                        llm_calls = llm_calls.saturating_add(1);
                    }
                    if let Some(ctx) = step["context_tokens"].as_i64().filter(|n| *n >= 0) {
                        turn_context_tokens = turn_context_tokens.max(ctx);
                    }
                    let count = |field: &str| step[field].as_i64().filter(|n| *n >= 0);
                    if let (Some(uncached), Some(output)) =
                        (count("input_tokens"), count("output_tokens"))
                    {
                        let cached = count("cache_read_tokens").unwrap_or(0);
                        let total = uncached.saturating_add(cached).saturating_add(output);
                        turn_context_tokens = turn_context_tokens.max(total);
                    }
                }
                let cancelled = matches!(step["status"].as_str(), Some("CANCELLED" | "CANCELED"));
                if let Some(calls) = step["tool_calls"].as_array().filter(|c| !c.is_empty()) {
                    if cancelled {
                        pending_planner_calls = 0;
                        mid_tool_loop = false;
                    } else {
                        mid_tool_loop = true;
                        let tools_unseen = match step["step_index"].as_u64() {
                            Some(idx) => seen_planner_tool_indices.insert(idx),
                            None => true,
                        };
                        if tools_unseen {
                            tool_calls = tool_calls.saturating_add(calls.len() as u32);
                            pending_planner_calls = calls.len();
                            for call in calls {
                                let name = call["name"]
                                    .as_str()
                                    .or_else(|| call["tool_name"].as_str())
                                    .unwrap_or("");
                                if is_pure_poll_tool(name, &call["args"], None) {
                                    consecutive_polls = consecutive_polls.saturating_add(1);
                                } else {
                                    consecutive_polls = 0;
                                }
                            }
                        }
                    }
                } else {
                    pending_planner_calls = 0;
                    // A non-running PLANNER_RESPONSE without tool_calls is the final answer:
                    // clear mid_tool_loop so we never wake a finished turn waiting for Stop.
                    if step["status"] != "RUNNING" {
                        mid_tool_loop = false;
                    }
                }
            }
            "TOOL_CALL" | "RUN_COMMAND" | "GENERIC" => {
                // RUNNING and DONE share an index. Update liveness before deduping counts.
                if let Some(idx) = step["step_index"].as_u64() {
                    if step["status"] == "RUNNING" {
                        running.insert(idx);
                    } else {
                        running.remove(&idx);
                    }
                }
                if matches!(step["status"].as_str(), Some("CANCELLED" | "CANCELED")) {
                    if running.is_empty() {
                        pending_planner_calls = 0;
                        mid_tool_loop = false;
                    }
                } else {
                    mid_tool_loop = true;
                }
                let unseen = match step["step_index"].as_u64() {
                    Some(idx) => seen_exec_indices.insert(idx),
                    None => true,
                };
                if !unseen {
                    continue;
                }
                if pending_planner_calls > 0 {
                    pending_planner_calls -= 1;
                    continue;
                }
                if let Some(name) = step["name"]
                    .as_str()
                    .or_else(|| step["tool_name"].as_str())
                {
                    tool_calls = tool_calls.saturating_add(1);
                    if is_pure_poll_tool(name, &step["args"], step["content"].as_str()) {
                        consecutive_polls = consecutive_polls.saturating_add(1);
                    } else {
                        consecutive_polls = 0;
                    }
                } else if step_type == "RUN_COMMAND" {
                    tool_calls = tool_calls.saturating_add(1);
                    let cmd = step["content"].as_str().unwrap_or("");
                    if is_polling_command(cmd) {
                        consecutive_polls = consecutive_polls.saturating_add(1);
                    } else {
                        consecutive_polls = 0;
                    }
                }
            }
            _ => {}
        }
    }

    MainTurnMetrics {
        input_index,
        input_ms,
        tool_running: !running.is_empty() || pending_planner_calls > 0 || mid_tool_loop,
        tool_calls,
        llm_calls,
        context_tokens: turn_context_tokens.max(session_usage_ctx.unwrap_or(0).max(0)),
        consecutive_polls,
    }
}

/// Bounded, read-only inspection of an Antigravity main-chat session's `transcript.jsonl`
/// for current-turn tool calls, LLM calls, context tokens, and trailing pure-poll calls.
pub(crate) fn main_turn_metrics(
    home: &Path,
    conversation_id: &str,
    session_usage_ctx: Option<i64>,
) -> Option<MainTurnMetrics> {
    let log = compact_path(home, conversation_id)
        .and_then(|path| Transcript::read(&path, REPLY_LIMIT).ok().flatten());
    match log {
        Some(log) => Some(parse_main_turn_metrics(&log, session_usage_ctx)),
        None => session_usage_ctx.map(|ctx| MainTurnMetrics {
            context_tokens: ctx.max(0),
            ..Default::default()
        }),
    }
}

#[cfg(test)]
fn sync_live_steps_at(
    history: &history::History,
    drafts: &crate::live_reply::Drafts,
    launch_key: &str,
    home: &Path,
) {
    let Some(conversation) = antigravity_conversation_for_launch(history, launch_key) else {
        return;
    };
    let Some(path) = compact_path(home, &conversation) else {
        return;
    };
    let Ok(Some(log)) = Transcript::read(&path, STEPS_READ_LIMIT) else {
        return;
    };
    show_transcript_steps(history, drafts, launch_key, latest_transcript_steps(&log));
}

/// Shows the checklist of the transcript's newest turn, or ends the one before when that turn has none.
fn show_transcript_steps(
    history: &history::History,
    drafts: &crate::live_reply::Drafts,
    launch_key: &str,
    steps: Option<Vec<crate::todo_steps::TodoStep>>,
) {
    let at = history::now();
    let Some(steps) = steps else {
        drafts.plans(|plans| plans.close_native(launch_key, at));
        return;
    };
    let turn = history.reader().ok().and_then(|db| crate::turn_steps::turn(&db, launch_key).ok().flatten());
    if let Some(turn) = turn {
        drafts.plans(|plans| plans.polled(launch_key, turn, steps, at));
    }
}

/// Re-checks unconfirmed Antigravity dispatches for `bot_outbox` rows stuck in
/// `state='typing', delivery_receipt='uncertain'`. If the transcript now shows the
/// dispatched prompt was accepted, marks the journal task `'sent'` so `rules::give_up`
/// immediately settles the outbox row via `reconcile_delivery`.
pub(crate) fn reconcile_dispatches(history: &crate::History) {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    reconcile_dispatches_in(history, &home);
}

fn reconcile_dispatches_in(history: &crate::History, home: &Path) {
    let Ok(db) = history.db() else {
        return;
    };
    let Ok(mut stmt) = db.prepare_cached(
        "SELECT d.task, coalesce(d.conversation, s.conversation, l.usage_thread), d.dispatched_ms, d.after_step, d.prompt_hash, l.launch_template
         FROM bot_outbox o
         JOIN journal j ON j.id=o.task
         JOIN antigravity_dispatches d ON d.task=o.task
         LEFT JOIN journal l ON l.launch_key=d.launch
         LEFT JOIN antigravity_sessions s ON s.launch=l.id
         WHERE o.state='typing' AND o.delivery_receipt='uncertain'
           AND j.state IN ('start_not_observed','unconfirmed')
         ORDER BY o.id LIMIT 25",
    ) else {
        return;
    };
    let rows: Vec<(i64, Option<String>, i64, Option<i64>, String, Option<String>)> = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .and_then(|iter| iter.collect())
        .unwrap_or_default();
    drop(stmt);
    drop(db);
    if rows.is_empty() {
        return;
    }
    let now_ms = history::now();
    let mut confirmed = Vec::new();
    for (task, conversation, dispatched_ms, after_step, hash, template) in rows {
        let root = account_home(history.file(), template.as_deref(), home);
        let home = root.as_path();
        let Some(id) = conversation else {
            continue;
        };
        let Some(path) = compact_path(home, &id) else {
            continue;
        };
        let Some(log) = Transcript::read(&path, START_LIMIT).ok().flatten() else {
            continue;
        };
        if !log.bytes.ends_with(b"\n") {
            continue;
        }
        if turn_input(&log, i64::MAX, &path).is_some_and(|input| {
            input.hash == hash
                && input.at_ms <= now_ms
                && input.at_ms >= dispatched_ms - 999
                && after_step.map_or(input.at_ms >= dispatched_ms || input.index == 0, |n| input.index > n)
        }) {
            confirmed.push(task);
        }
    }
    if !confirmed.is_empty()
        && let Ok(db) = history.db()
    {
        for task in confirmed {
            let _ = db.execute(
                "UPDATE journal SET state='sent' WHERE id=?1 AND state IN ('start_not_observed','unconfirmed')",
                [task],
            );
        }
    }
}

// A failed pre-dispatch drain forces a fresh scan on the next poll.
static RECOVERY_RETRY: AtomicU64 = AtomicU64::new(0);
type FileStamp = (u64, Option<std::time::SystemTime>);
type SeenTranscripts = std::collections::HashMap<String, (FileStamp, Option<FileStamp>, u64)>;

fn poll_transcript(
    db: &Path,
    key: &str,
    conversation: &str,
    path: &Path,
    seen: &mut SeenTranscripts,
    update_steps: impl FnOnce(&Transcript),
) -> Result<(), Error> {
    let meta = fs::metadata(path)?;
    let full_stamp = fs::metadata(path.with_file_name("transcript_full.jsonl"))
        .ok()
        .map(|m| (m.len(), m.modified().ok()));
    let stamp = (
        (meta.len(), meta.modified().ok()),
        full_stamp,
        RECOVERY_RETRY.load(Ordering::Relaxed),
    );
    if seen.get(key) == Some(&stamp) {
        return Ok(());
    }
    if let Some(log) = Transcript::read(path, STEPS_READ_LIMIT)? {
        update_steps(&log);
        recover_replies(db, key, conversation, path, &log)?;
        seen.insert(key.to_owned(), stamp);
    }
    Ok(())
}

/// Polls active Antigravity transcripts for `update_steps` tool calls and publishes them
/// into `w.drafts` so `/draft` and `/api/fleet/todos` stream live checklists.
pub(crate) fn start_step_polling(w: crate::Workspace) {
    tokio::spawn(async move {
        let mut seen = SeenTranscripts::new();
        let mut tick = tokio::time::interval(STEPS_POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
                continue;
            };
            let Ok(agents) = w.agents().await else {
                continue;
            };
            let live_keys: std::collections::HashSet<String> = agents
                .iter()
                .filter(|agent| agent.require_live().is_ok())
                .filter_map(crate::core::Terminal::launch_key)
                .map(str::to_owned)
                .collect();
            let ended: Vec<String> = seen
                .keys()
                .filter(|key| !live_keys.contains(*key))
                .cloned()
                .collect();
            for key in ended {
                seen.remove(&key);
                w.drafts.clear_steps(&key);
                w.drafts.clear_antigravity_draft(&key);
            }
            if live_keys.is_empty() {
                continue;
            }
            let roots: std::collections::HashMap<_, _> = agents.iter().filter_map(|agent| {
                let key = agent.launch_key()?;
                Some((key.to_owned(), transcript_home(w.history.file(), Some(key), agent.template.as_deref(), &home)))
            }).collect();
            let history = w.history.clone();
            let drafts = w.drafts.clone();
            let prev_seen = seen;
            match tokio::task::spawn_blocking(move || {
                let mut seen = prev_seen;
                for key in live_keys {
                    let Some(conversation) = antigravity_conversation_for_launch(&history, &key)
                    else {
                        continue;
                    };
                    let Some(path) = compact_path(roots.get(&key).unwrap_or(&home), &conversation) else {
                        continue;
                    };
                    // On failure the stamp remains stale for the next tick.
                    let _ = poll_transcript(history.file(), &key, &conversation, &path, &mut seen, |log| {
                        show_transcript_steps(&history, &drafts, &key, latest_transcript_steps(log));
                        match latest_transcript_draft(log) {
                            Some(draft) => drafts.apply_antigravity_draft(&key, draft.id, draft.text),
                            None => drafts.clear_antigravity_draft(&key),
                        }
                    });
                }
                seen
            })
            .await
            {
                Ok(updated) => seen = updated,
                Err(_) => seen = std::collections::HashMap::new(),
            }
        }
    });
}

#[cfg(test)]
pub(crate) use tests::publish_helper_stop;

#[cfg(test)]
mod tests {
    #[test]
    fn latest_transcript_draft_streams_intermediate_and_running_text_and_clears_on_final() {
        let make = |lines: &[Value]| Transcript {
            bytes: lines
                .iter()
                .map(|v| format!("{v}\n"))
                .collect::<String>()
                .into_bytes(),
            partial: false,
        };

        // 1. Intermediate visible text emitted alongside a tool call surfaces immediately.
        let mid_tool = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Checking server health now — kicking off a quick probe.",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"uptime"}}]
            }),
            json!({"type":"RUN_COMMAND","step_index":12,"status":"RUNNING","content":"uptime"}),
        ]);
        let draft = latest_transcript_draft(&mid_tool).expect("mid-tool draft");
        assert_eq!(draft.id, "agy-turn-10");
        assert_eq!(draft.text, "Checking server health now — kicking off a quick probe.");

        // 2. Mid-turn guard steer preserves current turn draft; streaming RUNNING step updates in place.
        let streaming = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Checking server health now.",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"uptime"}}]
            }),
            json!({"type":"USER_INPUT","step_index":13,"content":"[From SwarmHub] URGENT — A new message from the person just arrived"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":14,"source":"MODEL","status":"RUNNING",
                "content":"Load is 0.42"
            }),
            json!({
                "type":"PLANNER_RESPONSE","step_index":14,"source":"MODEL","status":"RUNNING",
                "content":"Load is 0.42 and disk is healthy."
            }),
        ]);
        let draft2 = latest_transcript_draft(&streaming).expect("streaming draft");
        assert_eq!(draft2.id, "agy-turn-10");
        assert_eq!(draft2.text, "Checking server health now.\n\nLoad is 0.42 and disk is healthy.");

        // 3. Once the final non-tool PLANNER_RESPONSE finishes DONE, draft clears so no ghost lingers.
        let completed = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Checking server health now.",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"uptime"}}]
            }),
            json!({
                "type":"PLANNER_RESPONSE","step_index":14,"source":"MODEL","status":"DONE",
                "content":"Load is 0.42 and disk is healthy."
            }),
        ]);
        assert!(latest_transcript_draft(&completed).is_none());

        // 4. A brand-new real USER_INPUT resets the turn draft.
        let next_turn = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Old turn text",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"uptime"}}]
            }),
            json!({"type":"USER_INPUT","step_index":20,"content":"Next question"}),
        ]);
        assert!(latest_transcript_draft(&next_turn).is_none());

        // 5. A cancelled PLANNER_RESPONSE removes its step_index from parts and clears turn_live,
        //    so a later retry does not retain the cancelled text.
        let cancelled_planner = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Checking server health now.",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"uptime"}}]
            }),
            json!({
                "type":"PLANNER_RESPONSE","step_index":14,"source":"MODEL","status":"RUNNING",
                "content":"Aborted draft fragment"
            }),
            json!({
                "type":"PLANNER_RESPONSE","step_index":14,"source":"MODEL","status":"CANCELLED",
                "content":"Aborted draft fragment"
            }),
        ]);
        assert!(latest_transcript_draft(&cancelled_planner).is_none());

        let retried_after_cancel = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Checking server health now.",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"uptime"}}]
            }),
            json!({
                "type":"PLANNER_RESPONSE","step_index":14,"source":"MODEL","status":"RUNNING",
                "content":"Aborted draft fragment"
            }),
            json!({
                "type":"PLANNER_RESPONSE","step_index":14,"source":"MODEL","status":"CANCELED"
            }),
            json!({
                "type":"PLANNER_RESPONSE","step_index":15,"source":"MODEL","status":"RUNNING",
                "content":"Fresh summary."
            }),
        ]);
        let retried = latest_transcript_draft(&retried_after_cancel).expect("retried draft");
        assert_eq!(retried.text, "Checking server health now.\n\nFresh summary.");

        // 6. A cancelled TOOL_CALL / RUN_COMMAND / GENERIC step clears turn_live.
        let cancelled_cmd = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Running command.",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 30"}}]
            }),
            json!({"type":"RUN_COMMAND","step_index":12,"status":"RUNNING","content":"sleep 30"}),
            json!({"type":"RUN_COMMAND","step_index":12,"status":"CANCELLED","content":"sleep 30"}),
        ]);
        assert!(latest_transcript_draft(&cancelled_cmd).is_none());

        // 7. A completed GENERIC (DONE) step after a finished non-tool PLANNER_RESPONSE must NOT
        //    flip turn_live back to true and re-emit the completed reply as a live draft;
        //    an in-progress GENERIC (RUNNING) or a GENERIC (DONE) mid-tool-loop keeps it live.
        let post_completion_generic = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Everything looks healthy."
            }),
            json!({"type":"GENERIC","step_index":12,"status":"DONE","content":"background metadata"}),
        ]);
        assert!(latest_transcript_draft(&post_completion_generic).is_none());

        let mid_tool_generic_done = make(&[
            json!({"type":"USER_INPUT","step_index":10,"content":"Check server health"}),
            json!({
                "type":"PLANNER_RESPONSE","step_index":11,"source":"MODEL","status":"DONE",
                "content":"Reading status.",
                "tool_calls":[{"name":"read_file","args":{"Path":"status.txt"}}]
            }),
            json!({"type":"GENERIC","step_index":12,"status":"DONE","content":"ok"}),
        ]);
        let live_mid_tool = latest_transcript_draft(&mid_tool_generic_done).expect("mid-tool draft");
        assert_eq!(live_mid_tool.text, "Reading status.");
    }

    #[test]
    fn transcript_roots_follow_only_managed_antigravity_templates() {
        let home = Path::new("/home/test");
        let journal = Path::new("/data/journal");
        assert_eq!(account_home(journal, Some("swarmhub-antigravity-123456abcdef"), home),
            Path::new("/data/ai-accounts/123456abcdef"));
        for template in [None, Some("swarmhub-antigravity"), Some("swarmhub-claude-123456abcdef")] {
            assert_eq!(account_home(journal, template, home), home);
        }
    }

    use super::*;

    const CONVERSATION: &str = "00000000-0000-0000-0000-000000000001";
    const OTHER: &str = "00000000-0000-0000-0000-000000000002";

    fn dispatch_fixture() -> (tempfile::TempDir, history::History, i64, Dispatch, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let db = history::History::open_at(&tmp.path().join("db")).unwrap();
        let (launch, key) = db
            .start_launch(
                "core",
                "bot",
                "Audit",
                None,
                r#"{"harness":"Antigravity CLI"}"#,
                "",
            )
            .unwrap()
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "UPDATE journal SET usage_thread=? WHERE id=?",
                params![CONVERSATION, launch],
            )
            .unwrap();
        let terminal =
            serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
        db.finish(launch, history::State::Sent, None, Some(&terminal))
            .unwrap();
        let (task, _) = db
            .start_task("core", &terminal, "Audit", None, false, &[])
            .unwrap();
        let dir = tmp
            .path()
            .join(".gemini/antigravity-cli/brain")
            .join(CONVERSATION)
            .join(LOGS);
        fs::create_dir_all(&dir).unwrap();
        // Match the poller's canonical brain root even when TMPDIR is a symlink.
        let file = transcript_path(tmp.path(), CONVERSATION).unwrap();
        fs::write(&file, b"{\"step_index\":4,\"type\":\"CHECKPOINT\"}\n").unwrap();
        let probe = Dispatch::begin_at(&db, &key, Some(task), "Audit", tmp.path().to_owned()).unwrap();
        (tmp, db, task, probe, file)
    }

    fn input_line(prompt: &str, step: i64, at: i64) -> String {
        json!({"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","step_index":step,
            "created_at":chrono::DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            "content":format!("<USER_REQUEST>\n{prompt}\n</USER_REQUEST>\n<SETTINGS_CHANGE/>")})
        .to_string()
            + "\n"
    }

    #[tokio::test]
    async fn transcript_input_confirms_send_before_screen_recovery() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        fs::write(&file, input_line("Audit", 5, probe.at_ms)).unwrap();
        let agent =
            serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
        let sent = serde_json::from_value(json!({"started":false,"status":"idle"})).unwrap();
        let core = crate::core::Core(PathBuf::new()); // No screen or RPC connection.
        let result = core
            .recover_send(
                &agent,
                "Audit",
                "Audit",
                sent,
                || probe.observed(&db),
                |_| panic!("duplicate write"),
            )
            .await;
        assert_eq!(
            crate::finish_task(&db, task, result).unwrap().started,
            Some(true)
        );
        assert_eq!(
            db.db()
                .unwrap()
                .query_row("SELECT state FROM journal WHERE id=?", [task], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            "sent"
        );
    }

    #[tokio::test]
    async fn handover_chunks_are_confirmed_by_the_transcript_when_core_loses_the_send() {
        let (tmp, db, _, first, file) = dispatch_fixture();
        let key = first.launch.clone();
        let agent: crate::core::Terminal = serde_json::from_value(
            json!({"address":"t1","state":"live","created_ms":1,"name":"handoff-fa6a20e50ab8"}),
        )
        .unwrap();
        let append = |line: &str| {
            fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(line.as_bytes()).unwrap();
        };
        let mut step = 4;
        let mut chunks = Vec::new();
        for part in 2..=4 {
            let prompt = format!("The attached files continue the same conversation (message {part} of 4).");
            let history::MessageAdmission::New(chunk, _) = db
                .start_message("core", &agent, &prompt, None, false, &[], None)
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("expected a new message");
            };
            let probe = Dispatch::begin_at(&db, &key, Some(chunk), &prompt, tmp.path().to_owned()).unwrap();
            assert_eq!(probe.after_step, Some(step));
            append(&input_line(&prompt, step + 1, probe.at_ms));
            // Core typed the chunk, then its answer was lost.
            let outcome =
                crate::warm::settle_lost_send(&db, Some(&probe), crate::core::Failure::Uncertain).await;
            assert_eq!(crate::finish_task(&db, chunk, outcome).unwrap().started, Some(true));
            let reply = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
                "step_index":step + 2,"content":format!("Summary {part}")});
            append(&format!("{reply}\n"));
            step += 2;
            chunks.push(chunk);
        }
        let log = Transcript::read(&file, STEPS_READ_LIMIT).unwrap().unwrap();
        recover_replies(db.file(), &key, CONVERSATION, &file, &log).unwrap();
        let conn = db.db().unwrap();
        for (part, chunk) in (2..=4).zip(chunks) {
            let saved: (String, Option<String>, String) = conn
                .query_row(
                    "SELECT t.state, t.task_origin, r.text FROM journal t
                     JOIN task_reply_receipts l ON l.task=t.id JOIN journal r ON r.id=l.reply WHERE t.id=?",
                    [chunk],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(saved, ("sent".into(), None, format!("Summary {part}")));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_send_stays_unconfirmed_without_its_exact_input() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        fs::write(&file, input_line("Another prompt", 5, probe.at_ms)).unwrap();
        let outcome =
            crate::warm::settle_lost_send(&db, Some(&probe), crate::core::Failure::Uncertain).await;
        assert!(matches!(outcome, Err(crate::core::Failure::Uncertain)));
        // A refusal says that nothing was typed, whatever the transcript holds.
        fs::write(&file, input_line("Audit", 5, probe.at_ms)).unwrap();
        let refused = crate::core::Failure::Rejected("blocked".into(), "Needs input".into());
        assert!(matches!(
            crate::warm::settle_lost_send(&db, Some(&probe), refused).await,
            Err(crate::core::Failure::Rejected(..))
        ));
        // Without a transcript there is nothing to go by.
        let lost = crate::warm::settle_lost_send(&db, None, crate::core::Failure::Uncertain).await;
        assert!(crate::finish_task(&db, task, lost).is_err());
        let state: String = db
            .db()
            .unwrap()
            .query_row("SELECT state FROM journal WHERE id=?", [task], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "unconfirmed");
    }

    #[test]
    fn first_session_binds_multiline_input_on_either_side_of_submit() {
        let prompt = "Audit the build.\nPreserve the output.\n";
        for already_written in [false, true] {
            let (tmp, db, task, old, file) = dispatch_fixture();
            db.db()
                .unwrap()
                .execute(
                    "UPDATE journal SET usage_thread=NULL WHERE launch_key=?",
                    [&old.launch],
                )
                .unwrap();
            let probe = Dispatch::begin_at(&db, &old.launch, Some(task), prompt, tmp.path().to_owned())
                .unwrap();
            // The provider stamps whole seconds. Simulate a slow first input and
            // transport finishing before the submit hook takes its write lock.
            let start = history::now() - 2000;
            db.db()
                .unwrap()
                .execute(
                    "UPDATE antigravity_dispatches SET dispatched_ms=? WHERE task=?",
                    params![start, task],
                )
                .unwrap();
            let probe = Dispatch {
                at_ms: start,
                ..probe
            };
            db.finish(task, history::State::StartNotObserved, None, None)
                .unwrap();
            let input = input_line(prompt, 5, (start / 1000 + 1) * 1000);
            if already_written {
                fs::write(&file, &input).unwrap();
            }
            let session = Session {
                conversation_id: CONVERSATION.into(),
                workspace_paths: vec![],
                cwd: None,
                prompt: Some(prompt.into()),
            };
            bind_session(db.file(), &probe.launch, &session, tmp.path()).unwrap();
            if !already_written {
                fs::write(&file, &input).unwrap();
            }
            assert!(probe.observed(&db));
        }
    }

    #[test]
    fn transcript_probe_rejects_stale_unrelated_and_incomplete_input() {
        let (_tmp, db, _, probe, file) = dispatch_fixture();
        let good = input_line("Audit", 5, probe.at_ms);
        for bad in [
            input_line("Other", 5, probe.at_ms),
            input_line("Audit", 4, probe.at_ms),
            input_line("Audit", 5, probe.at_ms - 5000),
            good.trim_end().into(),
            format!("{good}{{bad\n"),
        ] {
            fs::write(&file, bad).unwrap();
            assert!(!probe.observed(&db));
        }
        fs::remove_file(&file).unwrap();
        assert!(!probe.observed(&db));
        fs::write(&file, &good).unwrap();
        db.db()
            .unwrap()
            .execute(
                "UPDATE journal SET usage_thread=? WHERE launch_key=?",
                params![OTHER, probe.launch],
            )
            .unwrap();
        assert!(!probe.observed(&db));
    }

    #[test]
    fn dispatch_unstarted_after_exit_enforces_strict_transcript_invariant() {
        let (tmp, db, task, probe, file) = dispatch_fixture();
        // `dispatch_fixture` starts with step_index 4 on disk and records `after_step = Some(4)`.
        assert_eq!(probe.after_step, Some(4));
        assert!(dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));

        // An earlier turn's reply whose journal id > task (queued before the earlier reply finished)
        // but at_ms < dispatched_ms must NOT block proven non-start recovery.
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES(?1,'core','t1',100,'Alpha','reply','received','earlier reply',?2)",
                params![probe.launch, probe.at_ms - 10],
            )
            .unwrap();
        assert!(dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));

        // Any appended step (even non-matching or later step_index) fails closed.
        let original = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{original}{}", input_line("Audit", 5, probe.at_ms))).unwrap();
        assert!(!dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));

        // Incomplete trailing line (no newline) fails closed.
        fs::write(&file, format!("{original}{{\"step_index\":5")).unwrap();
        assert!(!dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));

        // Missing transcript fails closed.
        fs::remove_file(&file).unwrap();
        assert!(!dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));

        // Restored transcript succeeds again.
        fs::write(&file, &original).unwrap();
        assert!(dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));

        // A reply arriving at/after dispatched_ms fails closed.
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO journal(reply_for,core_id,address,created_ms,agent,kind,state,text,at_ms)
                 VALUES(?1,'core','t1',100,'Alpha','reply','received','post-dispatch reply',?2)",
                params![probe.launch, probe.at_ms],
            )
            .unwrap();
        assert!(!dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));
        db.db()
            .unwrap()
            .execute("DELETE FROM journal WHERE text='post-dispatch reply'", [])
            .unwrap();

        // Missing or negative pre-send `after_step` (e.g. Turn 1 before transcript exists) fails closed.
        for bad_step in [None, Some(-1i64)] {
            db.db()
                .unwrap()
                .execute(
                    "UPDATE antigravity_dispatches SET after_step=?1 WHERE task=?2",
                    params![bad_step, task],
                )
                .unwrap();
            assert!(!dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));
        }
        db.db()
            .unwrap()
            .execute("UPDATE antigravity_dispatches SET after_step=4 WHERE task=?1", [task])
            .unwrap();

        // Changed conversation binding fails closed.
        db.db()
            .unwrap()
            .execute(
                "UPDATE journal SET usage_thread=?1 WHERE launch_key=?2",
                params![OTHER, probe.launch],
            )
            .unwrap();
        assert!(!dispatch_unstarted_after_exit_in(&db, &probe.launch, None, task, tmp.path()));
    }

    #[test]
    fn early_stop_after_generic_error_recovers_step_57_once_before_next_dispatch() {
        let (tmp, db, task, probe, file) = dispatch_fixture();
        let workspace = tmp.path().join("bot");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        db.db().unwrap().execute(
            "UPDATE antigravity_dispatches SET after_step=53 WHERE task=?", [task],
        ).unwrap();
        // Mark the recovered prompt as a user task: commit 615c602d intentionally keeps
        // reply_to_id NULL for unresolved task_origin='system' dispatches.
        db.db().unwrap().execute(
            "UPDATE journal SET task_origin='user' WHERE id=?", [task],
        ).unwrap();
        let tool = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
            "step_index":55,"tool_calls":[{"name":"browser_snapshot"}]});
        let error = json!({"type":"GENERIC","source":"MODEL","status":"ERROR",
            "step_index":56,"content":"waiting_for_person"});
        let partial = format!("{}{tool}\n{error}\n", input_line("Audit", 54, probe.at_ms));
        fs::write(&file, &partial).unwrap();
        let hook = json!({"workspacePaths":[workspace],"conversationId":CONVERSATION,
            "transcriptPath":file,"terminationReason":"model_stop"}).to_string();
        let stop = || capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &hook).unwrap();
        let poll = || {
            let log = Transcript::read(&file, STEPS_READ_LIMIT).unwrap().unwrap();
            recover_replies(db.file(), &probe.launch, CONVERSATION, &file, &log).unwrap();
        };
        let count = || db.db().unwrap().query_row(
            "SELECT count(*) FROM journal WHERE kind='reply'", [], |r| r.get::<_, i64>(0),
        ).unwrap();
        stop();
        poll();
        assert_eq!(count(), 0);

        let reply = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
            "step_index":57,"content":"Please finish signing in."});
        fs::write(&file, format!("{partial}{reply}\n")).unwrap();
        let terminal = serde_json::from_value(
            json!({"address":"t1","state":"live","created_ms":1}),
        ).unwrap();
        let (next, _) = db.start_task("core", &terminal, "Next", None, false, &[]).unwrap();
        let dispatch = Dispatch::begin_at(
            &db, &probe.launch, Some(next), "Next", tmp.path().to_owned(),
        ).unwrap();
        assert_eq!(dispatch.after_step, Some(57));
        assert_eq!(count(), 1);
        poll();
        stop();
        assert_eq!(count(), 1);
        let saved = db.db().unwrap().query_row(
            "SELECT j.text,j.reply_to_id,r.task FROM journal j
             JOIN task_reply_receipts r ON r.reply=j.id WHERE j.reply_for=? AND j.event_key=?",
            params![probe.launch, format!("agy:{CONVERSATION}:57")],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
        ).unwrap();
        assert_eq!(saved, ("Please finish signing in.".to_owned(), task, task));
    }

    #[test]
    fn poll_recovers_completed_turn_even_after_new_input_and_ignores_unmatched_turns() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        let reply = |index| json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
            "step_index":index,"content":"Finished."});
        fs::write(&file, format!("{}{}\n{}{}\n", input_line("Audit", 54, probe.at_ms),
            reply(57), input_line("Unrelated", 58, probe.at_ms), reply(61))).unwrap();
        let log = Transcript::read(&file, STEPS_READ_LIMIT).unwrap().unwrap();
        for _ in 0..2 {
            recover_replies(db.file(), &probe.launch, CONVERSATION, &file, &log).unwrap();
        }
        let conn = db.db().unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM journal WHERE kind='reply'", [],
            |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(conn.query_row(
            "SELECT event_key FROM journal JOIN task_reply_receipts ON reply=id WHERE task=?",
            [task], |r| r.get::<_, String>(0),
        ).unwrap(), format!("agy:{CONVERSATION}:57"));
    }

    fn audit_turn(index: i64, at: i64) -> String {
        let reply = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
            "step_index":index + 1,"content":"Finished."});
        format!("{}{reply}\n", input_line("Audit", index, at))
    }

    fn final_line(text: &str, step: i64, at: i64) -> String {
        json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":step,"content":text,
            "created_at":chrono::DateTime::from_timestamp_millis(at).unwrap().to_rfc3339()})
        .to_string()
            + "\n"
    }

    fn guard_line(step: i64, at: i64) -> String {
        input_line(&format!("{} Stop now.", crate::bots::turn_guard::MARATHON_STEER_PREFIX), step, at)
    }

    /// Every saved reply with the task it is linked to, oldest first.
    fn linked_replies(db: &history::History) -> Vec<(String, String, i64)> {
        let conn = db.db().unwrap();
        let mut query = conn.prepare(
            "SELECT j.event_key,j.text,l.task_id FROM journal j JOIN journal_reply_links l ON l.reply_id=j.id
             WHERE j.kind='reply' ORDER BY j.id",
        ).unwrap();
        query.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    }

    fn mark_user(db: &history::History, task: i64) {
        db.db().unwrap().execute("UPDATE journal SET task_origin='user' WHERE id=?", [task]).unwrap();
    }

    #[test]
    fn a_reply_before_a_guardrail_is_saved_with_its_choices_after_the_later_reply_won() {
        let (tmp, db, task, probe, file) = dispatch_fixture();
        mark_user(&db, task);
        let workspace = tmp.path().join("bot");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        let card = "Orange needs a choice.\n\n```choices\nBuy the eSIM?\n- Yes\n- No\n```";
        fs::write(&file, format!("{}{}{}{}", input_line("Audit", 5, probe.at_ms), final_line(card, 6, probe.at_ms),
            guard_line(7, probe.at_ms), final_line("Already finished.", 8, probe.at_ms))).unwrap();
        let hook = json!({"workspacePaths":[workspace],"conversationId":CONVERSATION,"transcriptPath":file,
            "terminationReason":"model_stop"}).to_string();
        capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &hook).unwrap();
        for _ in 0..2 {
            drain_replies(db.file(), &probe.launch, CONVERSATION, &file).unwrap();
        }
        assert_eq!(linked_replies(&db), [
            (format!("agy:{CONVERSATION}:8"), "Already finished.".to_owned(), task),
            (format!("agy:{CONVERSATION}:6"), card.to_owned(), task),
        ]);
    }

    /// Saves `text` as the reply to `task`, as the ACP wrapper does at the end of a turn.
    fn wrapper_saves(db: &history::History, launch: &str, task: i64, event: &str, text: &str) {
        let mut conn = history::connection(db.file()).unwrap();
        let tx = conn.transaction().unwrap();
        history::publish_hook_reply_on(&tx, launch, "Antigravity CLI", text, Some(event), None).unwrap();
        let reply: i64 = tx.query_row("SELECT id FROM journal WHERE event_key=?1", [event], |r| r.get(0)).unwrap();
        tx.execute("INSERT OR IGNORE INTO task_reply_receipts(task,reply) VALUES(?1,?2)", [task, reply]).unwrap();
        history::link_reply_to_task(&tx, reply, task).unwrap();
        tx.commit().unwrap();
    }

    /// `final_line` of a step that used 115 tokens.
    fn counted_line(text: &str, step: i64, at: i64) -> String {
        let mut line: Value = serde_json::from_str(&final_line(text, step, at)).unwrap();
        for (field, tokens) in [("input_tokens", 10), ("cache_read_tokens", 100), ("output_tokens", 5)] {
            line[field] = json!(tokens);
        }
        format!("{line}\n")
    }

    /// The context size saved with the journal row whose `column` is `key`.
    fn context_tokens(db: &history::History, column: &str, key: &str) -> Option<i64> {
        db.db().unwrap().query_row(
            &format!("SELECT json_extract(session_usage,'$.context_tokens') FROM journal WHERE {column}=?1"),
            [key], |r| r.get(0),
        ).unwrap()
    }

    #[test]
    fn a_reply_that_the_acp_wrapper_saved_is_not_saved_again_from_the_transcript_and_gets_its_usage() {
        // The wrapper cuts the line break at the end, and joins all that the turn said.
        for saved in ["The build is green.", "Let me look.The build is green."] {
            let (_tmp, db, task, probe, file) = dispatch_fixture();
            mark_user(&db, task);
            let event = format!("agy-acp:{CONVERSATION}:46");
            wrapper_saves(&db, &probe.launch, task, &event, saved);
            fs::write(&file, format!("{}{}", input_line("Audit", 5, probe.at_ms),
                counted_line("The build is green.\n", 6, probe.at_ms))).unwrap();
            for _ in 0..2 {
                drain_replies(db.file(), &probe.launch, CONVERSATION, &file).unwrap();
            }
            assert_eq!(linked_replies(&db), [(event.clone(), saved.to_owned(), task)]);
            // ACP reports no usage, and the rotation of a full session needs it.
            assert_eq!(context_tokens(&db, "event_key", &event), Some(115));
            assert_eq!(context_tokens(&db, "launch_key", &probe.launch), Some(115));
        }
    }

    #[test]
    fn a_later_stop_that_sees_no_usage_does_not_wipe_that_of_the_acp_reply() {
        let (tmp, db, task, probe, file) = dispatch_fixture();
        mark_user(&db, task);
        let workspace = tmp.path().join("bot");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        let event = format!("agy-acp:{CONVERSATION}:46");
        wrapper_saves(&db, &probe.launch, task, &event, "The build is green.");
        let input = input_line("Audit", 5, probe.at_ms);
        fs::write(&file, format!("{input}{}", counted_line("The build is green.\n", 6, probe.at_ms))).unwrap();
        drain_replies(db.file(), &probe.launch, CONVERSATION, &file).unwrap();
        assert_eq!(context_tokens(&db, "event_key", &event), Some(115));

        fs::write(&file, format!("{input}{}", final_line("The build is green.\n", 6, probe.at_ms))).unwrap();
        let hook = json!({"workspacePaths":[workspace],"conversationId":CONVERSATION,"transcriptPath":file,
            "terminationReason":"model_stop"}).to_string();
        for _ in 0..2 {
            capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &hook).unwrap();
        }
        assert_eq!(context_tokens(&db, "event_key", &event), Some(115));
        assert_eq!(context_tokens(&db, "launch_key", &probe.launch), Some(115));
        assert_eq!(linked_replies(&db), [(event, "The build is green.".to_owned(), task)]);
    }

    #[test]
    fn a_reply_without_any_words_matches_no_other_reply() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        mark_user(&db, task);
        fs::write(&file, format!("{}{}", input_line("Audit", 5, probe.at_ms),
            final_line("The build is green.\n", 6, probe.at_ms))).unwrap();
        drain_replies(db.file(), &probe.launch, CONVERSATION, &file).unwrap();
        let conn = history::connection(db.file()).unwrap();
        history::publish_reply_on(&conn, &probe.launch, "Antigravity CLI", "The build is green.",
            Some(&format!("agy-acp:{CONVERSATION}:46"))).unwrap();
        let in_wrapper = |text: &str| {
            wrapper_reply(&conn, &probe.launch, CONVERSATION, text, Some(probe.at_ms)).unwrap()
        };
        let in_transcript = || transcript_reply(&conn, &probe.launch, CONVERSATION, task, "The build is green.").unwrap();
        assert!(in_wrapper("The build is green.\n").is_some());
        assert!(in_transcript().is_some());
        for empty in ["", " \n\t ", "[reply-to:5]", "[reply-to:5, 6] \n"] {
            assert_eq!(in_wrapper(empty), None, "{empty:?}");
            conn.execute("UPDATE journal SET text=?1 WHERE event_key=?2", params![empty, format!("agy:{CONVERSATION}:6")]).unwrap();
            assert_eq!(in_transcript(), None, "{empty:?}");
        }
    }

    #[test]
    fn a_line_break_at_the_end_does_not_make_a_saved_reply_a_new_one() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        mark_user(&db, task);
        wrapper_saves(&db, &probe.launch, task, "other:1", "The build is green.");
        fs::write(&file, format!("{}{}", input_line("Audit", 5, probe.at_ms),
            final_line("The build is green. \n\n", 6, probe.at_ms))).unwrap();
        drain_replies(db.file(), &probe.launch, CONVERSATION, &file).unwrap();
        assert_eq!(linked_replies(&db), [("other:1".to_owned(), "The build is green.".to_owned(), task)]);
    }

    #[test]
    fn a_reply_that_began_after_the_acp_turn_ended_is_still_saved() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        mark_user(&db, task);
        let event = format!("agy-acp:{CONVERSATION}:46");
        wrapper_saves(&db, &probe.launch, task, &event, "The build runs. Done.");
        let system = json!({"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","step_index":7,"content":"Task finished."});
        fs::write(&file, format!("{}{}{system}\n{}", input_line("Audit", 5, probe.at_ms),
            final_line("The build runs. Done.\n", 6, probe.at_ms),
            final_line("Done.", 8, history::now() + 60_000))).unwrap();
        drain_replies(db.file(), &probe.launch, CONVERSATION, &file).unwrap();
        assert_eq!(linked_replies(&db), [
            (event, "The build runs. Done.".to_owned(), task),
            (format!("agy:{CONVERSATION}:8"), "Done.".to_owned(), task),
        ]);
    }

    #[test]
    fn the_acp_wrapper_finds_the_reply_that_the_transcript_already_gave_for_its_turn() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        mark_user(&db, task);
        fs::write(&file, format!("{}{}", input_line("Audit", 5, probe.at_ms),
            final_line("The build is green.\n", 6, probe.at_ms))).unwrap();
        drain_replies(db.file(), &probe.launch, CONVERSATION, &file).unwrap();
        let conn = history::connection(db.file()).unwrap();
        let found = |text: &str| transcript_reply(&conn, &probe.launch, CONVERSATION, task, text).unwrap();
        assert!(found("Let me look.The build is green.").is_some());
        assert_eq!(found("The build is green. One test is slow."), None, "it says more than the transcript did");
        // The reply of an earlier turn says nothing about this one, even with the same text.
        conn.execute("UPDATE antigravity_dispatches SET after_step=6 WHERE task=?1", [task]).unwrap();
        assert_eq!(found("The build is green."), None);
    }

    #[test]
    fn the_model_rests_only_after_the_newest_step_of_its_own_turn() {
        let at = 1_900_000_000_000;
        let rests = |text: &str, since: i64| {
            super::rests(&Transcript { bytes: text.as_bytes().to_vec(), partial: false }, since)
        };
        let step = |kind: &str, status: &str, index: i64| {
            format!("{}\n", json!({"type":kind,"status":status,"step_index":index,"content":"Task id"}))
        };
        let works = format!("{}{}", input_line("Audit", 5, at), step("GENERIC", "RUNNING", 6));
        let replied = format!("{works}{}", final_line("The render runs.", 7, at));
        assert!(!rests(&works, at));
        assert!(rests(&replied, at), "a background task may still run");
        assert!(rests(&format!("{replied}{}", step("GENERIC", "DONE", 6)), at), "news of an older step");
        for index in [6, 8] {
            let woken = format!("{replied}{}", step("SYSTEM_MESSAGE", "DONE", index));
            assert!(!rests(&woken, at), "the end of a task wakes the model, whatever its index is");
            assert!(!rests(&format!("{woken}{}", step("GENERIC", "DONE", 6)), at));
        }
        assert!(!rests(&format!("{replied}{}", step("GENERIC", "RUNNING", 8)), at), "a new tool call");
        for (status, calls, index) in [("DONE", json!([{"name":"run_command"}]), 8), ("RUNNING", json!([]), 8), ("RUNNING", json!([]), 6)] {
            let planner = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":status,"step_index":index,
                "content":"Now the next part.","tool_calls":calls,
                "created_at":chrono::DateTime::from_timestamp_millis(at).unwrap().to_rfc3339()});
            let goes_on = format!("{replied}{planner}\n");
            assert!(!rests(&goes_on, at), "the model went on after the reply: {planner}");
            assert!(!rests(&format!("{goes_on}{}", step("GENERIC", "DONE", 5)), at));
        }
        let corrupt = format!("{replied}{}\n", r#"{"type":"GENERIC","step_index":6,"#);
        assert!(!rests(&corrupt, at), "nobody knows what the line says");
        assert!(!rests(&format!("{corrupt}{}", step("GENERIC", "DONE", 6)), at));
        let newer = format!("{}{replied}", step("GENERIC", "DONE", 9));
        assert!(rests(&newer, at), "an earlier line can have a higher index");
        assert!(!rests(&format!("{replied}{}", input_line("Next", 8, at)), at));
        assert!(!rests(&replied, at + 5_000), "the reply of a turn before");
        assert!(!rests(replied.trim_end(), at), "a line that is still being written");
        assert!(!rests("", at));
    }

    #[test]
    fn the_next_dispatch_first_saves_a_reply_that_followed_a_guardrail() {
        let (tmp, db, task, probe, file) = dispatch_fixture();
        mark_user(&db, task);
        fs::write(&file, format!("{}{}{}", input_line("Audit", 5, probe.at_ms), guard_line(6, probe.at_ms),
            final_line("On it.", 7, probe.at_ms))).unwrap();
        let next = Dispatch::begin_at(&db, &probe.launch, None, "Next", tmp.path().into()).unwrap();
        assert_eq!(next.after_step, Some(7));
        assert_eq!(linked_replies(&db), [(format!("agy:{CONVERSATION}:7"), "On it.".to_owned(), task)]);
    }

    #[test]
    fn a_system_message_in_the_turn_does_not_cost_the_reply_before_it() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        mark_user(&db, task);
        let system = json!({"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","step_index":7,"content":"Task finished."});
        fs::write(&file, format!("{}{}{system}\n{}", input_line("Audit", 5, probe.at_ms),
            final_line("First answer.", 6, probe.at_ms), final_line("Second answer.", 8, probe.at_ms))).unwrap();
        drain_replies(db.file(), &probe.launch, CONVERSATION, &file).unwrap();
        assert_eq!(linked_replies(&db), [
            (format!("agy:{CONVERSATION}:6"), "First answer.".to_owned(), task),
            (format!("agy:{CONVERSATION}:8"), "Second answer.".to_owned(), task),
        ]);
    }

    #[test]
    fn identical_inputs_only_recover_once_per_unanswered_dispatch() {
        let (tmp, db, first, probe, file) = dispatch_fixture();
        let mut seen = SeenTranscripts::new();
        let turns = format!("{}{}", audit_turn(5, probe.at_ms), audit_turn(7, probe.at_ms));
        fs::write(&file, &turns).unwrap();
        poll_transcript(db.file(), &probe.launch, CONVERSATION, &file, &mut seen, |_| {}).unwrap();
        let replies = || {
            let conn = db.db().unwrap();
            let mut query = conn.prepare(
                "SELECT j.event_key,r.task FROM journal j LEFT JOIN task_reply_receipts r ON r.reply=j.id
                 WHERE j.kind='reply' ORDER BY j.id",
            ).unwrap();
            query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)))
                .unwrap().collect::<Result<Vec<_>, _>>().unwrap()
        };
        let mut expected = vec![(format!("agy:{CONVERSATION}:6"), Some(first))];
        assert_eq!(replies(), expected);

        let terminal = serde_json::from_value(
            json!({"address":"t1","state":"live","created_ms":1}),
        ).unwrap();
        let (second, _) = db.start_task("core", &terminal, "Audit", None, false, &[]).unwrap();
        let next = Dispatch::begin_at(&db, &probe.launch, Some(second), "Audit", tmp.path().into()).unwrap();
        assert_eq!(next.after_step, Some(8));
        fs::write(&file, format!("{turns}{}", audit_turn(9, next.at_ms))).unwrap();
        poll_transcript(db.file(), &probe.launch, CONVERSATION, &file, &mut seen, |_| {}).unwrap();
        expected.push((format!("agy:{CONVERSATION}:10"), Some(second)));
        assert_eq!(replies(), expected);
    }

    #[test]
    fn missing_full_input_keeps_compact_stamp_retryable() {
        let (_tmp, db, task, probe, file) = dispatch_fixture();
        let mut seen = SeenTranscripts::new();
        let full = audit_turn(5, probe.at_ms);
        let (input, rest) = full.split_once('\n').unwrap();
        let mut clipped: Value = serde_json::from_str(input).unwrap();
        clipped["truncated_fields"] = json!(["content"]);
        clipped["content"] = json!("Au");
        fs::write(&file, format!("{clipped}\n{rest}")).unwrap();
        let poll = |seen: &mut SeenTranscripts| {
            poll_transcript(db.file(), &probe.launch, CONVERSATION, &file, seen, |_| {})
        };
        assert!(poll(&mut seen).is_err());
        assert!(!seen.contains_key(&probe.launch));
        fs::write(file.with_file_name("transcript_full.jsonl"), full).unwrap();
        poll(&mut seen).unwrap();
        assert!(seen.contains_key(&probe.launch));
        assert_eq!(db.db().unwrap().query_row(
            "SELECT task FROM task_reply_receipts", [], |r| r.get::<_, i64>(0),
        ).unwrap(), task);
    }

    #[test]
    fn failed_pre_dispatch_save_retries_unchanged_transcript_once() {
        let (tmp, db, task, probe, file) = dispatch_fixture();
        fs::write(&file, audit_turn(5, probe.at_ms)).unwrap();
        let mut seen = SeenTranscripts::new();
        db.db().unwrap().execute_batch(
            "CREATE TRIGGER fail_reply BEFORE INSERT ON journal WHEN NEW.kind='reply'
             BEGIN SELECT RAISE(ABORT,'transient failure'); END;",
        ).unwrap();
        let poll = |seen: &mut SeenTranscripts| {
            poll_transcript(db.file(), &probe.launch, CONVERSATION, &file, seen, |_| {})
        };
        assert!(poll(&mut seen).is_err());
        assert!(seen.is_empty());
        // Even a previously cached stamp must be invalidated by a failed drain.
        let meta = fs::metadata(&file).unwrap();
        seen.insert(
            probe.launch.clone(),
            ((meta.len(), meta.modified().ok()), None, RECOVERY_RETRY.load(Ordering::Relaxed)),
        );
        let next = Dispatch::begin_at(&db, &probe.launch, None, "Next", tmp.path().into()).unwrap();
        assert_eq!(next.after_step, Some(6));
        assert!(poll(&mut seen).is_err());
        db.db().unwrap().execute_batch("DROP TRIGGER fail_reply").unwrap();
        poll(&mut seen).unwrap();
        poll(&mut seen).unwrap();
        assert_eq!(db.db().unwrap().query_row(
            "SELECT count(*),min(r.task) FROM journal j LEFT JOIN task_reply_receipts r ON r.reply=j.id
             WHERE j.kind='reply'", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ).unwrap(), (1, task));
    }

    #[test]
    fn stop_reconciles_exact_dispatch_once_in_either_commit_order() {
        for (finish_first, initial, expected) in [
            (true, history::State::StartNotObserved, "sent"),
            (false, history::State::StartNotObserved, "sent"),
            (true, history::State::NotSent, "not_sent"),
        ] {
            let (tmp, db, task, probe, file) = dispatch_fixture();
            let workspace = tmp.path().join("bot");
            fs::create_dir(&workspace).unwrap();
            fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
            let (other, _) = db
                .start_launch("core", "other", "Audit", None, "{}", "")
                .unwrap()
                .unwrap();
            db.finish(other, history::State::StartNotObserved, None, None)
                .unwrap();
            let model = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":6,"content":"Finished."});
            fs::write(
                &file,
                format!("{}{model}\n", input_line("Audit", 5, probe.at_ms)),
            )
            .unwrap();
            let hook = json!({"workspacePaths":[workspace],"conversationId":CONVERSATION,"transcriptPath":file,
                "terminationReason":"model_stop"}).to_string();
            let stop =
                || capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &hook).unwrap();
            db.db().unwrap().execute("INSERT INTO bot_outbox(bot,text,cause,state,created_ms,give_up_ms,task,delivery_receipt)
                VALUES ('bot','Audit','outcome','typing',0,?1,?2,'uncertain')",params![i64::MAX, task]).unwrap();
            if !finish_first {
                // Older versions left ambiguous attempts typed before a Stop arrived.
                db.db().unwrap().execute("UPDATE bot_outbox SET state='typed' WHERE task=?", [task]).unwrap();
                stop();
            }
            db.finish(task, initial, None, None).unwrap();
            stop();
            stop();
            if expected == "sent" {
                crate::bots::write(&db, crate::bots::rules::give_up).unwrap();
                assert_eq!(
                    db.db()
                        .unwrap()
                        .query_row(
                            "SELECT delivery_receipt FROM bot_outbox WHERE task=?",
                            [task],
                            |r| r.get::<_, String>(0)
                        )
                        .unwrap(),
                    "acknowledged"
                );
            }
            let db = db.db().unwrap();
            let state = |id| {
                db.query_row("SELECT state FROM journal WHERE id=?", [id], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
            };
            assert_eq!(state(task), expected);
            assert_eq!(state(other), "start_not_observed");
            assert_eq!(
                db.query_row("SELECT count(*) FROM journal WHERE kind='reply'", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
        }
    }

    #[test]
    fn saves_only_the_current_final_model_text() {
        let msg = br#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":8,"content":"Hello","thinking":"private"}"#.as_slice();
        let user = br#"{"type":"USER_INPUT"}"#.as_slice();
        let tool = br#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":9,"content":"Working","tool_calls":[{}]}"#.as_slice();
        assert_eq!(
            final_step([msg, user].into_iter()),
            Some(FinalStep {
                index: 8,
                text: "Hello".into(),
                truncated: false,
            })
        );
        assert_eq!(final_step([user, msg].into_iter()), None);
        assert_eq!(final_step([tool, msg].into_iter()), None);
    }

    #[test]
    fn stop_records_session_and_turn_usage() {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path();
        let workspace = home.join("bot");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        let id = "00000000-0000-0000-0000-000000000001";
        let logs = home.join(".gemini/antigravity-cli/brain").join(id).join(LOGS);
        fs::create_dir_all(&logs).unwrap();
        let path = logs.join("transcript.jsonl");
        let model = |i, raw, cache: Option<i64>, out| {
            let mut step = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
                "step_index":i,"content":"ok","input_tokens":raw,"output_tokens":out,"model":"fixture"});
            if let Some(n) = cache { step["cache_read_tokens"] = json!(n); }
            step.to_string()
        };
        let transcript = [
            model(1, 10, Some(40), 2),
            json!({"type":"USER_INPUT"}).to_string(),
            model(3, 5, Some(20), 1), model(3, 5, Some(20), 1),
            "{malformed".into(), json!({"type":"CHECKPOINT","input_tokens":400}).to_string(),
            json!({"type":"PLANNER_RESPONSE","step_index":4}).to_string(), model(5, 6, None, 2),
        ].join("\n");
        let tail = Transcript { bytes: transcript.as_bytes().to_vec(), partial: true };
        let (session, turn) = tail.usage(5);
        assert!(session.is_none());
        assert_eq!(turn.unwrap().total_tokens, 34);
        fs::write(&path, &transcript).unwrap();
        let history = history::History::open_at(&home.join("data")).unwrap();
        let (_, launch) = history.start_launch("core", "fixture", "Ask", None, "{}", "").unwrap().unwrap();
        let payload = json!({"conversationId":id, "transcriptPath":path, "workspacePaths":[workspace],
            "terminationReason":"model_stop"}).to_string();
        for _ in 0..2 { capture_stop(history.file(), &launch, &workspace, home, &payload).unwrap(); }
        let db = history.db().unwrap();
        let rows: Vec<(String, String, String)> = db.prepare(
            "SELECT kind,usage_thread,session_usage FROM journal WHERE session_usage IS NOT NULL ORDER BY id"
        ).unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(rows.len(), 2);
        for ((kind, thread, data), (input, uncached, cached, output)) in rows.iter().zip([(81,21,60,5),(31,11,20,3)]) {
            assert_eq!(kind == "reply", input == 31);
            assert_eq!(thread, id);
            let report: SessionUsage = serde_json::from_str(data).unwrap();
            assert_eq!((report.input_tokens, report.uncached_input_tokens, report.cache_read_tokens, report.output_tokens),
                (Some(input), Some(uncached), Some(cached), Some(output)));
            assert_eq!(report.model.as_deref(), Some("fixture"));
            assert_eq!(report.total_tokens, input+output);
            assert_eq!(report.context_tokens, Some(8));
        }
    }

    #[test]
    fn capture_recovers_full_transcript_across_symlinked_home_and_rejects_escaped_logs() {
        let scratch = tempfile::tempdir().unwrap();
        let real_root = scratch.path().join("private");
        fs::create_dir_all(&real_root).unwrap();
        let linked_root = scratch.path().join("var");
        std::os::unix::fs::symlink(&real_root, &linked_root).unwrap();

        let home = linked_root.join("home");
        let workspace = linked_root.join("bot");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();

        let conv = "6174af3f-92c6-459e-88f5-5955c66cd326";
        let logs = home
            .join(".gemini/antigravity-cli/brain")
            .join(conv)
            .join(LOGS);
        fs::create_dir_all(&logs).unwrap();
        let compact = logs.join("transcript.jsonl");
        let full = logs.join("transcript_full.jsonl");
        fs::write(
            &compact,
            concat!(
                r#"{"type":"USER_INPUT","step_index":0}"#,
                "\n",
                r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":1,"content":"Short <truncated>","truncated_fields":["content"]}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            &full,
            concat!(
                r#"{"type":"USER_INPUT","step_index":0}"#,
                "\n",
                r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":1,"content":"Full untruncated answer."}"#,
                "\n"
            ),
        )
        .unwrap();

        let history = history::History::open_at(&scratch.path().join("data")).unwrap();
        let (_, launch) = history
            .start_launch("core", "bot-123456", "Ask", None, "{}", "")
            .unwrap()
            .unwrap();

        let payload = json!({
            "conversationId": conv,
            "transcriptPath": compact,
            "workspacePaths": [workspace.canonicalize().unwrap()],
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();
        capture_stop(history.file(), &launch, &workspace, &home, &payload).unwrap();

        let conn = history::connection(history.file()).unwrap();
        let saved: String = conn
            .query_row("SELECT text FROM journal WHERE kind='reply'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(saved, "Full untruncated answer.");

        // A symlink inside brain/<conversationId> must be ignored rather than followed.
        let escaped_conv = "11111111-2222-3333-4444-555555555555";
        let outside = scratch.path().join("outside-logs");
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("transcript.jsonl"),
            r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":2,"content":"Forged"}"#,
        )
        .unwrap();
        let escaped_parent = home
            .join(".gemini/antigravity-cli/brain")
            .join(escaped_conv)
            .join(".system_generated");
        fs::create_dir_all(&escaped_parent).unwrap();
        std::os::unix::fs::symlink(&outside, escaped_parent.join("logs")).unwrap();
        let forged = json!({
            "conversationId": escaped_conv,
            "transcriptPath": escaped_parent.join("logs/transcript.jsonl"),
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();
        capture_stop(history.file(), &launch, &workspace, &home, &forged).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM journal WHERE kind='reply'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn session_args_trust_bot_workspace_and_enable_auto_permissions_only_for_plain_launches() {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("home");
        let cfg = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(
            cfg.join("settings.json"),
            r#"{"trustedWorkspaces":["/existing/path"]}"#,
        )
        .unwrap();
        let bot_ws = scratch.path().join("bot-ws");
        fs::create_dir_all(&bot_ws).unwrap();

        let mut normal = Vec::new();
        super::apply_session_args(&mut normal, &bot_ws, Some(&home), true, false, false, false, None);
        assert_eq!(normal.len(), 2);
        assert_eq!(normal[0], "--settings");
        let normal_cfg: Value = serde_json::from_str(normal[1].to_str().unwrap()).unwrap();
        let trusted = normal_cfg["trustedWorkspaces"].as_array().unwrap();
        assert!(trusted.iter().any(|v| v == "/existing/path"));
        assert!(trusted.iter().any(|v| v == bot_ws.to_str().unwrap()));
        assert_eq!(normal_cfg["showFeedbackSurvey"], false);
        assert!(normal_cfg.get("allowNonWorkspaceAccess").is_none());
        assert!(normal_cfg.get("toolPermission").is_none());

        let mut custom = vec!["--mode".into(), "plan".into(), "--settings".into(), "{}".into()];
        super::apply_session_args(&mut custom, &bot_ws, Some(&home), false, true, true, true, None);
        assert_eq!(custom, vec!["--mode", "plan", "--settings", "{}"]);

        let mut auto = vec!["--model".into(), "gemini-4-neon-high".into()];
        super::apply_session_args(&mut auto, &bot_ws, Some(&home), true, true, false, false, None);
        assert_eq!(auto[0], "--model");
        assert_eq!(auto[1], "gemini-4-neon-high");
        assert_eq!(auto[2], "--settings");
        let auto_cfg: Value = serde_json::from_str(auto[3].to_str().unwrap()).unwrap();
        assert_eq!(auto_cfg["showFeedbackSurvey"], false);
        assert_eq!(auto_cfg["allowNonWorkspaceAccess"], true);
        assert_eq!(auto_cfg["artifactReviewPolicy"], "always-proceed");
        assert_eq!(auto_cfg["toolPermission"], "always-proceed");
        assert!(
            auto_cfg["trustedWorkspaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == bot_ws.to_str().unwrap())
        );
        assert_eq!(
            &auto[4..],
            &["--mode", "auto", "--dangerously-skip-permissions"]
        );

        // every_tool overrides auto mode: forces request-review and omits --mode / --dangerously-skip-permissions.
        let mut guarded = vec!["--model".into(), "gemini-4-neon-high".into()];
        super::apply_session_args(&mut guarded, &bot_ws, Some(&home), true, true, false, true, None);
        assert_eq!(guarded.len(), 4);
        let guarded_cfg: Value = serde_json::from_str(guarded[3].to_str().unwrap()).unwrap();
        assert_eq!(guarded_cfg["showFeedbackSurvey"], false);
        assert_eq!(guarded_cfg["toolPermission"], "request-review");
        assert!(guarded_cfg.get("allowNonWorkspaceAccess").is_none());
        assert!(!guarded.iter().any(|arg| arg == "--dangerously-skip-permissions"));
        assert!(!guarded.iter().any(|arg| arg == "--mode"));

        let mut review = vec!["--model".into(), "gemini-4-neon-high".into()];
        super::apply_session_args(&mut review, &bot_ws, Some(&home), true, true, true, false, None);
        assert_eq!(review.len(), 4);
        assert_eq!(review[0], "--model");
        assert_eq!(review[1], "gemini-4-neon-high");
        assert_eq!(review[2], "--settings");
        let review_cfg: Value = serde_json::from_str(review[3].to_str().unwrap()).unwrap();
        assert_eq!(review_cfg["showFeedbackSurvey"], false);
        assert_eq!(review_cfg["allowNonWorkspaceAccess"], false);
        assert_eq!(review_cfg["artifactReviewPolicy"], "always-proceed");
        assert_eq!(review_cfg["toolPermission"], "request-review");
        assert_eq!(
            review_cfg["permissions"],
            json!({
                "deny": [
                    "command(*)",
                    "write_file(*)",
                    "read_url(*)",
                    "execute_url(*)",
                    "download_url(*)",
                    "mcp(*)"
                ],
                "allow": ["read_file(*)"]
            })
        );
        assert!(
            review_cfg["trustedWorkspaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == bot_ws.to_str().unwrap())
        );
        assert!(!review.iter().any(|arg| arg == "--dangerously-skip-permissions"));
        assert!(!review.iter().any(|arg| arg == "--mode"));

        // core_files_directory is kept read-only (deny write_file/edit_file, allow read_file)
        // for both normal and auto Antigravity launches, and never added to trustedWorkspaces.
        let core_files = scratch.path().join("herdr-core-files");
        fs::create_dir_all(&core_files).unwrap();
        let canon_files = fs::canonicalize(&core_files).unwrap();
        let files_str = core_files.to_str().unwrap();
        let canon_str = canon_files.to_str().unwrap();

        for auto_flag in [false, true] {
            let mut guarded = Vec::new();
            super::apply_session_args(
                &mut guarded,
                &bot_ws,
                Some(&home),
                true,
                auto_flag,
                false,
                false,
                Some(&core_files),
            );
            let idx = guarded.iter().position(|a| a == "--settings").unwrap();
            let cfg: Value = serde_json::from_str(guarded[idx + 1].to_str().unwrap()).unwrap();
            assert!(
                !cfg["trustedWorkspaces"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == files_str || v == canon_str)
            );
            let deny = cfg["permissions"]["deny"].as_array().unwrap();
            let allow = cfg["permissions"]["allow"].as_array().unwrap();
            for p in [files_str, canon_str] {
                assert!(deny.iter().any(|v| v == &format!("write_file({p}/**)")), "{deny:?}");
                assert!(deny.iter().any(|v| v == &format!("edit_file({p}/**)")), "{deny:?}");
                assert!(allow.iter().any(|v| v == &format!("read_file({p}/**)")), "{allow:?}");
            }
        }

        // Review helpers keep their strict read-only permissions unchanged when core_files is set.
        let mut review_guarded = Vec::new();
        super::apply_session_args(
            &mut review_guarded,
            &bot_ws,
            Some(&home),
            true,
            true,
            true,
            false,
            Some(&core_files),
        );
        let r_cfg: Value = serde_json::from_str(review_guarded[1].to_str().unwrap()).unwrap();
        assert_eq!(r_cfg["permissions"], review_cfg["permissions"]);

        // Unsafe paths with glob metacharacters are skipped.
        let mut bad_path = Vec::new();
        super::apply_session_args(
            &mut bad_path,
            &bot_ws,
            Some(&home),
            true,
            false,
            false,
            false,
            Some(Path::new("/tmp/core*files")),
        );
        let bad_cfg: Value = serde_json::from_str(bad_path[1].to_str().unwrap()).unwrap();
        assert!(bad_cfg.get("permissions").is_none());

        let local_bin = home.join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        let installed = local_bin.join("agy");
        fs::write(&installed, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            super::resolve_agy_binary(None, Some(&home)),
            Some(installed)
        );
        assert_eq!(
            super::resolve_agy_binary(Some("/custom/agy".into()), Some(&home)),
            Some(PathBuf::from("/custom/agy"))
        );
    }

    #[test]
    fn headless_agy_helpers_disable_browser_without_breaking_base_command() {
        let env_of = |cmd: &std::process::Command, key: &str| {
            cmd.get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new(key))
                .and_then(|(_, v)| v)
                .map(|v| v.to_string_lossy().into_owned())
        };
        let base = super::agy_command(None);
        assert_eq!(env_of(&base, "AGY_RAW").as_deref(), Some("1"));
        assert_eq!(env_of(&base, "BROWSER"), None);

        let models = super::models_command(None);
        assert_eq!(env_of(&models, "AGY_RAW").as_deref(), Some("1"));
        assert_eq!(env_of(&models, "BROWSER").as_deref(), Some("/usr/bin/true"));

        let usage = super::usage_command(None);
        assert_eq!(env_of(&usage, "AGY_RAW").as_deref(), Some("1"));
        assert_eq!(env_of(&usage, "BROWSER").as_deref(), Some("/usr/bin/true"));
    }

    #[test]
    fn managed_account_ready_requires_non_empty_token_file() {
        assert!(super::managed_account_ready(None));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("account");
        fs::create_dir_all(root.join(".gemini/antigravity-cli")).unwrap();
        assert!(!super::managed_account_ready(Some(&root)));

        let token = root.join(".gemini/antigravity-cli/antigravity-oauth-token-unified");
        fs::write(&token, b"").unwrap();
        assert!(!super::managed_account_ready(Some(&root)));

        fs::write(&token, b"non-empty").unwrap();
        assert!(super::managed_account_ready(Some(&root)));
    }

    #[test]
    fn the_browser_bot_registers_global_mcp_config_and_cleans_legacy_plugin() {
        let scratch = tempfile::tempdir().unwrap();
        let folder = scratch.path().join("bot");
        let home = scratch.path().join("home");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        // Pre-existing user server in ~/.gemini/config/mcp_config.json is preserved.
        let global_cfg = home.join(".gemini/config/mcp_config.json");
        fs::write(&global_cfg, r#"{"mcpServers":{"other":{"command":"other-mcp"}}}"#).unwrap();
        // Legacy workspace plugin written by older SwarmHub versions is cleaned up.
        let legacy_dir = folder.join(".agents/plugins/swarmhub");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(legacy_dir.join("plugin.json"), serde_json::to_vec(&super::browser_manifest()).unwrap()).unwrap();
        fs::write(
            legacy_dir.join("mcp_config.json"),
            r#"{"mcpServers":{"browser":{"command":"/old/swarmhub-herdr","args":["mcp-browser"]}}}"#,
        )
        .unwrap();

        super::remove_legacy_browser_plugin(&folder).unwrap();
        super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", true).unwrap();
        assert!(!legacy_dir.exists());
        let config: Value = serde_json::from_slice(&fs::read(&global_cfg).unwrap()).unwrap();
        assert_eq!(
            config,
            json!({
                "mcpServers": {
                    "other": {"command": "other-mcp"},
                    "swarmhub": {"command": "/opt/bin/swarmhub-herdr", "args": ["mcp"]},
                    "swarmhub_browser": {"command": "/opt/bin/swarmhub-herdr", "args": ["mcp-browser"]}
                }
            })
        );
        // Idempotent on repeat calls, and another bot without browser does not remove the shared entry.
        super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", true).unwrap();
        super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", false).unwrap();
        let after: Value = serde_json::from_slice(&fs::read(&global_cfg).unwrap()).unwrap();
        assert_eq!(after, config);
    }

    #[test]
    fn a_swarmhub_plugin_or_custom_mcp_entry_the_person_wrote_is_never_changed_or_removed() {
        let scratch = tempfile::tempdir().unwrap();
        let folder = scratch.path().join("bot");
        let home = scratch.path().join("home");
        let dir = folder.join(".agents/plugins/swarmhub");
        fs::create_dir_all(&dir).unwrap();
        let own = r#"{"name":"swarmhub","version":"2.0.0"}"#;
        fs::write(dir.join("plugin.json"), own).unwrap();
        fs::write(dir.join("skills.md"), "mine").unwrap();
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let global_cfg = home.join(".gemini/config/mcp_config.json");
        let custom_mcp = r#"{"mcpServers":{"swarmhub_browser":{"command":"/custom/browser","args":["--custom"]}}}"#;
        fs::write(&global_cfg, custom_mcp).unwrap();

        super::remove_legacy_browser_plugin(&folder).unwrap();
        super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", false).unwrap();
        super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", true).unwrap();
        assert_eq!(fs::read_to_string(dir.join("plugin.json")).unwrap(), own);
        assert!(dir.join("skills.md").exists());
        let saved: Value = serde_json::from_slice(&fs::read(&global_cfg).unwrap()).unwrap();
        assert_eq!(saved["mcpServers"]["swarmhub_browser"], json!({"command":"/custom/browser","args":["--custom"]}));
        assert_eq!(saved["mcpServers"]["swarmhub"], json!({"command":"/opt/bin/swarmhub-herdr","args":["mcp"]}));
    }

    #[test]
    fn coordination_mcp_registration_preserves_a_custom_server_with_the_same_name() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".gemini/config")).unwrap();
        let config_path = home.path().join(".gemini/config/mcp_config.json");
        let custom = json!({"command": "/custom/swarmhub", "args": ["--custom"]});
        fs::write(&config_path, json!({"mcpServers": {"swarmhub": custom}}).to_string()).unwrap();

        super::install_global_mcp(home.path(), "/opt/bin/swarmhub-herdr", true).unwrap();
        let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
        assert_eq!(config["mcpServers"]["swarmhub"], custom);
        assert_eq!(config["mcpServers"]["swarmhub_browser"]["args"], json!(["mcp-browser"]));
    }

    #[test]
    fn malformed_global_mcp_config_is_skipped_and_existing_permissions_are_preserved() {
        let scratch = tempfile::tempdir().unwrap();
        let folder = scratch.path().join("bot");
        let home = scratch.path().join("home");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let global_cfg = home.join(".gemini/config/mcp_config.json");

        // Malformed JSON skips gracefully without failing launch or overwriting the file.
        let malformed = "{ not valid json";
        fs::write(&global_cfg, malformed).unwrap();
        super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", true).unwrap();
        assert_eq!(fs::read_to_string(&global_cfg).unwrap(), malformed);

        // Existing permissions are preserved when updating a valid config.
        fs::write(&global_cfg, r#"{"mcpServers":{}}"#).unwrap();
        fs::set_permissions(&global_cfg, fs::Permissions::from_mode(0o640)).unwrap();
        super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", true).unwrap();
        let mode = fs::metadata(&global_cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);

        // Symlinked mcp_config.json skips with a warning without failing launch or overwriting target.
        let outside = scratch.path().join("outside.json");
        fs::write(&outside, "{}").unwrap();
        fs::remove_file(&global_cfg).unwrap();
        std::os::unix::fs::symlink(&outside, &global_cfg).unwrap();
        super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", true).unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "{}");
    }

    #[test]
    fn concurrent_and_non_browser_launches_never_clobber_global_mcp_config() {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("home");
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let global_cfg = home.join(".gemini/config/mcp_config.json");
        fs::write(
            &global_cfg,
            r#"{"mcpServers":{"docs":{"command":"docs-mcp","args":[]}},"theme":"dark"}"#,
        )
        .unwrap();

        // Concurrent browser-holder writes + non-browser launches under the same HOME.
        let mut handles = Vec::new();
        for i in 0..8 {
            let home = home.clone();
            handles.push(std::thread::spawn(move || {
                super::install_global_mcp(&home, "/opt/bin/swarmhub-herdr", i % 2 == 0).unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&global_cfg).unwrap()).unwrap();
        assert_eq!(saved["theme"], "dark");
        assert_eq!(saved["mcpServers"]["docs"], json!({"command": "docs-mcp", "args": []}));
        assert_eq!(
            saved["mcpServers"][crate::browser_box::SERVER],
            json!({"command": "/opt/bin/swarmhub-herdr", "args": ["mcp-browser"]})
        );
        assert!(home.join(".gemini/config/.swarmhub-mcp-config.lock").exists());
    }

    #[test]
    fn a_usage_read_that_hangs_is_ended_with_its_whole_group() {
        let folder = tempfile::tempdir().unwrap();
        let pid_file = folder.path().join("grandchild");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg("-c").arg(format!("sleep 30 & echo $! > '{}'; wait", pid_file.display()));
        let started = std::time::Instant::now();
        assert!(super::run_bounded(command, std::time::Duration::from_millis(500)).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        // SAFETY: signal 0 only asks whether the process still exists.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the grandchild was ended with the group");

        let mut left = std::process::Command::new("/bin/sh");
        left.arg("-c").arg(format!("sleep 30 >/dev/null & echo $! > '{}'", pid_file.display()));
        super::run_bounded(left, std::time::Duration::from_secs(5)).unwrap();
        let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        // SAFETY: signal 0 only asks whether the process still exists.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "a leftover after a normal exit is ended too");

        let mut quick = std::process::Command::new("/bin/sh");
        quick.arg("-c").arg("echo '{\"ok\":1}'");
        assert_eq!(super::run_bounded(quick, std::time::Duration::from_secs(5)).unwrap(), b"{\"ok\":1}\n");
        let mut failed = std::process::Command::new("/bin/sh");
        failed.arg("-c").arg("exit 3");
        assert!(super::run_bounded(failed, std::time::Duration::from_secs(5)).is_err());
    }

    #[test]
    fn helper_hook_installs_cleanly_preserves_existing_and_rejects_symlinks() {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("home");
        fs::create_dir_all(&home).unwrap();

        super::install_helper_hook(&home).unwrap();
        let hooks_path = home.join(".gemini/config/hooks.json");
        let parsed: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(parsed.get(super::HELPER_HOOK).is_some());
        assert_eq!(
            parsed[super::HELPER_HOOK]["Stop"][0]["command"],
            super::helper_hook_command("antigravity-reply")
        );
        assert_eq!(
            parsed[super::HELPER_HOOK]["SessionStart"][0]["command"],
            super::helper_hook_command("antigravity-session")
        );
        assert_eq!(
            parsed[super::HELPER_HOOK]["PreToolUse"][0]["matcher"],
            "*"
        );
        assert_eq!(
            parsed[super::HELPER_HOOK]["PreToolUse"][0]["hooks"][0]["command"],
            super::helper_hook_command("tool-activity")
        );
        assert_eq!(
            parsed[super::HELPER_HOOK]["PreToolUse"][0]["hooks"][1]["command"],
            super::helper_tool_review_command()
        );
        assert!(
            !super::helper_tool_review_command().contains("exec "),
            "helper_tool_review_command must not use exec so || exit 2 executes on failure"
        );
        assert_eq!(
            parsed[super::HELPER_HOOK]["PreToolUse"][1]["matcher"],
            super::APPROVAL_TOOL_MATCHER
        );
        assert_eq!(
            parsed[super::HELPER_HOOK]["PreToolUse"][1]["hooks"][0]["command"],
            super::helper_permission_command()
        );
        // Verify helper_tool_review_command exits with 2 when the hook binary fails/missing.
        let missing_status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(super::helper_tool_review_command())
            .env(super::HELPER_ENV, "1")
            .env(crate::agent::TOOL_REVIEW_ENV, "1")
            .env(super::HOOK_EXE_ENV, "/nonexistent/swarmhub-herdr")
            .status()
            .unwrap();
        assert_eq!(missing_status.code(), Some(2));
        // Verify helper_permission_command invokes review-antigravity-permission when enabled,
        // and no-ops when disabled or when SWARMHUB_REVIEW_EVERY_TOOL=1.
        let fake_exe = scratch.path().join("fake-herdr");
        fs::write(&fake_exe, "#!/bin/sh\nprintf 'ran:%s\\n' \"$1\"\n").unwrap();
        fs::set_permissions(&fake_exe, fs::Permissions::from_mode(0o755)).unwrap();
        let perm_on = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(super::helper_permission_command())
            .env(super::HELPER_ENV, "1")
            .env(super::HELPER_APPROVALS_ENV, "1")
            .env_remove(crate::agent::TOOL_REVIEW_ENV)
            .env(super::HOOK_EXE_ENV, &fake_exe)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&perm_on.stdout).trim(), "ran:review-antigravity-permission");
        let perm_every = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(super::helper_permission_command())
            .env(super::HELPER_ENV, "1")
            .env(super::HELPER_APPROVALS_ENV, "1")
            .env(crate::agent::TOOL_REVIEW_ENV, "1")
            .env(super::HOOK_EXE_ENV, &fake_exe)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&perm_every.stdout).trim(), "{}");
        let perm_off = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(super::helper_permission_command())
            .env(super::HELPER_ENV, "1")
            .env_remove(super::HELPER_APPROVALS_ENV)
            .env_remove(crate::agent::TOOL_REVIEW_ENV)
            .env(super::HOOK_EXE_ENV, &fake_exe)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&perm_off.stdout).trim(), "{}");
        assert_eq!(
            parsed[super::HELPER_HOOK]["PostToolUse"][0]["matcher"],
            "*"
        );
        assert_eq!(
            parsed[super::HELPER_HOOK]["PostToolUse"][0]["hooks"][0]["command"],
            super::helper_hook_command("tool-activity")
        );
        assert!(parsed[super::HELPER_HOOK].get("UserPromptSubmit").is_none());

        // Preserves existing user hooks and stays idempotent.
        let mut with_user = parsed.as_object().unwrap().clone();
        with_user.insert("my-custom-hook".into(), json!({"Stop":[{"type":"command","command":"true"}]}));
        fs::write(&hooks_path, serde_json::to_string_pretty(&with_user).unwrap()).unwrap();
        super::install_helper_hook(&home).unwrap();
        let after: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(after["my-custom-hook"], with_user["my-custom-hook"]);
        assert_eq!(after[super::HELPER_HOOK], parsed[super::HELPER_HOOK]);

        // Empty hooks.json is initialized cleanly.
        fs::write(&hooks_path, "").unwrap();
        super::install_helper_hook(&home).unwrap();
        let recovered: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(recovered.get(super::HELPER_HOOK).is_some());

        // Symlinked hooks.json is rejected rather than followed.
        let target = scratch.path().join("outside.json");
        fs::write(&target, "{}").unwrap();
        fs::remove_file(&hooks_path).unwrap();
        std::os::unix::fs::symlink(&target, &hooks_path).unwrap();
        assert!(super::install_helper_hook(&home).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{}");

        // Symlinked ~/.gemini/config is rejected rather than followed.
        let escaped_home = scratch.path().join("escaped-home");
        let escaped_target = scratch.path().join("outside-dir");
        fs::create_dir_all(escaped_home.join(".gemini")).unwrap();
        fs::create_dir_all(&escaped_target).unwrap();
        std::os::unix::fs::symlink(&escaped_target, escaped_home.join(".gemini/config")).unwrap();
        assert!(super::install_helper_hook(&escaped_home).is_err());
        assert!(!escaped_target.join("hooks.json").exists());

        // Symlinked ~/.gemini is rejected rather than followed.
        let symlink_gemini_home = scratch.path().join("symlink-gemini-home");
        fs::create_dir_all(&symlink_gemini_home).unwrap();
        std::os::unix::fs::symlink(&escaped_target, symlink_gemini_home.join(".gemini")).unwrap();
        assert!(super::install_helper_hook(&symlink_gemini_home).is_err());

        // Dangling symlink at hooks.json is rejected rather than followed.
        let dangling_home = scratch.path().join("dangling-home");
        fs::create_dir_all(dangling_home.join(".gemini/config")).unwrap();
        std::os::unix::fs::symlink(
            scratch.path().join("does-not-exist.json"),
            dangling_home.join(".gemini/config/hooks.json"),
        )
        .unwrap();
        assert!(super::install_helper_hook(&dangling_home).is_err());

        // Oversized (>256 KiB), near-limit (serialized output >256 KiB), and non-object JSON files are rejected cleanly.
        let bad_home = scratch.path().join("bad-home");
        fs::create_dir_all(bad_home.join(".gemini/config")).unwrap();
        let bad_hooks = bad_home.join(".gemini/config/hooks.json");
        fs::write(&bad_hooks, "[]").unwrap();
        assert!(super::install_helper_hook(&bad_home).is_err());
        fs::write(&bad_hooks, " ".repeat(256 * 1024 + 1)).unwrap();
        assert!(super::install_helper_hook(&bad_home).is_err());
        let near_limit = format!(
            r#"{{"big":{{"Stop":[{{"type":"command","command":"{}"}}]}}}}"#,
            "a".repeat(super::HOOKS_MAX_BYTES - 128)
        );
        assert!(near_limit.len() <= super::HOOKS_MAX_BYTES);
        fs::write(&bad_hooks, &near_limit).unwrap();
        assert!(super::install_helper_hook(&bad_home).is_err());
        assert_eq!(fs::read_to_string(&bad_hooks).unwrap(), near_limit);

        // Lock acquisition times out cleanly when another handle holds the lock.
        let lock_path = bad_home.join(".gemini/config/.swarmhub-hooks.lock");
        let holder = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&lock_path)
            .unwrap();
        holder.lock().unwrap();
        let contender = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert!(super::lock_hooks_file(&contender, std::time::Duration::from_millis(60)).is_err());
        drop(holder);
        super::lock_hooks_file(&contender, std::time::Duration::from_millis(60)).unwrap();

        // Empty or relative HOME is rejected so hooks are never written relative to cwd.
        assert!(super::install_helper_hook(Path::new("")).is_err());
        assert!(super::install_helper_hook(Path::new("relative-home")).is_err());
    }

    #[test]
    fn helper_launches_allow_plain_dirs_for_session_and_stop_while_bots_still_require_marker() {
        let (tmp, db, _task, probe, file) = dispatch_fixture();
        let plain_dir = tmp.path().join("project-checkout");
        fs::create_dir_all(&plain_dir).unwrap();

        // A non-helper bot launch in an unmarked directory is rejected by both session and stop hooks.
        assert!(!super::workspace_allowed(db.file(), &probe.launch, &plain_dir).unwrap());
        let session = Session {
            conversation_id: CONVERSATION.into(),
            workspace_paths: vec![plain_dir.clone()],
            cwd: None,
            prompt: Some("Audit".into()),
        };
        assert!(!session.belongs_to(db.file(), &probe.launch, &plain_dir));

        let model = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":6,"content":"Helper answer."});
        fs::write(&file, format!("{}{model}\n", input_line("Audit", 5, probe.at_ms))).unwrap();
        let stop_payload = json!({
            "workspacePaths": [&plain_dir],
            "conversationId": CONVERSATION,
            "transcriptPath": &file,
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();
        capture_stop(db.file(), &probe.launch, &plain_dir, tmp.path(), &stop_payload).unwrap();
        let count_before: i64 = db
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM journal WHERE kind='reply'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_before, 0, "regular bot without .swarmhub-workspace must not capture");

        // DB errors propagate rather than silently misclassifying a helper or dropping its reply.
        let missing_db = tmp.path().join("missing.sqlite3");
        assert!(super::is_helper_launch(&missing_db, &probe.launch).is_err());
        assert!(capture_stop(&missing_db, &probe.launch, &plain_dir, tmp.path(), &stop_payload).is_err());

        // Registering the launch in `helpers` enables plain dirs (default cwd, --here, --worktree).
        let (_, parent_key) = db
            .start_launch("core", "parent-bot", "Parent", None, "{}", "")
            .unwrap()
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
                 SELECT id,?2,'easy-1','easy','swarmhub-antigravity','claude-sonnet-5-5-medium'
                 FROM journal WHERE launch_key=?1",
                params![&probe.launch, &parent_key],
            )
            .unwrap();
        assert!(super::workspace_allowed(db.file(), &probe.launch, &plain_dir).unwrap());
        assert!(session.belongs_to(db.file(), &probe.launch, &plain_dir));

        capture_stop(db.file(), &probe.launch, &plain_dir, tmp.path(), &stop_payload).unwrap();
        let saved: String = db
            .db()
            .unwrap()
            .query_row("SELECT text FROM journal WHERE kind='reply'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(saved, "Helper answer.");
        assert!(!plain_dir.join(".agents").exists(), "helper must not pollute working dir");
        assert!(!plain_dir.join(".swarmhub-workspace").exists());
    }

    /// #todo-7026: the words for a command that its terminal line does not have.
    #[test]
    fn a_transcript_names_its_commands_newest_first() {
        let steps = [
            json!({"type":"PLANNER_RESPONSE","step_index":1,"tool_calls":[
                {"name":"run_command","args":{"CommandLine":"\"cd app \\u0026\\u0026 make\"","WaitMsBeforeAsync":"500","toolSummary":"\"Build the app\""}},
                {"name":"read_file","args":{"Path":"\"notes.md\"","toolSummary":"\"Read notes\""}},
                {"name":"run_command","args":{"CommandLine":"cargo test"}}]}),
            json!({"type":"GENERIC","step_index":2,"content":"Tool is running as a background task with task id: c/task-2"}),
            json!({"type":"PLANNER_RESPONSE","step_index":3,"tool_calls":[
                {"name":"run_command","args":{"CommandLine":"\"make\"","toolSummary":"\"Build again\""}}]}),
        ];
        let log = Transcript { bytes: steps.iter().map(|step| format!("{step}\n")).collect::<String>().into_bytes(), partial: false };
        let told: Vec<_> = transcript_commands(&log).into_iter().map(|call| (call.command, call.summary)).collect();
        let row = |command: &str, summary: Option<&str>| (command.to_owned(), summary.map(str::to_owned));
        assert_eq!(told, [row("make", Some("Build again")), row("cargo test", None), row("cd app && make", Some("Build the app"))]);
    }

    #[test]
    fn has_active_background_tasks_tracks_background_commands_and_completions() {
        let make_log = |lines: &[Value]| Transcript {
            bytes: lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes(),
            partial: false,
        };

        let user0 = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"Run tests"});
        let sync_cmd = json!({"step_index":2,"type":"GENERIC","source":"MODEL","status":"DONE","content":"Command exited with code 0."});
        let bg1 = json!({
            "step_index": 4,
            "type": "GENERIC",
            "source": "MODEL",
            "status": "RUNNING",
            "content": "Created At: 2026-12-07T08:07:12+01:00\nTool is running as a background task with task id: conv-1/task-4\nTask Description: cargo test"
        });
        let still_running = json!({
            "step_index": 5,
            "type": "SYSTEM_MESSAGE",
            "source": "SYSTEM",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>\n[Message] sender=conv-1/task-4 content=Background command is still running after 120s: cargo test\n</SYSTEM_MESSAGE>"
        });
        let status_running = json!({
            "step_index": 6,
            "type": "GENERIC",
            "source": "MODEL",
            "status": "DONE",
            "content": "Task: conv-1/task-4\nStatus: RUNNING\nLog: /tmp/task-4.log"
        });
        let interim = json!({"step_index":7,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","content":"Waiting for build..."});
        let done1 = json!({
            "step_index": 8,
            "type": "SYSTEM_MESSAGE",
            "source": "SYSTEM",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>\n[Message] sender=conv-1/task-4 content=Task id \"conv-1/task-4\" finished with result:\nok\n</SYSTEM_MESSAGE>"
        });
        let final_reply = json!({"step_index":9,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","content":"All tests passed."});

        // Synchronous command only -> no active background tasks.
        assert!(!has_active_background_tasks(&make_log(&[user0.clone(), sync_cmd.clone()]), 9));

        // Background task running + "still running" alert + manage_task RUNNING -> active at step 7.
        let full = make_log(&[
            user0.clone(),
            sync_cmd.clone(),
            bg1.clone(),
            still_running.clone(),
            status_running.clone(),
            interim.clone(),
            done1.clone(),
            final_reply.clone(),
        ]);
        assert!(has_active_background_tasks(&full, 7));
        // After completion notification at step 8 -> inactive at step 9.
        assert!(!has_active_background_tasks(&full, 9));

        // Multiple concurrent background tasks stay active until every task finishes.
        let bg2 = json!({
            "step_index": 10,
            "type": "GENERIC",
            "source": "MODEL",
            "status": "RUNNING",
            "content": "Tool is running as a background task with task id: conv-1/task-10"
        });
        let bg3 = json!({
            "step_index": 11,
            "type": "GENERIC",
            "source": "MODEL",
            "status": "RUNNING",
            "content": "Tool is running as a background task with task id: conv-1/task-11"
        });
        let done2_via_manage = json!({
            "step_index": 12,
            "type": "GENERIC",
            "source": "MODEL",
            "status": "DONE",
            "content": "Task: conv-1/task-10\nStatus: DONE\n"
        });
        let done3 = json!({
            "step_index": 13,
            "type": "SYSTEM_MESSAGE",
            "source": "SYSTEM",
            "status": "DONE",
            "content": "[Message] sender=conv-1/task-11 content=Task id \"conv-1/task-11\" finished with result: ok"
        });
        let multi = make_log(&[user0.clone(), bg2, bg3, done2_via_manage, done3]);
        assert!(has_active_background_tasks(&multi, 12));
        assert!(!has_active_background_tasks(&multi, 13));

        // Non-DONE RUN_COMMAND step without a task id is detected until a DONE step for the same index.
        let run_running = json!({"step_index":20,"type":"RUN_COMMAND","source":"MODEL","status":"RUNNING","content":"cargo build"});
        let run_done = json!({"step_index":20,"type":"RUN_COMMAND","source":"MODEL","status":"DONE","content":"ok"});
        let unnamed = make_log(&[user0.clone(), run_running.clone()]);
        assert!(has_active_background_tasks(&unnamed, 25));
        let unnamed_finished = make_log(&[user0.clone(), run_running, run_done]);
        assert!(!has_active_background_tasks(&unnamed_finished, 25));

        // A new USER_INPUT resets unresolved background tasks from an earlier turn.
        let user_next = json!({"step_index":30,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"Next task"});
        let next_turn = make_log(&[user0.clone(), bg1, user_next, sync_cmd]);
        assert!(!has_active_background_tasks(&next_turn, 35));

        // Arbitrary/unknown statuses like WAITING on RUN_COMMAND/GENERIC do NOT mark active.
        let waiting_cmd = json!({"step_index":40,"type":"RUN_COMMAND","source":"MODEL","status":"WAITING","content":"cargo test"});
        let unknown_cmd = json!({"step_index":41,"type":"RUN_COMMAND","source":"MODEL","status":"SKIPPED","content":"cargo test"});
        let waiting_log = make_log(&[user0.clone(), waiting_cmd, unknown_cmd]);
        assert!(!has_active_background_tasks(&waiting_log, 45));

        // Assistant prose mentioning background task markers does NOT mark active.
        let prose_step = json!({
            "step_index": 50,
            "type": "PLANNER_RESPONSE",
            "source": "MODEL",
            "status": "DONE",
            "content": "The log said: Tool is running as a background task with task id: conv-1/task-50"
        });
        let prose_log = make_log(&[user0.clone(), prose_step]);
        assert!(!has_active_background_tasks(&prose_log, 55));

        // Out-of-order manage_task RUNNING after completion does NOT re-activate a completed task ID.
        let completed_first = json!({
            "step_index": 60,
            "type": "SYSTEM_MESSAGE",
            "source": "SYSTEM",
            "status": "DONE",
            "content": "[Message] sender=conv-1/task-60 content=Task id \"conv-1/task-60\" finished with result: ok"
        });
        let stale_running = json!({
            "step_index": 61,
            "type": "GENERIC",
            "source": "MODEL",
            "status": "DONE",
            "content": "Task: conv-1/task-60\nStatus: RUNNING\n"
        });
        let ooo_log = make_log(&[user0.clone(), completed_first, stale_running]);
        assert!(!has_active_background_tasks(&ooo_log, 65));

        // Non-monotonic step_index (> end followed by <= end) still processes the <= end step.
        let future_step = json!({"step_index": 99, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE", "content": "later"});
        let active_before_end = json!({
            "step_index": 70,
            "type": "GENERIC",
            "source": "MODEL",
            "status": "RUNNING",
            "content": "Tool is running as a background task with task id: conv-1/task-70"
        });
        let non_mono = make_log(&[user0, future_step, active_before_end]);
        assert!(has_active_background_tasks(&non_mono, 75));
    }

    #[test]
    fn capture_stop_skips_helper_reply_while_background_tasks_are_active_but_updates_usage_and_publishes_after_completion() {
        let (tmp, db, _task, probe, file) = dispatch_fixture();
        let workspace = tmp.path().join("project");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();

        // Register `probe.launch` as a helper.
        let (_, parent_key) = db
            .start_launch("core", "parent-bot", "Parent", None, "{}", "")
            .unwrap()
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
                 SELECT id,?2,'build-1','medium','swarmhub-antigravity','gemini-4-neon-medium'
                 FROM journal WHERE launch_key=?1",
                params![&probe.launch, &parent_key],
            )
            .unwrap();

        // Also create a regular non-helper bot launch to verify non-helpers still publish replies.
        let (_, bot_key) = db
            .start_launch("core", "regular-bot", "Ask", None, "{}", "")
            .unwrap()
            .unwrap();

        let interim_transcript = [
            input_line("Run cargo test", 5, probe.at_ms).trim_end().to_owned(),
            json!({
                "step_index": 6,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "content": format!("Tool is running as a background task with task id: {CONVERSATION}/task-6")
            })
            .to_string(),
            json!({
                "step_index": 7,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "content": "Waiting for cargo test to finish...",
                "input_tokens": 100,
                "cache_read_tokens": 50,
                "output_tokens": 20,
                "model": "gemini-4-neon-medium"
            })
            .to_string(),
        ]
        .join("\n")
            + "\n";
        fs::write(&file, &interim_transcript).unwrap();

        let stop_payload = json!({
            "workspacePaths": [&workspace],
            "conversationId": CONVERSATION,
            "transcriptPath": &file,
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();

        // Helper Stop while background task is running: no reply saved, session usage updated.
        capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &stop_payload).unwrap();
        {
            let conn = db.db().unwrap();
            let reply_count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'",
                    [&probe.launch],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(reply_count, 0, "interim waiting turn must not be saved as a helper reply");
            let usage_json: String = conn
                .query_row(
                    "SELECT session_usage FROM journal WHERE launch_key=?1",
                    [&probe.launch],
                    |r| r.get(0),
                )
                .unwrap();
            let usage: SessionUsage = serde_json::from_str(&usage_json).unwrap();
            assert_eq!(usage.total_tokens, 170);
        }

        // Regular (non-helper) bot with the same transcript still publishes its reply.
        capture_stop(db.file(), &bot_key, &workspace, tmp.path(), &stop_payload).unwrap();
        {
            let conn = db.db().unwrap();
            let bot_reply: String = conn
                .query_row(
                    "SELECT text FROM journal WHERE reply_for=?1 AND kind='reply'",
                    [&bot_key],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(bot_reply, "Waiting for cargo test to finish...");
        }

        // Once the background task completes and the helper writes its final answer, capture_stop publishes it.
        let completed_transcript = format!(
            "{interim_transcript}{}\n{}\n",
            json!({
                "step_index": 8,
                "type": "SYSTEM_MESSAGE",
                "source": "SYSTEM",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] sender={CONVERSATION}/task-6 content=Task id \"{CONVERSATION}/task-6\" finished with result:\ntest result: ok.\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 9,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "content": "All tests passed.",
                "input_tokens": 120,
                "cache_read_tokens": 80,
                "output_tokens": 30,
                "model": "gemini-4-neon-medium"
            })
        );
        fs::write(&file, completed_transcript).unwrap();
        capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &stop_payload).unwrap();
        let conn = db.db().unwrap();
        let helper_reply: String = conn
            .query_row(
                "SELECT text FROM journal WHERE reply_for=?1 AND kind='reply'",
                [&probe.launch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(helper_reply, "All tests passed.");
    }

    #[test]
    fn has_running_tasks_footer_detects_live_task_counts_in_footer_only() {
        for active in [
            "auto · Gemini 4 Neon · medium · 1 task(s) · /tasks",
            "2 task(s) · /tasks",
            "1 task(s) for shortcuts",
            "⏵ 1 task(s) · esc to interrupt\n>",
            "Done waiting\nrunning · 12 task(s)\n>",
            "1 task · /tasks",
            "2 tasks · /tasks",
            "1 background task | esc to cancel",
            "auto • Gemini 4 Neon • 1 running task",
        ] {
            assert!(has_running_tasks_footer(active), "expected active footer for {active:?}");
        }
        for inactive in [
            "",
            "3 task(s)",
            "We have 3 task(s) remaining in the backlog.",
            "status (3 task(s))\n>",
            "0 task(s) · /tasks",
            "no task(s) · /tasks",
            "1 artifact · /artifact to review\n>",
            "1 task(s)foo · /tasks",
            "foo1 task(s) · /tasks",
            "auto · 1 task(s) · /tasks\nline1\nline2\nline3\nline4\nline5\nline6\n>",
            "• Completed 2 tasks.",
            "| Status | 3 tasks |",
            "| Status | 2 running tasks |",
            "• Finished 2 background tasks.",
            "Summary · 2 tasks completed",
        ] {
            assert!(!has_running_tasks_footer(inactive), "expected no active footer for {inactive:?}");
        }
    }

    #[test]
    fn idle_with_background_tasks_distinguishes_hanging_bg_command_from_active_turns_and_normal_idle() {
        // 1. Bare `>` prompt + hanging background command banner + running-tasks footer => TRUE
        let hanging_bare = "\
I started the dev server in the background.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(idle_with_background_tasks(hanging_bare));

        // 2. Placeholder prompt + hanging background command => TRUE
        let hanging_placeholder = "\
Thought for 4s\n\
\n\
Started the background build.\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] cargo build --release ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(idle_with_background_tasks(hanging_placeholder));

        // 3. Banner appearing above the composer box instead of below => TRUE
        let banner_above = "\
Started the watcher.\n\
● [18:29:09] npm run watch ... running\n\
────────────────────────────────────────────────────────────────────────────────\n\
❯\n\
────────────────────────────────────────────────────────────────────────────────\n\
  esc to cancel · 2 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(idle_with_background_tasks(banner_above));

        // 4. Normal idle (no running tasks footer) => FALSE
        let normal_idle = "\
Completed the previous turn.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(normal_idle));

        // 5. Genuinely working: active braille spinner above composer => FALSE
        let active_spinner = "\
⠋ Thinking...\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(active_spinner));

        // 6. Genuinely working: `Thought for` right above composer with no response yet => FALSE
        let active_thought = "\
Thought for 6s\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(active_thought));

        // 7. Genuinely working: active tool call with box output right above composer => FALSE
        let active_tool = "\
● Running cargo test\n\
  │ Compiling herdr-workspace\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(active_tool));

        // 8. Genuinely working: bare `Running command...` right above composer => FALSE
        let active_running = "\
Running command...\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(active_running));

        // 9. Unsubmitted user text in composer (not idle!) => FALSE
        let typed_in_composer = "\
I started the dev server in the background.\n\
────────────────────────────────────────────────────────────────────────────────\n\
> check the server logs\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(typed_in_composer));

        // 10. Queued steer banner above bare composer with running tasks footer => FALSE
        let queued_steer_with_bg = "\
▸ Check the server logs (alt+m to send immediately)\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  Press up to edit queued messages   auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n";
        assert!(!idle_with_background_tasks(queued_steer_with_bg));

        // 11. Active multi-step checklist (> 6 lines) with spinner + 1 task(s) footer => FALSE
        let active_checklist = "\
⢿  3/8 steps · Working\n\
  ⎿  ✓ Step 1\n\
     ✓ Step 2\n\
     ● Step 3\n\
     ○ Step 4\n\
     ○ Step 5\n\
     ○ Step 6\n\
     ○ Step 7\n\
     ○ Step 8\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [18:29:09] npm run dev ... running\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(active_checklist));

        // 12. Exact t5xc screen shape: Escape landed on an idle Antigravity composer,
        // displaying `press esc again to rewind` between the background task banner and
        // `? for shortcuts ... 1 task(s) · /tasks` => TRUE (case-insensitive).
        for hint in ["press esc again to rewind", "Press Esc again to rewind"] {
            let t5xc_rewind = format!(
                "\
Done — posted the summary.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [06:01:12] npm run dev ... running\n\
  {hint}\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n"
            );
            assert!(
                idle_with_background_tasks(&t5xc_rewind),
                "expected idle_with_background_tasks=true with footer hint {hint:?}"
            );
        }

        // 13. Active spinner above composer + `press esc again to rewind` => STILL FALSE.
        let active_with_rewind = "\
⠋ Thinking...\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [06:01:12] npm run dev ... running\n\
  press esc again to rewind\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n";
        assert!(!idle_with_background_tasks(active_with_rewind));

        // 14. Completed turn with historical `● Running ...` + `▸ Thought for 5s` within 16 lines,
        // plus `Tip:` footer and `Type a message...` placeholder (agy 1.5.32) => TRUE.
        let completed_with_thought_and_tip = "\
● Running ssh mini-m4 cargo test\n\
  └ Tool is running as a background task with task id: conv/task-170\n\
▸ Thought for 5s\n\
Done — started the background check.\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Type a message...\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [17:44:02] ssh mini-m4 cargo test ... running\n\
  Tip: Use /tasks to view running background tasks\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n";
        assert!(idle_with_background_tasks(completed_with_thought_and_tip));

        // 15. Unrecognized extra footer line (e.g. wrapped context bar or truncated bg banner)
        // below bordered composer with running-tasks footer => TRUE via bordered fallback.
        let wrapped_footer_and_truncated_banner = "\
All set — monitoring in the background.\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands…\n\
────────────────────────────────────────────────────────────────────────────────\n\
● [17:44:02] ssh mini-m4 very-long-command-that-got-truncated…\n\
  ~/workspace (main) 34% ctx\n\
  ? for shortcuts · 1 task · /tasks\n";
        assert!(idle_with_background_tasks(wrapped_footer_and_truncated_banner));

        // 16. Active tool call using `⎿` continuation directly above composer => STILL FALSE.
        let active_tool_elbow = "\
● Running cargo test\n\
  ⎿ Compiling herdr-workspace\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(active_tool_elbow));

        // 17. Interactive approval menu below bordered composer => STILL FALSE.
        let approval_below = "\
Run command?\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  1. Allow once\n\
  2. Deny\n\
  ? for shortcuts · 1 task(s) · /tasks\n";
        assert!(!idle_with_background_tasks(approval_below));

        // 18. Active foreground tool call (`● Running ...` / `⏳ ...`) with indented continuation
        // output lines (no box prefix) above the composer => STILL FALSE.
        let active_tool_indented = concat!(
            "● Running cargo test --locked\n",
            "  Compiling herdr-workspace v0.2.119\n",
            "    running 142 tests\n",
            "────────────────────────────────────────────────────────────────────────────────\n",
            ">\n",
            "────────────────────────────────────────────────────────────────────────────────\n",
            "  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n",
        );
        assert!(!idle_with_background_tasks(active_tool_indented));

        let active_hourglass_indented = concat!(
            "⏳ Waiting for remote build on mini-m4\n",
            "  Uploading archive (42%)\n",
            "  Compiling crates...\n",
            "────────────────────────────────────────────────────────────────────────────────\n",
            ">\n",
            "────────────────────────────────────────────────────────────────────────────────\n",
            "  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n",
        );
        assert!(!idle_with_background_tasks(active_hourglass_indented));

        // 19. Active long `● Running ...` command hard-wrapped at column 0 => STILL FALSE.
        let active_tool_hard_wrapped = concat!(
            "● Running ssh mini-m4 \"cargo test --manifest-path HerdrWorkspace/Cargo.toml --lib\n",
            "browser_box\"\n",
            "────────────────────────────────────────────────────────────────────────────────\n",
            ">\n",
            "────────────────────────────────────────────────────────────────────────────────\n",
            "  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n",
        );
        assert!(!idle_with_background_tasks(active_tool_hard_wrapped));

        // 20. Completed turn with historical `● Running ...` + unindented reply + indented bullets => TRUE.
        let completed_with_indented_reply_tail = concat!(
            "● Running cargo test --locked\n",
            "  └ Completed (0 failed)\n",
            "Summary of results:\n",
            "  - browser_box: 12 passed\n",
            "  - todos: 18 passed\n",
            "────────────────────────────────────────────────────────────────────────────────\n",
            ">\n",
            "────────────────────────────────────────────────────────────────────────────────\n",
            "  ? for shortcuts                                 auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n",
        );
        assert!(idle_with_background_tasks(completed_with_indented_reply_tail));

        // 21. Running-tasks text appearing ONLY above the composer (in assistant prose) => FALSE.
        let tasks_only_above_composer = "\
Footer showed: auto · 1 task(s) · /tasks\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(!idle_with_background_tasks(tasks_only_above_composer));
    }

    #[test]
    fn idle_composer_after_reply_unblocks_idle_composer_without_interrupting_active_turns() {
        let normal_idle = "\
Done.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(idle_composer_after_reply(normal_idle));

        let active_cancel_no_bg = "\
Done.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  esc to cancel                                   auto · Gemini 4 Neon · high\n";
        assert!(!idle_composer_after_reply(active_cancel_no_bg));

        // Running-tasks mention ABOVE the composer must NOT excuse `esc to cancel` in the footer!
        let cancel_footer_with_tasks_prose_above = "\
Previously saw 1 task(s) · /tasks in the output.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  esc to cancel                                   auto · Gemini 4 Neon · high\n";
        assert!(!idle_composer_after_reply(cancel_footer_with_tasks_prose_above));

        let cancel_footer_with_bg_in_footer = "\
Done.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  esc to cancel · 1 task(s) · /tasks              auto · Gemini 4 Neon · high\n";
        assert!(idle_composer_after_reply(cancel_footer_with_bg_in_footer));

        let active_spinner = "\
⠋ Thinking...\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(!idle_composer_after_reply(active_spinner));

        // Bare `>` without any CLI footer/border must fail closed.
        assert!(!idle_composer_after_reply("Done.\n>\n"));

        // Exact JetClerk live screen: completed turn with indented reply after `▸ Thought for ...`,
        // idle `>` prompt, `? for shortcuts` footer, and an orphaned background `/tasks` banner.
        let jetclerk_idle_bg = "\
▸ Thought for 3s\n\
  - Checked deploy status on mini-m1\n\
  - All services healthy\n\
────────────────────────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────────────────────────\n\
  ● [03:37:37] echo \"=== CHECK SB / OTHER PATHS FOR IMPECCABLE ===\" find /Users/example... running\n\
────────────────────────────────────────────────────────────────────────────────────────────────────\n\
? for shortcuts                                     auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n";
        assert!(idle_composer_after_reply(jetclerk_idle_bg));

        // Same footer with a live spinner above the composer MUST still fail closed.
        let jetclerk_still_spinning = "\
⠋ Thinking...\n\
────────────────────────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────────────────────────\n\
  ● [03:37:37] echo \"=== CHECK SB / OTHER PATHS FOR IMPECCABLE ===\" find /Users/example... running\n\
────────────────────────────────────────────────────────────────────────────────────────────────────\n\
? for shortcuts                                     auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n";
        assert!(!idle_composer_after_reply(jetclerk_still_spinning));

        // Inline cancel/interrupt hint right above the composer must also fail closed even with `? for shortcuts`.
        let inline_cancel_above = "\
  esc to interrupt · waiting for tool output\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(!idle_composer_after_reply(inline_cancel_above));
    }

    #[test]
    fn feedback_survey_banner_detects_bottom_overlay_and_fails_closed() {
        // 1. Realistic 2-line bottom survey overlay after a completed reply => TRUE.
        let two_line_banner = "\
All checks passed and the PR is ready.\n\
────────────────────────────────────────────────────────────────────────────────\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(has_feedback_survey_banner(two_line_banner));

        // 2. Single-line bottom survey overlay => TRUE.
        let one_line_banner = "\
Done.\n\
────────────────────────────────────────────────────────────────────────────────\n\
How's the CLI experience so far? Help us improve: [1] Good [2] Fine [3] Bad [0] Skip\n\
────────────────────────────────────────────────────────────────────────────────\n";
        assert!(has_feedback_survey_banner(one_line_banner));

        // 3. Box-bordered bottom survey overlay => TRUE.
        let boxed_banner = "\
Done.\n\
╭──────────────────────────────────────────────────────────────╮\n\
│ How's the CLI experience so far? Help us improve:            │\n\
│ [1] Good   [2] Fine   [3] Bad   [0] Skip                     │\n\
╰──────────────────────────────────────────────────────────────╯\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(has_feedback_survey_banner(boxed_banner));

        // 4. Historical completed tool call earlier in the turn followed by reply prose => TRUE.
        let completed_turn_with_tool = "\
● Running cargo test --locked\n\
  └ Completed (0 failed)\n\
Everything is green.\n\
────────────────────────────────────────────────────────────────────────────────\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(has_feedback_survey_banner(completed_turn_with_tool));

        // 5. Survey text echoed in scrollback above the normal `>` composer => FALSE.
        let echoed_above_composer = "\
The bot saw the banner:\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(!has_feedback_survey_banner(echoed_above_composer));

        // 6. Survey text echoed in scrollback followed by reply prose => FALSE.
        let echoed_followed_by_prose = "\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n\
That prompt wedged the session until key 0 was sent.\n";
        assert!(!has_feedback_survey_banner(echoed_followed_by_prose));

        // 7. Active braille spinner above the survey banner => FALSE.
        let active_spinner_above = "\
⠋ Thinking...\n\
────────────────────────────────────────────────────────────────────────────────\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n\
────────────────────────────────────────────────────────────────────────────────\n";
        assert!(!has_feedback_survey_banner(active_spinner_above));

        // 8. Active tool call directly above the survey banner => FALSE.
        let active_tool_above = "\
● Running cargo test\n\
────────────────────────────────────────────────────────────────────────────────\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n\
────────────────────────────────────────────────────────────────────────────────\n";
        assert!(!has_feedback_survey_banner(active_tool_above));

        // 9. Active `esc to cancel` footer below the survey banner => FALSE.
        let active_cancel_footer = "\
Done.\n\
────────────────────────────────────────────────────────────────────────────────\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n\
────────────────────────────────────────────────────────────────────────────────\n\
  esc to cancel                                   auto · Gemini 4 Neon · high\n";
        assert!(!has_feedback_survey_banner(active_cancel_footer));

        // 10. Queued mid-turn steer present => FALSE.
        let queued_steer = "\
▸ Follow up (alt+m to send immediately)\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n";
        assert!(!has_feedback_survey_banner(queued_steer));

        // 11. Normal idle screen without survey => FALSE.
        let normal_idle = "\
Done.\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";
        assert!(!has_feedback_survey_banner(normal_idle));

        // 12. Missing `[0] Skip` option => FALSE.
        let missing_skip = "\
Done.\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad\n";
        assert!(!has_feedback_survey_banner(missing_skip));
    }

    #[test]
    fn startup_notice_is_seen_above_an_idle_composer_only() {
        const RULE: &str = "────────────────────────────────────────────────────────────────────────────────";
        let screen = |notice: &str, input: &str, footer: &str| {
            format!("{notice}\n{RULE}\n{input}\n{RULE}\n  {footer}      auto · Gemini Neon · high\n")
        };
        let helium = "┃ Introducing Gemini Helium\n┃ The next evolution of Gemini models for efficient, fast tasks.\n┃ esc to dismiss";
        let auto = "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
        let idle = "? for shortcuts";

        // Antigravity CLI 1.6.5, with and without the borders of the message box.
        assert!(has_startup_notice(&screen(helium, auto, idle)));
        assert!(has_startup_notice(
            "Introducing Gemini Helium\nThe next evolution of Gemini models for efficient, fast tasks.\nesc to dismiss\n\n> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n"
        ));
        // Any other announcement.
        assert!(has_startup_notice(&screen("┃ Auto is now the default agent mode\n┃ esc to dismiss", ">", idle)));
        assert!(has_startup_notice(&screen("│ Something new │\n│ Press Esc to close │", ">", idle)));

        // A running turn, by its footer or by its spinner, also with background tasks.
        assert!(!has_startup_notice(&screen(helium, auto, "esc to cancel")));
        assert!(!has_startup_notice(&screen(helium, auto, "esc to cancel · 1 task(s) · /tasks")));
        assert!(!has_startup_notice(&screen(helium, auto, "esc to interrupt")));
        assert!(!has_startup_notice(&screen(&format!("{helium}\n⠋ Thinking..."), ">", idle)));
        // Typed text, no notice, prose about the key, and a notice without a message box.
        assert!(!has_startup_notice(&screen(helium, "> my draft", idle)));
        assert!(!has_startup_notice(&screen("Ready.", auto, idle)));
        assert!(!has_startup_notice(&screen("The dialog says esc to dismiss.", auto, idle)));
        assert!(!has_startup_notice(helium));
    }

    #[test]
    fn untouched_welcome_is_told_from_a_session_that_ran_a_turn() {
        const RULE: &str = "────────────────────────────────────────────────────────────────────────────────────────────────────";
        const BESIDE: &str = "      ▄▀▀▄        Antigravity CLI 1.6.5\n     ▀▀▀▀▀▀       person@example.com (Google AI Ultra)\n    ▀▀▀▀▀▀▀▀      Gemini Neon (High)\n   ▄▀▀    ▀▀▄     ~/.local/state/swarmhub-herdr/reviews/review-1\n  ▄▀▀      ▀▀▄\n";
        const BELOW: &str = "      ▄▀▀▄\n     ▀▀▀▀▀▀\n    ▀▀▀▀▀▀▀▀\n   ▄▀▀    ▀▀▄\n  ▄▀▀      ▀▀▄\n  Antigravity CLI 1.6.0\n  person@example.com (Google AI Ultra)\n  Gemini 4 Neon (High)\n  ~/a/long/folder\n";
        const NOTICE: &str = "\n\n ┃ Introducing Gemini Helium\n ┃ The next evolution of Gemini models for efficient, fast tasks.\n ┃ esc to dismiss\n";
        let screen = |above: &str, input: &str, footer: &str| {
            format!("{above}{RULE}\n{input}\n{RULE}\n{footer}      auto · Gemini Neon · high\n")
        };
        let auto = "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
        let idle = "? for shortcuts";

        for header in [BESIDE, BELOW] {
            let noticed = screen(&format!("{header}{NOTICE}"), auto, idle);
            assert!(untouched_welcome(&noticed), "{noticed}");
            assert!(has_startup_notice(&noticed), "{noticed}");
            assert!(untouched_welcome(&screen(&format!("{header}{NOTICE}{NOTICE}"), auto, idle)));
            assert!(untouched_welcome(&screen(&format!("{header}\n"), ">", idle)));

            // A turn ran, with and without the notice still above it.
            for turn in ["\n> hello\n\n  Hi there.\n", "\n  Hi there.\n", "\n│ hello │\n\n  Hi there.\n", "\n│ hello │\n"] {
                assert!(!untouched_welcome(&screen(&format!("{header}{turn}"), auto, idle)), "{turn}");
                assert!(!untouched_welcome(&screen(&format!("{header}{NOTICE}{turn}"), auto, idle)), "{turn}");
            }
            // A turn runs, a draft is in the box, or there is no box yet.
            assert!(!untouched_welcome(&screen(header, auto, "esc to cancel")));
            assert!(!untouched_welcome(&screen(&format!("{header}\n│ hello │\n\n{NOTICE}"), auto, idle)));
            assert!(!untouched_welcome(&screen(&format!("{header}\n┃ hello\n\n{NOTICE}"), auto, idle)));
            assert!(!untouched_welcome(&screen(&format!("{header}\n⠋ Thinking...\n"), ">", idle)));
            assert!(!untouched_welcome(&screen(header, "> my draft", idle)));
            assert!(!untouched_welcome(header));
        }
        // The header scrolled away.
        assert!(!untouched_welcome(&screen(NOTICE, auto, idle)));
        assert!(!untouched_welcome(""));
    }

    #[tokio::test]
    async fn recover_footer_dismisses_feedback_survey_banner_and_fails_closed() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("core.sock");
        let history = history::History::open_at(&tmp.path().join("db")).unwrap();

        let survey_screen = "\
Done.\n\
────────────────────────────────────────────────────────────────────────────────\n\
How's the CLI experience so far? Help us improve:\n\
  [1] Good   [2] Fine   [3] Bad   [0] Skip\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n";

        let state = Arc::new(Mutex::new("working".to_owned()));
        let screen = Arc::new(Mutex::new((survey_screen.to_owned(), true)));
        let sent_keys: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

        let listener = UnixListener::bind(&socket).unwrap();
        let state_srv = Arc::clone(&state);
        let screen_srv = Arc::clone(&screen);
        let keys_srv = Arc::clone(&sent_keys);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = Arc::clone(&state_srv);
                let screen = Arc::clone(&screen_srv);
                let sent_keys = Arc::clone(&keys_srv);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let cur_state = state.lock().unwrap().clone();
                        let agent_json = json!({
                            "address": "t1",
                            "created_ms": 42,
                            "pid": 1234,
                            "state": "live",
                            "template": "antigravity",
                            "turn": 7,
                            "status": {"state": cur_state, "app": "antigravity"},
                            "labels": {
                                "swarmhub.workspace": "agent",
                                "swarmhub.launch": "launch-survey-1"
                            }
                        });
                        let result = match method {
                            "hello" => json!({
                                "generation": 1,
                                "version": "test",
                                "core": {"id": "core"},
                                "methods": [
                                    "templates.list",
                                    "terminal.get",
                                    "terminal.list",
                                    "terminal.run",
                                    "terminal.read",
                                    "terminal.send",
                                    "terminal.interrupt",
                                    "terminal.kill",
                                    "terminal.keys"
                                ]
                            }),
                            "terminal.read" => {
                                let (text, complete) = screen.lock().unwrap().clone();
                                json!({"text": text, "complete": complete})
                            }
                            "terminal.get" => agent_json,
                            "terminal.keys" => {
                                sent_keys.lock().unwrap().push(req["params"].clone());
                                *state.lock().unwrap() = "idle".to_owned();
                                json!({"status": "idle", "turn": 7})
                            }
                            other => panic!("unexpected mock core method: {other}"),
                        };
                        let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                });
            }
        });

        let w = crate::Workspace {
            core: crate::core::Core(socket),
            worker_core: None,
            history,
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
        let agent: crate::core::Terminal = serde_json::from_value(json!({
            "address": "t1",
            "created_ms": 42,
            "pid": 1234,
            "state": "live",
            "template": "antigravity",
            "turn": 7,
            "status": {"state": "working", "app": "antigravity"},
            "labels": {
                "swarmhub.workspace": "agent",
                "swarmhub.launch": "launch-survey-1"
            }
        }))
        .unwrap();

        // 1. Active spinner above survey banner => fail closed, send no keys.
        *screen.lock().unwrap() = (
            format!("⠋ Thinking...\n{survey_screen}"),
            true,
        );
        assert!(recover_footer_if_free(&w, &agent).await.is_none());
        assert!(sent_keys.lock().unwrap().is_empty());

        // 2. Incomplete screen snapshot => fail closed, send no keys.
        *screen.lock().unwrap() = (survey_screen.to_owned(), false);
        assert!(recover_footer_if_free(&w, &agent).await.is_none());
        assert!(sent_keys.lock().unwrap().is_empty());

        // 3. Active streaming draft => fail closed, send no keys.
        *screen.lock().unwrap() = (survey_screen.to_owned(), true);
        w.drafts.apply_antigravity_draft(
            "launch-survey-1",
            "agy-turn-7".into(),
            "Streaming reply...".into(),
        );
        assert!(recover_footer_if_free(&w, &agent).await.is_none());
        assert!(sent_keys.lock().unwrap().is_empty());
        w.drafts.clear_antigravity_draft("launch-survey-1");

        // 4. Clean bottom survey banner => sends key "0" (Skip) and returns updated idle terminal.
        let recovered = recover_footer_if_free(&w, &agent)
            .await
            .expect("survey banner should be dismissed");
        assert_eq!(
            recovered.status.as_ref().map(|s| s.state.as_str()),
            Some("idle")
        );
        let keys = sent_keys.lock().unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["terminal"], "t1");
        assert_eq!(keys[0]["keys"], json!(["0"]));
    }

    #[test]
    fn stranded_steer_cleanup_requires_the_entire_composer() {
        let steer = "[From SwarmHub] Human waiting. Wrap up this turn now.";
        let screen = |input| format!("{steer}\n────────\n> {input}\n────────\n? for shortcuts");
        assert!(super::composer_contains_only(&screen(steer), steer));
        assert!(super::composer_contains_only(
            &screen("[From SwarmHub] Human wai\n  ting. Wrap up this turn now."),
            steer,
        ));
        let screen_with_esc_hint = |hint| {
            format!(
                "{steer}\n────────\n> {steer}\n────────\n  {hint}\n  ? for shortcuts"
            )
        };
        assert!(super::composer_contains_only(
            &screen_with_esc_hint("press esc again to rewind"),
            steer,
        ));
        assert!(super::composer_contains_only(
            &screen_with_esc_hint("Press Esc again to clear"),
            steer,
        ));
        assert!(!super::composer_contains_only(&screen(""), steer));
        assert!(!super::composer_contains_only(&screen(&format!("{steer} More work")), steer));
    }

    #[test]
    fn idle_artifacts_skips_composer_borders_and_shortcuts_footer() {
        assert!(idle_artifacts("1 artifact · /artifact to review\n>"));
        assert!(idle_artifacts("\
1 artifact · /artifact to review\n\
────────────────────────────────────────────────────────────────────────────────\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n"));
        assert!(idle_artifacts("\
2 artifacts · /artifact to review\n\
>\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n"));
        assert!(!idle_artifacts("\
1 artifact · /artifact to review\n\
> hello\n\
────────────────────────────────────────────────────────────────────────────────\n\
  ? for shortcuts                                 auto · Gemini 4 Neon · high\n"));
    }

    #[test]
    fn sync_live_steps_reads_latest_update_steps_and_resets_on_new_turn() {
        let (tmp, db, _task, probe, file) = dispatch_fixture();
        let drafts = crate::live_reply::Drafts::default();
        let turn1 = format!(
            "{}{}\n{}\n",
            input_line("Ship release", 5, probe.at_ms),
            json!({
                "step_index": 6,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [
                    {
                        "name": "update_steps",
                        "args": {
                            "steps": "[{\"status\":\"in_progress\",\"title\":\"Build\"},{\"status\":\"pending\",\"title\":\"Deploy\"}]"
                        }
                    }
                ]
            }),
            json!({
                "step_index": 8,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [
                    {
                        "name": "update_steps",
                        "args": {
                            "steps": "[{\"status\":\"done\",\"title\":\"Build\"},{\"status\":\"in_progress\",\"title\":\"Deploy\"}]"
                        }
                    }
                ]
            }),
        );
        fs::write(&file, turn1).unwrap();
        sync_live_steps_at(&db, &drafts, &probe.launch, tmp.path());
        let preview = drafts.preview(&probe.launch).unwrap();
        assert_eq!(
            preview.steps,
            vec![
                crate::todo_steps::TodoStep {
                    title: "Build".into(),
                    status: "done".into(),
                },
                crate::todo_steps::TodoStep {
                    title: "Deploy".into(),
                    status: "in_progress".into(),
                },
            ]
        );

        // A subsequent USER_INPUT without update_steps clears the previous turn's checklist.
        let mut turn2 = fs::read_to_string(&file).unwrap();
        turn2.push_str(&input_line("Next task", 12, probe.at_ms + 5000));
        fs::write(&file, turn2).unwrap();
        sync_live_steps_at(&db, &drafts, &probe.launch, tmp.path());
        assert!(drafts.preview(&probe.launch).unwrap().steps.is_empty());
    }

    fn proc_entry(pid: u32, ppid: u32, tty: Option<&str>, comm: &str) -> agent::process_guard::ProcessInfo {
        agent::process_guard::ProcessInfo {
            pid,
            ppid,
            tty: tty.map(str::to_owned),
            comm: comm.to_owned(),
            args: None,
        }
    }

    fn write_conversation_transcript(
        home: &Path,
        conv_id: &str,
        prompt: &str,
        reply: &str,
        at_ms: i64,
        step_base: i64,
    ) -> PathBuf {
        let dir = home
            .join(".gemini/antigravity-cli/brain")
            .join(conv_id)
            .join(LOGS);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("transcript.jsonl");
        let model = json!({
            "type": "PLANNER_RESPONSE",
            "source": "MODEL",
            "status": "DONE",
            "step_index": step_base + 1,
            "content": reply
        });
        fs::write(
            &file,
            format!("{}{model}\n", input_line(prompt, step_base, at_ms)),
        )
        .unwrap();
        file
    }

    pub(crate) fn publish_helper_stop(
        db: &Path,
        launch: &str,
        folder: &Path,
        home: &Path,
        reply: &str,
    ) {
        let file = write_conversation_transcript(
            home,
            CONVERSATION,
            "implement feature",
            reply,
            history::now(),
            5,
        );
        let payload = json!({
            "workspacePaths": [folder], "conversationId": CONVERSATION,
            "transcriptPath": file, "terminationReason": "NO_TOOL_CALL",
        })
        .to_string();
        capture_stop(db, launch, folder, home, &payload).unwrap();
    }

    fn simulate_session_and_stop(
        db: &Path,
        launch: &str,
        workspace: &Path,
        home: &Path,
        conv_id: &str,
        transcript: &Path,
        prompt: &str,
        ancestors: &[agent::process_guard::ProcessInfo],
        root_pid_env: Option<&str>,
    ) {
        let root_pid = root_pid_env.map(std::ffi::OsString::from);
        if hook_ancestry_allowed(db, launch, ancestors, root_pid.clone(), None) {
            let session_payload = json!({
                "conversationId": conv_id,
                "workspacePaths": [workspace],
                "prompt": prompt
            })
            .to_string();
            record_session_input(db, launch, workspace, home, &session_payload).unwrap();
        }
        if hook_ancestry_allowed(db, launch, ancestors, root_pid, None) {
            let stop_payload = json!({
                "conversationId": conv_id,
                "transcriptPath": transcript,
                "workspacePaths": [workspace],
                "terminationReason": "NO_TOOL_CALL"
            })
            .to_string();
            capture_stop(db, launch, workspace, home, &stop_payload).unwrap();
        }
    }

    #[test]
    fn process_guard_allows_root_agy_initial_and_new_conversation_and_blocks_child_agy() {
        let (tmp, db, _task, probe, _orig_file) = dispatch_fixture();
        let workspace = tmp.path().join("jarvis");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO antigravity_terminals(launch,tty)
                 SELECT id,'/dev/ttys013' FROM journal WHERE launch_key=?1",
                [&probe.launch],
            )
            .unwrap();

        let root_ancestors = vec![
            proc_entry(50001, 48298, Some("ttys013"), "/bin/sh"),
            proc_entry(48298, 98798, Some("ttys013"), "/Users/example/.local/bin/agy"),
            proc_entry(98798, 929, None, "herdr-core"),
        ];
        // 1. Direct hook from root agy (initial turn) -> ALLOWED.
        let root_file = write_conversation_transcript(
            tmp.path(),
            CONVERSATION,
            "Audit",
            "Jarvis initial answer",
            probe.at_ms,
            5,
        );
        simulate_session_and_stop(
            db.file(),
            &probe.launch,
            &workspace,
            tmp.path(),
            CONVERSATION,
            &root_file,
            "Audit",
            &root_ancestors,
            Some("48298"),
        );
        let conn = db.db().unwrap();
        let bound: String = conn
            .query_row(
                "SELECT s.conversation FROM antigravity_sessions s JOIN journal j ON j.id=s.launch WHERE j.launch_key=?1",
                [&probe.launch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bound, CONVERSATION);
        let replies: Vec<String> = conn
            .prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
            .unwrap()
            .query_map([&probe.launch], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(replies, vec!["Jarvis initial answer"]);

        // 2. Child `agy -p` spawned inside run_command -> BLOCKED (0 extra replies, session untouched).
        let child_conv = "021f76cd-0000-0000-0000-000000000001";
        let child_file = write_conversation_transcript(
            tmp.path(),
            child_conv,
            "Write prorate_refund in Python",
            "def prorate_refund(): pass",
            probe.at_ms + 1000,
            1,
        );
        let child_ancestors = vec![
            proc_entry(60002, 60001, Some("ttys020"), "/bin/sh"),
            proc_entry(60001, 60000, Some("ttys020"), "/Users/example/.local/bin/agy"),
            proc_entry(60000, 48298, Some("ttys020"), "zsh"),
            proc_entry(48298, 98798, Some("ttys013"), "/Users/example/.local/bin/agy"),
            proc_entry(98798, 929, None, "herdr-core"),
        ];
        simulate_session_and_stop(
            db.file(),
            &probe.launch,
            &workspace,
            tmp.path(),
            child_conv,
            &child_file,
            "Write prorate_refund in Python",
            &child_ancestors,
            Some("48298"),
        );

        // 3. Detached child `agy -p` with no TTY (`??`) even WITHOUT ROOT_PID env var -> BLOCKED.
        let detached_conv = "2c9ed2b6-0000-0000-0000-000000000002";
        let detached_file = write_conversation_transcript(
            tmp.path(),
            detached_conv,
            "SELECT o.merchant_id",
            "SELECT o.merchant_id FROM orders o;",
            probe.at_ms + 2000,
            1,
        );
        let detached_ancestors = vec![
            proc_entry(70002, 70001, None, "/bin/sh"),
            proc_entry(70001, 1, None, "/Users/example/.local/bin/agy"),
        ];
        simulate_session_and_stop(
            db.file(),
            &probe.launch,
            &workspace,
            tmp.path(),
            detached_conv,
            &detached_file,
            "SELECT o.merchant_id",
            &detached_ancestors,
            None,
        );

        // Confirm neither child polluted antigravity_sessions or journal.
        let bound_after: String = conn
            .query_row(
                "SELECT s.conversation FROM antigravity_sessions s JOIN journal j ON j.id=s.launch WHERE j.launch_key=?1",
                [&probe.launch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bound_after, CONVERSATION, "child agy must not overwrite antigravity_sessions");
        let replies_after: Vec<String> = conn
            .prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
            .unwrap()
            .query_map([&probe.launch], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(replies_after, vec!["Jarvis initial answer"]);

        // 4. Legitimate `/new` conversation in the SAME root `agy` process -> ALLOWED.
        let new_file = write_conversation_transcript(
            tmp.path(),
            OTHER,
            "Fresh topic after /new",
            "Jarvis answer in /new conversation",
            probe.at_ms + 3000,
            1,
        );
        simulate_session_and_stop(
            db.file(),
            &probe.launch,
            &workspace,
            tmp.path(),
            OTHER,
            &new_file,
            "Fresh topic after /new",
            &root_ancestors,
            Some("48298"),
        );
        let bound_new: String = conn
            .query_row(
                "SELECT s.conversation FROM antigravity_sessions s JOIN journal j ON j.id=s.launch WHERE j.launch_key=?1",
                [&probe.launch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bound_new, OTHER);
        let replies_new: Vec<String> = conn
            .prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
            .unwrap()
            .query_map([&probe.launch], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            replies_new,
            vec!["Jarvis initial answer", "Jarvis answer in /new conversation"]
        );
    }

    #[test]
    fn helper_root_agy_is_allowed_while_child_agy_spawned_by_helper_is_blocked() {
        let (tmp, db, _task, probe, _orig_file) = dispatch_fixture();
        let helper_dir = tmp.path().join("helper-worktree");
        fs::create_dir_all(&helper_dir).unwrap();
        let (_, parent_key) = db
            .start_launch("core", "jarvis", "Parent", None, "{}", "")
            .unwrap()
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
                 SELECT id,?2,'helper-1','medium','swarmhub-antigravity','gemini-4-neon-high'
                 FROM journal WHERE launch_key=?1",
                params![&probe.launch, &parent_key],
            )
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO antigravity_terminals(launch,tty)
                 SELECT id,'/dev/ttys023' FROM journal WHERE launch_key=?1",
                [&probe.launch],
            )
            .unwrap();

        let helper_file = write_conversation_transcript(
            tmp.path(),
            CONVERSATION,
            "Fix bug",
            "Helper final answer",
            probe.at_ms,
            5,
        );
        let helper_ancestors = vec![
            proc_entry(66001, 65945, Some("ttys023"), "/bin/sh"),
            proc_entry(65945, 98798, Some("ttys023"), "/Users/example/.local/bin/agy"),
            proc_entry(98798, 929, None, "herdr-core"),
        ];
        simulate_session_and_stop(
            db.file(),
            &probe.launch,
            &helper_dir,
            tmp.path(),
            CONVERSATION,
            &helper_file,
            "Fix bug",
            &helper_ancestors,
            Some("65945"),
        );

        let child_conv = "68856df2-0000-0000-0000-000000000003";
        let child_file = write_conversation_transcript(
            tmp.path(),
            child_conv,
            "Benchmark inside helper",
            "Leaked benchmark reply",
            probe.at_ms + 1000,
            1,
        );
        let child_of_helper = vec![
            proc_entry(67002, 67001, None, "/bin/sh"),
            proc_entry(67001, 67000, None, "/Users/example/.local/bin/agy"),
            proc_entry(67000, 65945, Some("ttys024"), "zsh"),
            proc_entry(65945, 98798, Some("ttys023"), "/Users/example/.local/bin/agy"),
            proc_entry(98798, 929, None, "herdr-core"),
        ];
        simulate_session_and_stop(
            db.file(),
            &probe.launch,
            &helper_dir,
            tmp.path(),
            child_conv,
            &child_file,
            "Benchmark inside helper",
            &child_of_helper,
            Some("65945"),
        );

        let conn = db.db().unwrap();
        let replies: Vec<String> = conn
            .prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
            .unwrap()
            .query_map([&probe.launch], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(replies, vec!["Helper final answer"]);
        let bound: String = conn
            .query_row(
                "SELECT s.conversation FROM antigravity_sessions s JOIN journal j ON j.id=s.launch WHERE j.launch_key=?1",
                [&probe.launch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bound, CONVERSATION);
    }

    #[test]
    fn stop_conversation_binding_blocks_foreign_conversation_but_allows_new_and_dispatched() {
        let (tmp, db, _task, probe, _orig_file) = dispatch_fixture();
        let workspace = tmp.path().join("bot-ws");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();

        // Bind Jarvis's launch to CONVERSATION via SessionStart/session hook.
        let initial_session = Session {
            conversation_id: CONVERSATION.into(),
            workspace_paths: vec![workspace.clone()],
            cwd: None,
            prompt: Some("Audit".into()),
        };
        bind_session(db.file(), &probe.launch, &initial_session, tmp.path()).unwrap();

        // 1. Foreign conversation Stop (not bound, no matching dispatch) -> BLOCKED by Layer 2.
        let foreign_conv = "4ff5e73a-0000-0000-0000-000000000004";
        let foreign_file = write_conversation_transcript(
            tmp.path(),
            foreign_conv,
            "Unrelated benchmark question",
            "def prorate_refund(amount): return amount",
            probe.at_ms + 500,
            1,
        );
        let foreign_payload = json!({
            "conversationId": foreign_conv,
            "transcriptPath": foreign_file,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();
        capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &foreign_payload).unwrap();
        let count_after_foreign: i64 = db
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'",
                [&probe.launch],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count_after_foreign, 0,
            "foreign conversation without binding or dispatch must not hijack bot chat"
        );

        // 2. Different conversation WITH a matching prompt_hash dispatch in the recent window
        // (e.g., `/new` where UserPromptSubmit missed due to busy DB) -> ALLOWED.
        let matched_new_conv = "18fa7ef9-0000-0000-0000-000000000005";
        let matched_new_file = write_conversation_transcript(
            tmp.path(),
            matched_new_conv,
            "Audit",
            "Dispatched answer after /new",
            probe.at_ms + 100,
            1,
        );
        let matched_payload = json!({
            "conversationId": matched_new_conv,
            "transcriptPath": matched_new_file,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();
        capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &matched_payload).unwrap();

        // 3. Legitimate `/new` updated via SessionStart (`bind_session`) -> ALLOWED even without dispatch.
        let new_session = Session {
            conversation_id: OTHER.into(),
            workspace_paths: vec![workspace.clone()],
            cwd: None,
            prompt: Some("Manual prompt after /new".into()),
        };
        bind_session(db.file(), &probe.launch, &new_session, tmp.path()).unwrap();
        let manual_file = write_conversation_transcript(
            tmp.path(),
            OTHER,
            "Manual prompt after /new",
            "Reply in newly bound conversation",
            probe.at_ms + 2000,
            1,
        );
        let manual_payload = json!({
            "conversationId": OTHER,
            "transcriptPath": manual_file,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();
        capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &manual_payload).unwrap();

        // 4. Delayed Stop from earlier conversation (CONVERSATION) that has a matching dispatch -> ALLOWED.
        let delayed_file = write_conversation_transcript(
            tmp.path(),
            CONVERSATION,
            "Audit",
            "Delayed answer from earlier conversation",
            probe.at_ms,
            5,
        );
        let delayed_payload = json!({
            "conversationId": CONVERSATION,
            "transcriptPath": delayed_file,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();
        capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &delayed_payload).unwrap();

        let replies: Vec<String> = db
            .db()
            .unwrap()
            .prepare("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY id")
            .unwrap()
            .query_map([&probe.launch], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            replies,
            vec![
                "Dispatched answer after /new",
                "Reply in newly bound conversation",
                "Delayed answer from earlier conversation",
            ]
        );
    }

    #[test]
    fn helper_budget_metrics_counts_calls_context_and_consecutive_polls_with_reset() {
        let tmp = tempfile::tempdir().unwrap();
        let conv = "11111111-1111-1111-1111-111111111111";
        let log_dir = tmp
            .path()
            .join(".gemini/antigravity-cli/brain")
            .join(conv)
            .join(LOGS);
        fs::create_dir_all(&log_dir).unwrap();
        let transcript = log_dir.join("transcript.jsonl");
        let lines = [
            json!({"step_index":1,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"Do task"}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","input_tokens":1000,"cache_read_tokens":500,"output_tokens":200,"tool_calls":[
                {"name":"manage_task","args":{"Action":"status","TaskId":"t1"}},
                {"name":"read_file","args":{"Path":"/tmp/.system_generated/tasks/t1.log"}},
                {"name":"run_command","args":{"CommandLine":"tail -n 20 task-123.log"}}
            ]}),
            // Non-poll edit_file and normal .log inspection reset consecutive_polls to 0.
            json!({"step_index":3,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","input_tokens":2000,"output_tokens":300,"tool_calls":[
                {"name":"edit_file","args":{"Path":"src/lib.rs"}},
                {"name":"run_command","args":{"CommandLine":"cat build.log && grep err test.log"}}
            ]}),
            // Trailing pure polls after the edit, including a matching TOOL_CALL execution step
            // that must not double-count the PLANNER_RESPONSE tool call.
            json!({"step_index":4,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","input_tokens":3000,"output_tokens":400,"tool_calls":[
                {"name":"manage_task","args":{"Action":"list"}},
                {"name":"run_command","args":{"CommandLine":"ssh host ps aux | grep cargo"}}
            ]}),
            json!({"step_index":5,"type":"TOOL_CALL","source":"MODEL","name":"manage_task","args":{"Action":"list"}}),
            json!({"step_index":6,"type":"RUN_COMMAND","source":"MODEL","status":"RUNNING","content":"ssh host ps aux | grep cargo"}),
            json!({"step_index":6,"type":"RUN_COMMAND","source":"MODEL","status":"DONE","content":"ssh host ps aux | grep cargo"}),
            json!({"step_index":7,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","input_tokens":3500,"output_tokens":100,"tool_calls":[
                {"name":"read_file","args":{"Path":"/var/log/task-99.log"}}
            ]}),
        ];
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&transcript, body).unwrap();

        let metrics = helper_budget_metrics(tmp.path(), conv, Some(12_000)).unwrap();
        assert_eq!(metrics.llm_calls, 4);
        assert_eq!(metrics.context_tokens, 12_000);
        assert_eq!(metrics.consecutive_polls, 3);

        // Transcript usage wins when larger than session_usage_ctx.
        let metrics2 = helper_budget_metrics(tmp.path(), conv, Some(100)).unwrap();
        assert_eq!(metrics2.context_tokens, 3_600);
    }

    #[test]
    fn main_turn_metrics_resets_on_new_user_turn_but_preserves_counts_across_guard_steer() {
        let tmp = tempfile::tempdir().unwrap();
        let conv = "22222222-2222-2222-2222-222222222222";
        let log_dir = tmp
            .path()
            .join(".gemini/antigravity-cli/brain")
            .join(conv)
            .join(LOGS);
        fs::create_dir_all(&log_dir).unwrap();
        let transcript = log_dir.join("transcript.jsonl");
        let lines = [
            // Prior turn (including huge pre-compaction context) must be ignored once new turn starts.
            json!({"step_index":1,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"Old turn"}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","context_tokens":240_000,"tool_calls":[
                {"name":"read_file","args":{"Path":"a.rs"}},
                {"name":"read_file","args":{"Path":"b.rs"}}
            ]}),
            // Current turn starts here.
            json!({"step_index":3,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"Audit module"}),
            json!({"step_index":4,"type":"PLANNER_RESPONSE","source":"MODEL","status":"RUNNING","input_tokens":10_000,"output_tokens":200}),
            json!({"step_index":4,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","input_tokens":10_000,"cache_read_tokens":40_000,"output_tokens":500,"tool_calls":[
                {"name":"read_file","args":{"Path":"src/a.rs"}},
                {"name":"run_command","args":{"CommandLine":"cargo check"}}
            ]}),
            // Execution steps matching PLANNER_RESPONSE.tool_calls and a nameless GENERIC result
            // must not double-count tool_calls.
            json!({"step_index":5,"type":"TOOL_CALL","source":"MODEL","name":"read_file","args":{"Path":"src/a.rs"}}),
            json!({"step_index":6,"type":"RUN_COMMAND","source":"MODEL","status":"RUNNING","content":"cargo check"}),
            json!({"step_index":6,"type":"RUN_COMMAND","source":"MODEL","status":"DONE","content":"cargo check"}),
            json!({"step_index":7,"type":"GENERIC","source":"MODEL","status":"DONE","content":"Command exited with code 0."}),
            // Mid-turn guardrail steer injected by TurnGuard must NOT reset current-turn counts.
            json!({"step_index":8,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"<USER_REQUEST>\n[From SwarmHub] Main-turn guardrail: 25 tool calls.\n</USER_REQUEST>"}),
            json!({"step_index":9,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","input_tokens":15_000,"cache_read_tokens":80_000,"output_tokens":400,"tool_calls":[
                {"name":"manage_task","args":{"Action":"status","TaskId":"t1"}},
                {"name":"read_file","args":{"Path":"/tmp/.system_generated/tasks/t1.log"}}
            ]}),
        ];
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&transcript, body).unwrap();

        let metrics = main_turn_metrics(tmp.path(), conv, Some(50_000)).unwrap();
        assert_eq!(metrics.tool_calls, 4);
        assert_eq!(metrics.llm_calls, 2);
        assert_eq!(metrics.context_tokens, 95_400);
        assert_eq!(metrics.consecutive_polls, 2);

        // session_usage_ctx wins when higher than current-turn transcript tokens.
        let metrics_with_higher_usage = main_turn_metrics(tmp.path(), conv, Some(185_000)).unwrap();
        assert_eq!(metrics_with_higher_usage.context_tokens, 185_000);
    }

    #[test]
    fn parse_main_turn_metrics_tracks_thinking_between_tools_and_clears_on_final_reply() {
        let parse = |steps: &[Value]| {
            let body = steps
                .iter()
                .map(|v| serde_json::to_string(v).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            parse_main_turn_metrics(&Transcript { bytes: body.into_bytes(), partial: false }, None)
        };

        let mut steps = vec![json!({
            "step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE",
            "content": "Investigate delay"
        })];
        assert!(!parse(&steps).tool_running);

        // PLANNER_RESPONSE with tool_calls puts the turn mid-tool-loop before execution rows arrive.
        steps.push(json!({
            "step_index": 2, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE",
            "tool_calls": [{"name": "read_file", "args": {"Path": "src/core.rs"}}]
        }));
        assert!(parse(&steps).tool_running);

        // Tool runs and completes DONE: model is now thinking over the result, still mid-turn.
        steps.push(json!({
            "step_index": 3, "type": "TOOL_CALL", "source": "MODEL", "status": "RUNNING",
            "name": "read_file"
        }));
        assert!(parse(&steps).tool_running);
        steps.push(json!({
            "step_index": 3, "type": "TOOL_CALL", "source": "MODEL", "status": "DONE",
            "name": "read_file"
        }));
        assert!(parse(&steps).tool_running);

        // Streaming PLANNER_RESPONSE (RUNNING, no tool_calls yet) stays active while thinking.
        steps.push(json!({
            "step_index": 4, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "RUNNING"
        }));
        assert!(parse(&steps).tool_running);

        // Final PLANNER_RESPONSE (DONE, no tool_calls) clears tool_running so we never wake Stop.
        steps.push(json!({
            "step_index": 4, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE",
            "content": "Done."
        }));
        assert!(!parse(&steps).tool_running);

        // Cancelled tool clears mid_tool_loop/pending_planner_calls when no tools remain running.
        let cancelled = vec![
            json!({"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE", "content": "Run"}),
            json!({"step_index": 2, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE", "tool_calls": [{"name": "run_command", "args": {}}]}),
            json!({"step_index": 3, "type": "TOOL_CALL", "source": "MODEL", "status": "RUNNING", "name": "run_command"}),
            json!({"step_index": 3, "type": "TOOL_CALL", "source": "MODEL", "status": "CANCELLED", "name": "run_command"}),
        ];
        assert!(!parse(&cancelled).tool_running);

        // Scrollback containing "(alt+m to send immediately)" far above the composer must not trigger.
        let scrollback_only = format!(
            "diff: lower.contains(\"(alt+m to send immediately)\")\n{}\n────────────────────\n>\n────────────────────\n  esc to cancel\n",
            "output line\n".repeat(15)
        );
        assert!(!has_queued_steer(&scrollback_only));
        assert!(has_queued_steer(
            "⢿ Working...\n▸ [From SwarmHub] Main-turn guardrail (alt+m to send immediately)\n────────────────────\n>\n────────────────────\n  Press up to edit queued messages\n"
        ));
    }

    #[test]
    fn is_mid_turn_guard_steer_preserves_counts_across_human_preemption_steers() {
        let steps = [
            json!({"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE", "content": "Background work"}),
            json!({"step_index": 2, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE", "tool_calls": [
                {"name": "read_file", "args": {"Path": "a.rs"}}
            ]}),
            json!({"step_index": 3, "type": "TOOL_CALL", "source": "MODEL", "status": "DONE", "name": "read_file"}),
            json!({"step_index": 4, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE",
                "content": "<USER_REQUEST>\n[From SwarmHub] Human waiting. Wrap up this turn now.\n</USER_REQUEST>"}),
            json!({"step_index": 5, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE",
                "content": "[From SwarmHub] URGENT — A human message just arrived while you are handling a background helper wakeup."}),
            json!({"step_index": 6, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE",
                "content": format!("<USER_REQUEST>\n{}\n</USER_REQUEST>", crate::bots::turn_guard::HUMAN_WAITING_ON_HUMAN_TURN_STEER)}),
            json!({"step_index": 7, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE", "tool_calls": [
                {"name": "read_file", "args": {"Path": "b.rs"}}
            ]}),
        ];
        let body = steps
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let metrics = parse_main_turn_metrics(&Transcript { bytes: body.into_bytes(), partial: false }, None);
        assert_eq!(metrics.input_index, Some(1));
        assert_eq!(metrics.tool_calls, 2);
        assert_eq!(metrics.llm_calls, 2);
        assert!(metrics.tool_running);
        assert!(is_mid_turn_guard_steer(Some("[From SwarmHub] Human waiting. Wrap up this turn now.")));
        assert!(is_mid_turn_guard_steer(Some("[From SwarmHub] URGENT — A human message just arrived.")));
        assert!(is_mid_turn_guard_steer(Some(crate::bots::turn_guard::HUMAN_WAITING_ON_HUMAN_TURN_STEER)));
        assert!(!is_mid_turn_guard_steer(Some("Normal human message")));
    }

    #[test]
    fn bot_hook_installs_session_start_and_stop_without_unsupported_user_prompt_submit() {
        let scratch = tempfile::tempdir().unwrap();
        let folder = scratch.path().join("bot");
        fs::create_dir_all(&folder).unwrap();
        super::install_hook(&folder, "/usr/local/bin/swarmhub-herdr", false, false).unwrap();
        let parsed: Value = serde_json::from_str(
            &fs::read_to_string(folder.join(".agents/hooks.json")).unwrap(),
        )
        .unwrap();
        let hook = &parsed[super::HOOK];
        assert!(hook.get("UserPromptSubmit").is_none());
        assert_eq!(
            hook["SessionStart"][0]["command"],
            "'/usr/local/bin/swarmhub-herdr' antigravity-session"
        );
        assert_eq!(
            hook["Stop"][0]["command"],
            "'/usr/local/bin/swarmhub-herdr' antigravity-reply"
        );
        assert_eq!(hook["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(hook["PreToolUse"][0]["matcher"], "*");
        assert_eq!(
            hook["PreToolUse"][0]["hooks"][0]["command"],
            "'/usr/local/bin/swarmhub-herdr' tool-activity"
        );
        assert_eq!(hook["PostToolUse"][0]["matcher"], "*");
        assert_eq!(
            hook["PostToolUse"][0]["hooks"][0]["command"],
            "'/usr/local/bin/swarmhub-herdr' tool-activity"
        );

        // --workspace-approvals adds review-antigravity-permission on mutating/shell/MCP tools.
        super::install_hook(&folder, "/usr/local/bin/swarmhub-herdr", false, true).unwrap();
        let with_approvals: Value = serde_json::from_str(
            &fs::read_to_string(folder.join(".agents/hooks.json")).unwrap(),
        )
        .unwrap();
        let pre = with_approvals[super::HOOK]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[1]["matcher"], super::APPROVAL_TOOL_MATCHER);
        assert_eq!(
            pre[1]["hooks"][0]["command"],
            "'/usr/local/bin/swarmhub-herdr' review-antigravity-permission"
        );
        assert_eq!(pre[1]["hooks"][0]["timeout"], 55);

        // every_tool registers fail-closed review-antigravity-tool on "*" and omits workspace-approvals hook.
        super::install_hook(&folder, "/usr/local/bin/swarmhub-herdr", true, true).unwrap();
        let with_review: Value = serde_json::from_str(
            &fs::read_to_string(folder.join(".agents/hooks.json")).unwrap(),
        )
        .unwrap();
        let pre = with_review[super::HOOK]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0]["matcher"], "*");
        let handlers = pre[0]["hooks"].as_array().unwrap();
        assert_eq!(handlers.len(), 2);
        assert_eq!(
            handlers[0]["command"],
            "'/usr/local/bin/swarmhub-herdr' tool-activity"
        );
        assert_eq!(
            handlers[1]["command"],
            "'/usr/local/bin/swarmhub-herdr' review-antigravity-tool || exit 2"
        );
        assert_eq!(handlers[1]["timeout"], 55);
    }

    #[test]
    fn launch_flags_strip_workspace_approvals_and_reject_extra_args_under_every_tool() {
        let mut standard = vec!["--workspace-approvals".into()];
        assert_eq!(
            super::parse_launch_flags(&mut standard, true, false).unwrap(),
            (true, true)
        );
        assert!(standard.is_empty());

        let mut extra = vec!["--workspace-approvals".into(), "--mode".into(), "auto".into()];
        assert!(super::parse_launch_flags(&mut extra, true, false).is_err());

        let mut review_standard = vec!["--workspace-approvals".into()];
        assert_eq!(
            super::parse_launch_flags(&mut review_standard, false, true).unwrap(),
            (true, true)
        );
        assert!(review_standard.is_empty());

    }

    #[test]
    fn a_reviewed_acp_launch_needs_a_cli_that_applies_permissions_over_acp() {
        use crate::dispatch::structured::Protocol;
        for (review, every_tool) in [(true, false), (false, true), (true, true)] {
            let launch = |version| super::validate_acp_launch(true, review, every_tool, Protocol::Acp, || version);
            for good in [(1, 5, 30), (1, 6, 0), (2, 0, 0)] {
                assert!(launch(Some(good)).is_ok(), "{good:?}");
            }
            for old in [None, Some((1, 5, 29)), Some((1, 4, 99)), Some((0, 9, 40))] {
                let refused = launch(old).unwrap_err().to_string();
                assert!(refused.contains("1.5.30 or newer"), "{refused}");
            }
        }
        for (review, every_tool) in [(false, false), (true, false), (false, true), (true, true)] {
            let good = || Some((1, 6, 0));
            assert!(super::validate_acp_launch(false, review, every_tool, Protocol::Acp, good).is_err());
            assert!(super::validate_acp_launch(true, review, every_tool, Protocol::Codex, good).is_err());
        }
        // Other sessions keep the provider's defaults. Their CLI is not even asked.
        let unasked = || -> Option<super::Version> { panic!("the version does not matter") };
        assert!(super::validate_acp_launch(true, false, false, Protocol::Acp, unasked).is_ok());
    }

    #[test]
    fn a_cli_version_is_read_only_from_a_plain_number() {
        for (output, version) in [
            ("1.5.30\n", Some((1, 5, 30))),
            ("agy v1.6.0 (stable)", Some((1, 6, 0))),
            ("Antigravity CLI 10.0.2", Some((10, 0, 2))),
            ("", None),
            ("agy 1.6", None),
            ("1.6.0.1", None),
            ("1.5.30-rc.1", None),
            ("unknown flag: --version", None),
        ] {
            assert_eq!(super::parse_version(output), version, "{output}");
        }
    }

    #[test]
    fn an_acp_review_gets_a_private_home_that_its_helper_cleanup_deletes() {
        const KEY: &str = "0123456789abcdef0123456789abcdef";
        let root = tempfile::tempdir().unwrap();
        let journal = root.path().join("journal");
        let (account, folder) = (root.path().join("account"), root.path().join("review"));
        fs::create_dir_all(account.join(".gemini/antigravity-cli")).unwrap();
        fs::create_dir_all(account.join(".gemini/config")).unwrap();
        fs::create_dir(&folder).unwrap();
        let [unified, _] = super::LOGIN_FILES;
        let own_settings = r#"{"toolPermission":"always-proceed","trustedWorkspaces":["/srv/other"]}"#;
        let settings_file = ".gemini/antigravity-cli/settings.json";
        fs::write(account.join(settings_file), own_settings).unwrap();
        fs::write(account.join(".gemini/config/mcp_config.json"), "{}").unwrap();
        let make = |required| {
            super::private_review_home(&journal, KEY, &account, required, &folder, "/opt/it's/swarmhub-herdr")
        };

        assert!(make(true).is_err(), "an account without a login file");
        let kept = root.path().join(crate::helpers::tmp::DIR_NAME).join(KEY);
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 0, "a refused review leaves nothing");
        fs::write(account.join(unified), "token").unwrap();
        fs::set_permissions(account.join(unified), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(account.join(super::UNIFIED_SESSION_MARKER), "").unwrap();

        let home = make(true).unwrap();
        assert_eq!(home.path(), kept.canonicalize().unwrap().join(super::REVIEW_HOME));
        let mode = |path: &Path| path.symlink_metadata().unwrap().permissions().mode() & 0o777;
        for dir in ["", ".gemini", ".gemini/antigravity-cli", ".gemini/config"] {
            assert_eq!(mode(&home.path().join(dir)), 0o700, "{dir}");
        }
        let hooks_file = ".gemini/config/hooks.json";
        for file in [unified, super::UNIFIED_SESSION_MARKER, settings_file, hooks_file] {
            assert_eq!(mode(&home.path().join(file)), 0o600, "{file}");
        }
        assert_eq!(fs::read(home.path().join(unified)).unwrap(), b"token");
        assert!(!home.path().join(".gemini/config/mcp_config.json").exists(), "only the login is copied");

        let read = |file: &str| -> Value { serde_json::from_slice(&fs::read(home.path().join(file)).unwrap()).unwrap() };
        let settings = read(settings_file);
        assert_eq!(settings["toolPermission"], "request-review");
        assert_eq!(settings["allowNonWorkspaceAccess"], false);
        assert_eq!(settings["permissions"]["allow"], json!(["read_file(*)"]));
        for denied in ["command(*)", "write_file(*)", "read_url(*)", "execute_url(*)", "download_url(*)", "mcp(*)"] {
            assert!(settings["permissions"]["deny"].as_array().unwrap().contains(&json!(denied)), "{denied}");
        }
        let trusted = settings["trustedWorkspaces"].as_array().unwrap();
        assert!(trusted.contains(&json!(folder.to_str().unwrap())) && !trusted.contains(&json!("/srv/other")));
        let hooks = read(hooks_file);
        assert_eq!(hooks.as_object().unwrap().len(), 1);
        let pre = &hooks[super::REVIEW_HOOK]["PreToolUse"];
        assert_eq!(pre.as_array().unwrap().len(), 1);
        assert_eq!(pre[0]["matcher"], "*");
        assert_eq!(
            pre[0]["hooks"][0]["command"],
            format!("{} review-antigravity-read-only || exit 2", crate::agent::shell_quote("/opt/it's/swarmhub-herdr"))
        );

        // The account keeps its own settings, and gets no hooks.
        assert_eq!(fs::read_to_string(account.join(settings_file)).unwrap(), own_settings);
        assert!(!account.join(hooks_file).exists());

        // Its transcripts are looked for there. Nothing else can take its place while it is there.
        let found = |key| super::transcript_home(&journal, Some(key), None, &account);
        assert_eq!(found(KEY), home.path());
        assert_eq!(found("another-key"), account);
        assert_eq!(found("../account"), account);
        assert!(make(true).is_err());

        // The wrapper was killed. The cleanup of its helper still deletes the copied login.
        let left = home.keep();
        assert!(left.join(unified).is_file());
        assert!(crate::helpers::tmp::remove_for_key(&journal, KEY).unwrap());
        assert!(!left.exists());
        assert_eq!(found(KEY), account);

        // The wrapper that ends by itself deletes it at once.
        let home = make(true).unwrap();
        let path = home.path().to_owned();
        drop(home);
        assert!(!path.exists());
    }

    #[test]
    fn an_acp_review_without_a_safe_temporary_folder_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (account, elsewhere) = (root.path().join("account"), root.path().join("elsewhere"));
        fs::create_dir_all(account.join(".gemini/antigravity-cli")).unwrap();
        fs::write(account.join(super::LOGIN_FILES[0]), "token").unwrap();
        fs::create_dir(&elsewhere).unwrap();
        let journal = root.path().join("journal");
        std::os::unix::fs::symlink(&elsewhere, root.path().join(crate::helpers::tmp::DIR_NAME)).unwrap();
        for key in ["0123456789abcdef", "../escape", ""] {
            assert!(super::private_review_home(&journal, key, &account, true, root.path(), "/bin/x").is_err(), "{key}");
        }
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn only_the_default_account_of_a_mac_may_use_the_keychain() {
        assert!(super::forces_file_tokens(true));
        assert_eq!(super::forces_file_tokens(false), !cfg!(target_os = "macos"));
    }

    #[test]
    fn acp_review_helper_omits_session_credentials_spool_and_mcp_servers() {
        let journal = Path::new("/tmp/workspace/journal.sqlite");
        let review_mcp = super::acp_mcp_servers(
            true,
            false,
            "/opt/bin/swarmhub-herdr",
            journal,
            "launch-key-review",
            Some("/tmp/spool"),
            true,
        );
        assert!(review_mcp.is_empty());

        let review_policy = super::acp_policy(
            true,
            Some(Path::new("/tmp/core-files")),
            false,
            false,
            &review_mcp,
            journal,
            "launch-key-review",
            Some("/tmp/spool"),
            Some(Path::new("/tmp/private")),
        );
        assert!(review_policy.review);
        assert_eq!(review_policy.private_home, Some(Path::new("/tmp/private")));
        assert_eq!(review_policy.core_files, None, "a review reads its own folder only");
        assert_eq!(review_policy.session_env, None);
        assert_eq!(review_policy.helper_spool, None);
        assert!(review_policy.mcp_servers.is_empty());

        let review_cmd = super::acp::command(std::process::Command::new("agy"), review_policy);
        let review_env_map: std::collections::HashMap<_, _> = review_cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for forbidden in ["SWARMHUB_JOURNAL", "SWARMHUB_LAUNCH_KEY", crate::helpers::SPOOL_ENV] {
            assert_eq!(
                review_env_map.get(forbidden),
                Some(&None),
                "review helper must strip {forbidden} and never set a value"
            );
        }

        // Contrast: normal (non-review) ACP launches still wire MCP servers, session env, and spool.
        let normal_mcp = super::acp_mcp_servers(
            false,
            false,
            "/opt/bin/swarmhub-herdr",
            journal,
            "launch-key-bot",
            Some("/tmp/spool"),
            true,
        );
        assert_eq!(normal_mcp.len(), 2);
        let normal_policy = super::acp_policy(
            false,
            None,
            false,
            false,
            &normal_mcp,
            journal,
            "launch-key-bot",
            Some("/tmp/spool"),
            None,
        );
        assert!(!normal_policy.review);
        let normal_cmd = super::acp::command(std::process::Command::new("agy"), normal_policy);
        let normal_envs: std::collections::HashMap<_, _> = normal_cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(
            normal_envs.get("SWARMHUB_JOURNAL").map(String::as_str),
            Some("/tmp/workspace/journal.sqlite")
        );
        assert_eq!(
            normal_envs.get("SWARMHUB_LAUNCH_KEY").map(String::as_str),
            Some("launch-key-bot")
        );
        assert_eq!(
            normal_envs.get(crate::helpers::SPOOL_ENV).map(String::as_str),
            Some("/tmp/spool")
        );
    }

    #[test]
    fn session_start_binds_antigravity_sessions_and_warm_launch_dispatch_with_or_without_prompt() {
        // Case 1: SessionStart before transcript creation, without prompt/lastUserInput, with cwd fallback.
        {
            let tmp = tempfile::tempdir().unwrap();
            let db = history::History::open_at(&tmp.path().join("db")).unwrap();
            let workspace = tmp.path().join("bot");
            fs::create_dir_all(&workspace).unwrap();
            fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
            let (launch_id, key) = db
                .start_launch("core", "bot", "", None, r#"{"harness":"Antigravity CLI"}"#, "")
                .unwrap()
                .unwrap();
            let terminal = serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
            db.finish(launch_id, history::State::Sent, None, Some(&terminal)).unwrap();
            let (task, _) = db.start_task("core", &terminal, "Warm first prompt", None, false, &[]).unwrap();
            let probe = Dispatch::begin_at(&db, &key, Some(task), "Warm first prompt", tmp.path().to_owned()).unwrap();
            db.finish(task, history::State::Sent, None, None).unwrap();

            // Foreign workspacePaths must be rejected even if cwd matches.
            let foreign_ws = tmp.path().join("other-bot");
            fs::create_dir_all(&foreign_ws).unwrap();
            let foreign_payload = json!({
                "conversationId": OTHER,
                "workspacePaths": [&foreign_ws],
                "cwd": &workspace,
                "hookEventName": "SessionStart"
            })
            .to_string();
            record_session_input(db.file(), &key, &workspace, tmp.path(), &foreign_payload).unwrap();
            let count: i64 = db.db().unwrap().query_row("SELECT count(*) FROM antigravity_sessions", [], |r| r.get(0)).unwrap();
            assert_eq!(count, 0);

            // Legitimate SessionStart with empty workspacePaths + matching cwd binds session & dispatch.
            let payload = json!({
                "conversationId": CONVERSATION,
                "cwd": &workspace,
                "hookEventName": "SessionStart"
            })
            .to_string();
            record_session_input(db.file(), &key, &workspace, tmp.path(), &payload).unwrap();

            let conn = db.db().unwrap();
            let bound: String = conn
                .query_row("SELECT conversation FROM antigravity_sessions WHERE launch=?1", [launch_id], |r| r.get(0))
                .unwrap();
            assert_eq!(bound, CONVERSATION);
            let dispatch_row: (Option<String>, Option<i64>) = conn
                .query_row("SELECT conversation, after_step FROM antigravity_dispatches WHERE task=?1", [task], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(dispatch_row, (Some(CONVERSATION.into()), Some(-1)));
            drop(conn);

            // Step 0 written in the same whole second as dispatch is observed immediately.
            let dir = tmp.path().join(".gemini/antigravity-cli/brain").join(CONVERSATION).join(LOGS);
            fs::create_dir_all(&dir).unwrap();
            let same_sec_ms = (probe.at_ms / 1000) * 1000;
            fs::write(dir.join("transcript.jsonl"), input_line("Warm first prompt", 0, same_sec_ms)).unwrap();
            assert!(probe.observed(&db));
        }

        // Case 2: SessionStart with lastUserInput after truncated step-0 USER_INPUT (with transcript_full.jsonl).
        {
            let tmp = tempfile::tempdir().unwrap();
            let db = history::History::open_at(&tmp.path().join("db")).unwrap();
            let workspace = tmp.path().join("bot");
            fs::create_dir_all(&workspace).unwrap();
            fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
            let (launch_id, key) = db
                .start_launch("core", "bot", "", None, r#"{"harness":"Antigravity CLI"}"#, "")
                .unwrap()
                .unwrap();
            let terminal = serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
            db.finish(launch_id, history::State::Sent, None, Some(&terminal)).unwrap();
            let (task, _) = db.start_task("core", &terminal, "Long prompt with notes", None, false, &[]).unwrap();
            let probe = Dispatch::begin_at(&db, &key, Some(task), "Long prompt with notes", tmp.path().to_owned()).unwrap();
            db.finish(task, history::State::Sent, None, None).unwrap();

            let dir = tmp.path().join(".gemini/antigravity-cli/brain").join(CONVERSATION).join(LOGS);
            fs::create_dir_all(&dir).unwrap();
            let same_sec_ms = (probe.at_ms / 1000) * 1000;
            let full_line = input_line("Long prompt with notes", 0, same_sec_ms);
            let mut clipped: Value = serde_json::from_str(full_line.trim()).unwrap();
            clipped["truncated_fields"] = json!(["content"]);
            clipped["content"] = json!("<USER_REQUEST>\nLong prompt <truncated>");
            fs::write(dir.join("transcript.jsonl"), format!("{clipped}\n")).unwrap();
            fs::write(dir.join("transcript_full.jsonl"), &full_line).unwrap();

            let payload = json!({
                "conversationId": CONVERSATION,
                "workspacePaths": [&workspace],
                "lastUserInput": "Long prompt with notes",
                "hookEventName": "SessionStart"
            })
            .to_string();
            record_session_input(db.file(), &key, &workspace, tmp.path(), &payload).unwrap();

            let dispatch_row: (Option<String>, Option<i64>) = db
                .db()
                .unwrap()
                .query_row("SELECT conversation, after_step FROM antigravity_dispatches WHERE task=?1", [task], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(dispatch_row, (Some(CONVERSATION.into()), Some(-1)));
            assert!(probe.observed(&db));
        }
    }

    #[test]
    fn warm_launch_stop_populates_antigravity_sessions_and_recovers_same_second_first_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let db = history::History::open_at(&tmp.path().join("db")).unwrap();
        let workspace = tmp.path().join("swarm-efficiency");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();

        // Warm launch with usage_thread=NULL and no antigravity_sessions row.
        let (launch_id, key) = db
            .start_launch("core", "swarm-efficiency", "", None, r#"{"harness":"Antigravity CLI"}"#, "")
            .unwrap()
            .unwrap();
        let terminal = serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
        db.finish(launch_id, history::State::Sent, None, Some(&terminal)).unwrap();

        // Dispatch #1 (like j#44940) and Dispatch #2 (like j#44970) both sent while conversation=NULL,
        // and accepted by agy in the same calendar second (dispatched_ms = created_at + 343ms / + 495ms).
        let (task1, _) = db.start_task("core", &terminal, "Check message routing", None, false, &[]).unwrap();
        let d1 = Dispatch::begin_at(&db, &key, Some(task1), "Check message routing", tmp.path().to_owned()).unwrap();
        let base_sec_ms = (d1.at_ms / 1000) * 1000;
        db.db().unwrap().execute(
            "UPDATE antigravity_dispatches SET dispatched_ms=?1 WHERE task=?2",
            params![base_sec_ms + 343, task1],
        ).unwrap();
        db.finish(task1, history::State::Sent, None, None).unwrap();

        let (task2, _) = db.start_task("core", &terminal, "Second unbound prompt", None, false, &[]).unwrap();
        let _d2 = Dispatch::begin_at(&db, &key, Some(task2), "Second unbound prompt", tmp.path().to_owned()).unwrap();
        let sec2_ms = base_sec_ms + 60_000;
        db.db().unwrap().execute(
            "UPDATE antigravity_dispatches SET dispatched_ms=?1 WHERE task=?2",
            params![sec2_ms + 495, task2],
        ).unwrap();
        db.finish(task2, history::State::Sent, None, None).unwrap();

        // Also test reconcile_dispatches_in for an unconfirmed step-0 send.
        let (task3, _) = db.start_task("core", &terminal, "Trigger status", None, false, &[]).unwrap();
        let _d3 = Dispatch::begin_at(&db, &key, Some(task3), "Trigger status", tmp.path().to_owned()).unwrap();
        let sec3_ms = base_sec_ms + 120_000;
        db.db().unwrap().execute(
            "UPDATE antigravity_dispatches SET dispatched_ms=?1 WHERE task=?2",
            params![sec3_ms - 106, task3],
        ).unwrap();
        db.finish(task3, history::State::Sent, None, None).unwrap();

        let dir = tmp.path().join(".gemini/antigravity-cli/brain").join(CONVERSATION).join(LOGS);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("transcript.jsonl");
        let transcript = format!(
            "{}{}\n{}{}\n{}{}\n",
            input_line("Check message routing", 0, base_sec_ms),
            json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":40,"content":"Short answer: no extra hops."}),
            input_line("Second unbound prompt", 43, sec2_ms),
            json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":57,"content":"Second reply."}),
            input_line("Trigger status", 58, sec3_ms),
            json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":83,"content":"Status update on open todos."}),
        );
        fs::write(&file, &transcript).unwrap();

        // Suppose Stop #1 and #2 were lost, and Stop #3 finally succeeds (like j#45053).
        let stop_payload = json!({
            "conversationId": CONVERSATION,
            "transcriptPath": &file,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        })
        .to_string();
        capture_stop(db.file(), &key, &workspace, tmp.path(), &stop_payload).unwrap();

        // Stop MUST populate antigravity_sessions even though SessionStart never fired.
        let bound: String = db
            .db()
            .unwrap()
            .query_row("SELECT conversation FROM antigravity_sessions WHERE launch=?1", [launch_id], |r| r.get(0))
            .unwrap();
        assert_eq!(bound, CONVERSATION);

        // Now recovery runs (e.g. on next poll or before next dispatch) and MUST recover BOTH earlier
        // unbound same-second turns (step 40 for task1 and step 57 for task2).
        let log = Transcript::read(&file, STEPS_READ_LIMIT).unwrap().unwrap();
        recover_replies(db.file(), &key, CONVERSATION, &file, &log).unwrap();

        let conn = db.db().unwrap();
        let mut replies: Vec<(String, String)> = conn
            .prepare("SELECT event_key, text FROM journal WHERE reply_for=?1 AND kind='reply' ORDER BY event_key")
            .unwrap()
            .query_map([&key], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        replies.sort();
        assert_eq!(
            replies,
            vec![
                (format!("agy:{CONVERSATION}:40"), "Short answer: no extra hops.".into()),
                (format!("agy:{CONVERSATION}:57"), "Second reply.".into()),
                (format!("agy:{CONVERSATION}:83"), "Status update on open todos.".into()),
            ]
        );

        // Cross-conversation guard still blocks foreign Stops now that Stop populated antigravity_sessions.
        let foreign_file = write_conversation_transcript(
            tmp.path(),
            OTHER,
            "Foreign prompt",
            "Foreign leaked answer",
            sec3_ms + 5000,
            1,
        );
        let foreign_stop = json!({
            "conversationId": OTHER,
            "transcriptPath": &foreign_file,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        })
        .to_string();
        capture_stop(db.file(), &key, &workspace, tmp.path(), &foreign_stop).unwrap();
        let reply_count: i64 = conn
            .query_row("SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'", [&key], |r| r.get(0))
            .unwrap();
        assert_eq!(reply_count, 3, "foreign conversation must remain blocked after Stop binds session");
    }

    #[test]
    fn helper_final_answer_publishes_after_schedule_timers_and_honors_stop_fully_idle() {
        let (tmp, db, _task, probe, file) = dispatch_fixture();
        let helper_dir = tmp.path().join("fix-codex-v177-worktree");
        fs::create_dir_all(&helper_dir).unwrap();
        let (_, parent_key) = db
            .start_launch("core", "parent-bot", "Parent", None, "{}", "")
            .unwrap()
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model)
                 SELECT id,?2,'fix-codex-v177','medium','swarmhub-antigravity','gemini-4-hydrogen-medium'
                 FROM journal WHERE launch_key=?1",
                params![&probe.launch, &parent_key],
            )
            .unwrap();

        // Reproduce the exact 1c8ab1ee (fix-codex-v177) background-task + schedule-timer sequence:
        // 1) task-70 starts running tests in background.
        // 2) task-74 (one-shot Timer with TimerCondition="any") fires via SYSTEM_MESSAGE whose content
        //    is only the timer prompt (no "finished" keyword).
        // 3) task-94 (one-shot Timer with TimerCondition="any") is auto-cancelled when task-70 finishes
        //    at step 96, emitting NO separate SYSTEM_MESSAGE for task-94.
        // 4) Step 101 writes the helper's complete final answer.
        let steps_before_done = [
            input_line("Fix codex startup", 0, probe.at_ms).trim_end().to_owned(),
            json!({
                "step_index": 70,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "content": format!("Created At: 2026-12-16T05:17:17+01:00\nTool is running as a background task with task id: {CONVERSATION}/task-70\nTask Description: cargo test")
            }).to_string(),
            json!({
                "step_index": 73,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "tool_calls": [{"name": "schedule", "args": {"DurationSeconds": "120", "Prompt": "\"Check if task-70 finished\"", "TimerCondition": "\"any\""}}]
            }).to_string(),
            json!({
                "step_index": 74,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "content": format!("Created At: 2026-12-16T05:21:33+01:00\nTool is running as a background task with task id: {CONVERSATION}/task-74\nTask Description: Timer: 2m, Prompt: Check if task-70 finished")
            }).to_string(),
            json!({
                "step_index": 75,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "content": "task-70 is still compiling; continuing to wait.",
                "input_tokens": 200,
                "output_tokens": 20,
                "model": "gemini-4-hydrogen-medium"
            }).to_string(),
            json!({
                "step_index": 76,
                "type": "SYSTEM_MESSAGE",
                "source": "SYSTEM",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-16T04:23:33Z sender={CONVERSATION}/task-74 priority=MESSAGE_PRIORITY_HIGH content=Check if task-70 finished\n</SYSTEM_MESSAGE>")
            }).to_string(),
            json!({
                "step_index": 93,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "tool_calls": [{"name": "schedule", "args": {"DurationSeconds": "90", "Prompt": "\"Check task-70\"", "TimerCondition": "\"any\""}}]
            }).to_string(),
            json!({
                "step_index": 94,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "content": format!("Created At: 2026-12-16T05:27:52+01:00\nTool is running as a background task with task id: {CONVERSATION}/task-94\nTask Description: Timer: 1m 30s, Prompt: Check task-70")
            }).to_string(),
            json!({
                "step_index": 95,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "content": "core::tests:: passed; waiting for helpers:: to finish.",
                "input_tokens": 300,
                "output_tokens": 25,
                "model": "gemini-4-hydrogen-medium"
            }).to_string(),
        ].join("\n") + "\n";

        fs::write(&file, &steps_before_done).unwrap();
        let stop_without_idle = json!({
            "workspacePaths": [&helper_dir],
            "conversationId": CONVERSATION,
            "transcriptPath": &file,
            "terminationReason": "NO_TOOL_CALL"
        }).to_string();

        // While task-70 and task-94 are running, step 95 interim reply is suppressed,
        // yet antigravity_sessions IS populated.
        capture_stop(db.file(), &probe.launch, &helper_dir, tmp.path(), &stop_without_idle).unwrap();
        {
            let conn = db.db().unwrap();
            let count: i64 = conn
                .query_row("SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'", [&probe.launch], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
            let bound: String = conn
                .query_row("SELECT s.conversation FROM antigravity_sessions s JOIN journal j ON j.id=s.launch WHERE j.launch_key=?1", [&probe.launch], |r| r.get(0))
                .unwrap();
            assert_eq!(bound, CONVERSATION);
        }

        // Now task-70 finishes at step 96 (which auto-cancels task-94) and helper emits step 101 final answer.
        let completed = format!(
            "{steps_before_done}{}\n{}\n",
            json!({
                "step_index": 96,
                "type": "SYSTEM_MESSAGE",
                "source": "SYSTEM",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-16T04:28:47Z sender={CONVERSATION}/task-70 priority=MESSAGE_PRIORITY_HIGH content=Task id \"{CONVERSATION}/task-70\" finished with result:\nok\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 101,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "content": "### Root-Cause Trace\nFixed and tested.",
                "input_tokens": 400,
                "output_tokens": 100,
                "model": "gemini-4-hydrogen-medium"
            }),
        );
        fs::write(&file, &completed).unwrap();

        // Even WITHOUT fullyIdle in the Stop payload, timer tracking sees task-74 fired and task-94 cancelled.
        let log = Transcript::read(&file, USAGE_LIMIT).unwrap().unwrap();
        assert!(has_active_background_tasks(&log, 95));
        assert!(!has_active_background_tasks(&log, 101));

        // Explicit fullyIdle: false still suppresses the reply.
        let stop_not_idle = json!({
            "workspacePaths": [&helper_dir],
            "conversationId": CONVERSATION,
            "transcriptPath": &file,
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        }).to_string();
        capture_stop(db.file(), &probe.launch, &helper_dir, tmp.path(), &stop_not_idle).unwrap();
        assert_eq!(
            db.db().unwrap().query_row("SELECT count(*) FROM journal WHERE reply_for=?1 AND kind='reply'", [&probe.launch], |r| r.get::<_, i64>(0)).unwrap(),
            0
        );

        // Authoritative fullyIdle: true publishes the final answer even if an unrecognised background task existed.
        let stop_idle = json!({
            "workspacePaths": [&helper_dir],
            "conversationId": CONVERSATION,
            "transcriptPath": &file,
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        }).to_string();
        capture_stop(db.file(), &probe.launch, &helper_dir, tmp.path(), &stop_idle).unwrap();
        let saved: String = db
            .db()
            .unwrap()
            .query_row("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply'", [&probe.launch], |r| r.get(0))
            .unwrap();
        assert_eq!(saved, "### Root-Cause Trace\nFixed and tested.");
    }

    #[test]
    fn capture_stop_retries_transient_sqlite_busy_lock_and_saves_reply_and_session() {
        let (tmp, db, _task, probe, file) = dispatch_fixture();
        let workspace = tmp.path().join("bot-busy");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        let model = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":6,"content":"Saved after transient busy lock."});
        fs::write(&file, format!("{}{model}\n", input_line("Audit", 5, probe.at_ms))).unwrap();

        let db_path = db.file().to_path_buf();
        let (tx_locked, rx_locked) = std::sync::mpsc::channel();
        let locker = std::thread::spawn(move || {
            let mut conn = history::connection(&db_path).unwrap();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            tx_locked.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(250));
            tx.commit().unwrap();
        });
        rx_locked.recv().unwrap();

        let payload = json!({
            "conversationId": CONVERSATION,
            "transcriptPath": &file,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        })
        .to_string();
        capture_stop(db.file(), &probe.launch, &workspace, tmp.path(), &payload).unwrap();
        locker.join().unwrap();

        let conn = db.db().unwrap();
        let saved: String = conn
            .query_row("SELECT text FROM journal WHERE reply_for=?1 AND kind='reply'", [&probe.launch], |r| r.get(0))
            .unwrap();
        assert_eq!(saved, "Saved after transient busy lock.");
        let bound: String = conn
            .query_row("SELECT s.conversation FROM antigravity_sessions s JOIN journal j ON j.id=s.launch WHERE j.launch_key=?1", [&probe.launch], |r| r.get(0))
            .unwrap();
        assert_eq!(bound, CONVERSATION);
    }

    #[test]
    fn bind_session_excludes_already_replied_dispatches_across_receipt_links_and_answers() {
        for mode in ["receipt", "reply_link", "answers_task"] {
            let tmp = tempfile::tempdir().unwrap();
            let db = history::History::open_at(&tmp.path().join("db")).unwrap();
            let workspace = tmp.path().join("bot");
            fs::create_dir_all(&workspace).unwrap();
            fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
            let (launch_id, key) = db
                .start_launch("core", "bot", "", None, r#"{"harness":"Antigravity CLI"}"#, "")
                .unwrap()
                .unwrap();
            let terminal = serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
            db.finish(launch_id, history::State::Sent, None, Some(&terminal)).unwrap();

            // Prior unbound dispatch (state='sent', conversation=NULL) that was ALREADY replied.
            let (task1, _) = db.start_task("core", &terminal, "Repeat prompt", None, false, &[]).unwrap();
            let _d1 = Dispatch::begin_at(&db, &key, Some(task1), "Repeat prompt", tmp.path().to_owned()).unwrap();
            db.finish(task1, history::State::Sent, None, None).unwrap();
            {
                let conn = db.db().unwrap();
                let reply_id: i64 = conn
                    .query_row(
                        "INSERT INTO journal (reply_for, core_id, address, created_ms, agent, kind, state, text, detail, at_ms, answers_task)
                         VALUES (?1, 'core', 't1', 1, 'bot', 'reply', 'received', 'Done', 'Antigravity CLI', ?2, ?3)
                         RETURNING id",
                        params![
                            &key,
                            history::now(),
                            (mode == "answers_task").then_some(task1)
                        ],
                        |r| r.get(0),
                    )
                    .unwrap();
                if mode == "receipt" {
                    conn.execute(
                        "INSERT INTO task_reply_receipts(task, reply) VALUES (?1, ?2)",
                        params![task1, reply_id],
                    )
                    .unwrap();
                } else if mode == "reply_link" {
                    conn.execute(
                        "INSERT INTO journal_reply_links(reply_id, task_id) VALUES (?1, ?2)",
                        params![reply_id, task1],
                    )
                    .unwrap();
                }
            }

            // 1. A `/new` session with cursor == -1 and NO new dispatch must NOT bind to already-replied task1.
            let new_session = Session {
                conversation_id: OTHER.into(),
                workspace_paths: vec![workspace.clone()],
                cwd: None,
                prompt: None,
            };
            bind_session(db.file(), &key, &new_session, tmp.path()).unwrap();
            let task1_conv: Option<String> = db
                .db()
                .unwrap()
                .query_row("SELECT conversation FROM antigravity_dispatches WHERE task=?1", [task1], |r| r.get(0))
                .unwrap();
            assert_eq!(task1_conv, None, "mode={mode}: /new must not bind already-replied task1");

            // 2. A fresh unbound dispatch with the SAME prompt within 135s MUST still match uniquely
            //    (HAVING count(*)=1 must not be broken by already-replied task1).
            db.db().unwrap().execute("DELETE FROM antigravity_sessions", []).unwrap();
            let (task2, _) = db.start_task("core", &terminal, "Repeat prompt", None, false, &[]).unwrap();
            let _d2 = Dispatch::begin_at(&db, &key, Some(task2), "Repeat prompt", tmp.path().to_owned()).unwrap();
            db.finish(task2, history::State::Sent, None, None).unwrap();

            let next_session = Session {
                conversation_id: CONVERSATION.into(),
                workspace_paths: vec![workspace.clone()],
                cwd: None,
                prompt: Some("Repeat prompt".into()),
            };
            bind_session(db.file(), &key, &next_session, tmp.path()).unwrap();
            let conn = db.db().unwrap();
            let t1_conv: Option<String> = conn
                .query_row("SELECT conversation FROM antigravity_dispatches WHERE task=?1", [task1], |r| r.get(0))
                .unwrap();
            let t2_row: (Option<String>, Option<i64>) = conn
                .query_row("SELECT conversation, after_step FROM antigravity_dispatches WHERE task=?1", [task2], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(t1_conv, None, "mode={mode}: task1 must remain untouched");
            assert_eq!(t2_row, (Some(CONVERSATION.into()), Some(-1)), "mode={mode}: task2 must bind uniquely");
        }
    }

    #[test]
    fn session_start_after_step_one_does_not_mask_matching_step_zero() {
        for with_prompt in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let db = history::History::open_at(&tmp.path().join("db")).unwrap();
            let workspace = tmp.path().join("bot");
            fs::create_dir_all(&workspace).unwrap();
            fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
            let (launch_id, key) = db
                .start_launch("core", "bot", "", None, r#"{"harness":"Antigravity CLI"}"#, "")
                .unwrap()
                .unwrap();
            let terminal = serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
            db.finish(launch_id, history::State::Sent, None, Some(&terminal)).unwrap();

            let prompt = "Audit after step 1";
            let (task, _) = db.start_task("core", &terminal, prompt, None, false, &[]).unwrap();
            let probe = Dispatch::begin_at(&db, &key, Some(task), prompt, tmp.path().to_owned()).unwrap();
            db.finish(task, history::State::Sent, None, None).unwrap();

            // Both step 0 (USER_INPUT in the same whole second) AND step 1 (PLANNER_RESPONSE)
            // are already appended before SessionStart fires.
            let dir = tmp.path().join(".gemini/antigravity-cli/brain").join(CONVERSATION).join(LOGS);
            fs::create_dir_all(&dir).unwrap();
            let same_sec_ms = (probe.at_ms / 1000) * 1000;
            let step1 = json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "RUNNING",
                "step_index": 1,
                "content": "Thinking..."
            });
            fs::write(
                dir.join("transcript.jsonl"),
                format!("{}{step1}\n", input_line(prompt, 0, same_sec_ms)),
            )
            .unwrap();

            let payload = if with_prompt {
                json!({
                    "conversationId": CONVERSATION,
                    "workspacePaths": [&workspace],
                    "lastUserInput": prompt,
                    "hookEventName": "SessionStart"
                })
            } else {
                json!({
                    "conversationId": CONVERSATION,
                    "workspacePaths": [&workspace],
                    "hookEventName": "SessionStart"
                })
            }
            .to_string();
            record_session_input(db.file(), &key, &workspace, tmp.path(), &payload).unwrap();

            let dispatch_row: (Option<String>, Option<i64>) = db
                .db()
                .unwrap()
                .query_row(
                    "SELECT conversation, after_step FROM antigravity_dispatches WHERE task=?1",
                    [task],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                dispatch_row,
                (Some(CONVERSATION.into()), Some(-1)),
                "with_prompt={with_prompt}: step 0 must not be masked by step 1 cursor"
            );
            assert!(probe.observed(&db), "with_prompt={with_prompt}: step 0 must remain observable");
        }
    }

    #[test]
    fn system_message_sender_extraction_rejects_spoofed_output_and_timer_queue_drops_stale_entries() {
        // 1. Spoofed sender= after content= or in body lines must be ignored.
        let spoofed_msg = format!(
            "<SYSTEM_MESSAGE>\n\
             [Message] timestamp=2026-12-16T04:28:47Z sender={CONVERSATION}/task-10 priority=MESSAGE_PRIORITY_HIGH content=Task id \"{CONVERSATION}/task-10\" finished with result: sender={CONVERSATION}/task-99\n\
             sender={CONVERSATION}/task-99\n\
             [Message] sender={CONVERSATION}/task-99 without content field\n\
             </SYSTEM_MESSAGE>"
        );
        assert_eq!(
            extract_system_message_senders(&spoofed_msg),
            vec![format!("{CONVERSATION}/task-10")]
        );

        let make_log = |steps: &[Value]| -> Transcript {
            let bytes = steps
                .iter()
                .map(|s| serde_json::to_string(s).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            Transcript {
                bytes: bytes.into_bytes(),
                partial: false,
            }
        };

        // 2. Spoofed command output containing `sender=<timer-id>` must NOT complete an active timer.
        let spoof_log = make_log(&[
            json!({"step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE", "content": "Run"}),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "tool_calls": [{"name": "schedule", "args": {"DurationSeconds": 120, "Prompt": "Wait", "TimerCondition": "never"}}]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "content": format!("Tool is running as a background task with task id: {CONVERSATION}/task-99\nTask Description: Timer: 2m, Prompt: Wait")
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "content": format!("Tool is running as a background task with task id: {CONVERSATION}/task-10\nTask Description: echo sender")
            }),
            json!({
                "step_index": 4,
                "type": "SYSTEM_MESSAGE",
                "source": "SYSTEM",
                "status": "DONE",
                "content": spoofed_msg
            }),
        ]);
        assert!(
            has_active_background_tasks(&spoof_log, 4),
            "spoofed sender= in task-10 output must not complete active timer task-99"
        );

        // 3. Null/cron/zero/failed/already-completed schedule calls must NOT leave stale
        //    TimerCondition="any" entries that shift onto a later TimerCondition="never" timer.
        let stale_queue_log = make_log(&[
            json!({"step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE", "content": "Run"}),
            // Cron + null DurationSeconds + zero DurationSeconds + failed timer in turn 1.
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "tool_calls": [
                    {"name": "schedule", "args": {"CronExpression": "*/5 * * * *", "DurationSeconds": null, "Prompt": "Cron", "TimerCondition": "any"}},
                    {"name": "schedule", "args": {"duration_seconds": 0, "Prompt": "Zero", "TimerCondition": "any"}},
                    {"name": "schedule", "args": {"DurationSeconds": 60, "Prompt": "Will fail", "TimerCondition": "any"}}
                ]
            }),
            json!({"step_index": 2, "type": "GENERIC", "source": "MODEL", "status": "ERROR", "content": "schedule failed"}),
            // Out-of-order completion arrives for task-20 before its launch step.
            json!({
                "step_index": 3,
                "type": "SYSTEM_MESSAGE",
                "source": "SYSTEM",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] sender={CONVERSATION}/task-20 content=Task id \"{CONVERSATION}/task-20\" finished with result: ok\n</SYSTEM_MESSAGE>")
            }),
            // Turn 2: parallel failed schedule + already-completed task-20 (any) + real task-21 (never, snake_case).
            json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "status": "DONE",
                "tool_calls": [
                    {"name": "schedule", "args": {"DurationSeconds": 30, "Prompt": "Parallel fail", "TimerCondition": "any"}},
                    {"name": "schedule", "args": {"DurationSeconds": 45, "Prompt": "Already done", "TimerCondition": "any"}},
                    {"name": "schedule", "args": {"duration_seconds": 90, "Prompt": "Keep waiting", "timer_condition": "never"}}
                ]
            }),
            json!({"step_index": 5, "type": "TOOL_CALL", "source": "MODEL", "name": "schedule", "status": "ERROR", "args": {"DurationSeconds": 30, "TimerCondition": "any"}, "content": "invalid"}),
            json!({
                "step_index": 6,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "content": format!("Tool is running as a background task with task id: {CONVERSATION}/task-20\nTask Description: Timer: 45s, Prompt: Already done")
            }),
            json!({
                "step_index": 7,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "content": format!("Tool is running as a background task with task id: {CONVERSATION}/task-21\nTask Description: Timer: 1m 30s, Prompt: Keep waiting")
            }),
            // An unrelated system message arrives: must NOT cancel task-21 because its condition is "never".
            json!({
                "step_index": 8,
                "type": "SYSTEM_MESSAGE",
                "source": "SYSTEM",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] sender={CONVERSATION}/task-50 content=Task id \"{CONVERSATION}/task-50\" finished with result: ok\n</SYSTEM_MESSAGE>")
            }),
        ]);
        assert!(
            has_active_background_tasks(&stale_queue_log, 8),
            "stale schedule conditions must not leak onto task-21 (TimerCondition=never)"
        );
    }

    #[test]
    fn bind_session_retries_transient_sqlite_busy_lock_and_save_final_preserves_rusqlite_error() {
        let tmp = tempfile::tempdir().unwrap();
        let db = history::History::open_at(&tmp.path().join("db")).unwrap();
        let workspace = tmp.path().join("bot-busy-bind");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".swarmhub-workspace"), b"").unwrap();
        let (launch_id, key) = db
            .start_launch("core", "bot", "", None, r#"{"harness":"Antigravity CLI"}"#, "")
            .unwrap()
            .unwrap();
        let terminal = serde_json::from_value(json!({"address":"t1","state":"live","created_ms":1})).unwrap();
        db.finish(launch_id, history::State::Sent, None, Some(&terminal)).unwrap();
        let (task, _) = db.start_task("core", &terminal, "Busy bind prompt", None, false, &[]).unwrap();
        let _probe = Dispatch::begin_at(&db, &key, Some(task), "Busy bind prompt", tmp.path().to_owned()).unwrap();
        db.finish(task, history::State::Sent, None, None).unwrap();

        let db_path = db.file().to_path_buf();
        let (tx_locked, rx_locked) = std::sync::mpsc::channel();
        let locker = std::thread::spawn(move || {
            let mut conn = history::connection(&db_path).unwrap();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            tx_locked.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(250));
            tx.commit().unwrap();
        });
        rx_locked.recv().unwrap();

        let session = Session {
            conversation_id: CONVERSATION.into(),
            workspace_paths: vec![workspace.clone()],
            cwd: None,
            prompt: Some("Busy bind prompt".into()),
        };
        bind_session(db.file(), &key, &session, tmp.path()).unwrap();
        locker.join().unwrap();

        {
            let conn = db.db().unwrap();
            let bound: String = conn
                .query_row("SELECT conversation FROM antigravity_sessions WHERE launch=?1", [launch_id], |r| r.get(0))
                .unwrap();
            assert_eq!(bound, CONVERSATION);
            let dispatch_conv: Option<String> = conn
                .query_row("SELECT conversation FROM antigravity_dispatches WHERE task=?1", [task], |r| r.get(0))
                .unwrap();
            assert_eq!(dispatch_conv.as_deref(), Some(CONVERSATION));
        }

        // Verify save_final preserves rusqlite::Error from publish_hook_reply_on instead of
        // erasing it to a string error (so run_hook_write's downcast_ref::<rusqlite::Error>() works).
        let file = write_conversation_transcript(
            tmp.path(),
            CONVERSATION,
            "Busy bind prompt",
            "Answer triggering db error",
            history::now(),
            1,
        );
        db.db()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_reply BEFORE INSERT ON journal WHEN NEW.kind='reply'
                 BEGIN SELECT RAISE(ABORT, 'forced_sqlite_error'); END;",
            )
            .unwrap();
        let payload = json!({
            "conversationId": CONVERSATION,
            "transcriptPath": &file,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        })
        .to_string();
        let err = capture_stop(db.file(), &key, &workspace, tmp.path(), &payload).unwrap_err();
        assert!(
            err.downcast_ref::<rusqlite::Error>().is_some(),
            "save_final must preserve rusqlite::Error for busy-retry downcasting, got: {err}"
        );
    }

    #[test]
    fn helper_cold_launch_recovers_truncated_multistep_reply_when_stop_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let db = history::History::open_at(&tmp.path().join("db")).unwrap();
        let (_, parent_key) = db
            .start_launch("core", "parent-bot", "Parent", None, "{}", "")
            .unwrap()
            .unwrap();

        let prompt = "You are a helper agent.\n\nReview ONLY the sanitized diff file.";
        let clipped_reply = "CONCERNS\n\n1. Truncated preview...";
        let full_reply = "CONCERNS\n\n1. Full security finding #1\n2. Full security finding #2 (complete)";
        let fresh_ts = || {
            chrono::DateTime::from_timestamp_millis(history::now() + 2_000)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        };

        let write_helper_transcript = |conv: &str, ts: &str, with_full: bool| -> PathBuf {
            let dir = tmp
                .path()
                .join(".gemini/antigravity-cli/brain")
                .join(conv)
                .join(LOGS);
            fs::create_dir_all(&dir).unwrap();
            // Match the poller's canonical brain root even when TMPDIR is a symlink.
            let compact = transcript_path(tmp.path(), conv).unwrap();
            let full = compact.with_file_name("transcript_full.jsonl");
            let step0 = json!({
                "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                "status": "DONE", "created_at": ts,
                "content": format!("<USER_REQUEST>\n{prompt}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\n</ADDITIONAL_METADATA>")
            });
            let step1 = json!({
                "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "DONE", "created_at": ts, "model": "gemini-4-neon-high",
                "input_tokens": 100, "cache_read_tokens": 50, "output_tokens": 20,
                "tool_calls": [{"name": "read_file", "args": {"Path": "review.diff"}}]
            });
            let step2 = json!({
                "step_index": 2, "source": "TOOL", "type": "GENERIC",
                "status": "DONE", "created_at": ts, "content": "diff --git a/x b/x",
                "truncated_fields": ["content"]
            });
            let step8_compact = json!({
                "step_index": 8, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "DONE", "created_at": ts, "model": "gemini-4-neon-high",
                "input_tokens": 46438, "cache_read_tokens": 25579, "output_tokens": 39646,
                "content": clipped_reply, "thinking": "short...",
                "truncated_fields": ["content", "thinking"]
            });
            let step8_full = json!({
                "step_index": 8, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "DONE", "created_at": ts, "model": "gemini-4-neon-high",
                "input_tokens": 46438, "cache_read_tokens": 25579, "output_tokens": 39646,
                "content": full_reply, "thinking": "complete reasoning"
            });
            fs::write(
                &compact,
                format!("{step0}\n{step1}\n{step2}\n{step8_compact}\n"),
            )
            .unwrap();
            if with_full {
                fs::write(
                    &full,
                    format!("{step0}\n{step1}\n{step2}\n{step8_full}\n"),
                )
                .unwrap();
            }
            compact
        };

        // Case 1: Cold-launched review helper with record_launch_dispatch; Stop misses AND
        // transcript_full.jsonl appears after the first poll tick.
        let (launch1, key1) = db
            .start_launch(
                "core",
                "review-57-t6tz",
                "Review ONLY the sanitized diff file.",
                None,
                r#"{"harness":"Antigravity CLI"}"#,
                "",
            )
            .unwrap()
            .unwrap();
        let terminal1 =
            serde_json::from_value(json!({"address":"t6z5","state":"live","created_ms":1})).unwrap();
        db.finish(launch1, history::State::Sent, None, Some(&terminal1)).unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model,is_review)
                 VALUES (?1,?2,'review-57','hard','swarmhub-antigravity','gemini-4-neon-high',1)",
                params![launch1, parent_key],
            )
            .unwrap();
        record_launch_dispatch(&db, &key1, launch1, prompt);
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO antigravity_sessions(launch,conversation) VALUES (?1,?2)",
                params![launch1, CONVERSATION],
            )
            .unwrap();

        let ts1 = fresh_ts();
        let compact1 = write_helper_transcript(CONVERSATION, &ts1, false);
        let mut seen = SeenTranscripts::new();
        // First poll while transcript_full.jsonl is missing must fail without caching `seen`.
        assert!(poll_transcript(db.file(), &key1, CONVERSATION, &compact1, &mut seen, |_| {}).is_err());
        assert!(!seen.contains_key(&key1));

        // Once transcript_full.jsonl arrives, next poll recovers the full untruncated CONCERNS reply.
        write_helper_transcript(CONVERSATION, &ts1, true);
        poll_transcript(db.file(), &key1, CONVERSATION, &compact1, &mut seen, |_| {}).unwrap();
        assert!(seen.contains_key(&key1));
        let (saved_text, saved_detail): (String, String) = db
            .db()
            .unwrap()
            .query_row(
                "SELECT text, detail FROM helper_replies WHERE reply_for=?1",
                [&key1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved_text, full_reply);
        assert_eq!(saved_detail, "Antigravity CLI");

        // Case 2: Bound Antigravity helper with NO antigravity_dispatches row (exact review-57/t6z5 live state).
        let (launch2, key2) = db
            .start_launch(
                "core",
                "review-58-t6tz",
                "Review ONLY the sanitized diff file.",
                None,
                r#"{"harness":"Antigravity CLI"}"#,
                "",
            )
            .unwrap()
            .unwrap();
        let terminal2 =
            serde_json::from_value(json!({"address":"t6z6","state":"live","created_ms":2})).unwrap();
        db.finish(launch2, history::State::Sent, None, Some(&terminal2)).unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model,is_review)
                 VALUES (?1,?2,'review-58','hard','swarmhub-antigravity','gemini-4-neon-high',1)",
                params![launch2, parent_key],
            )
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO antigravity_sessions(launch,conversation) VALUES (?1,?2)",
                params![launch2, OTHER],
            )
            .unwrap();

        let ts2 = fresh_ts();
        let compact2 = write_helper_transcript(OTHER, &ts2, true);
        poll_transcript(db.file(), &key2, OTHER, &compact2, &mut seen, |_| {}).unwrap();
        let saved_text2: String = db
            .db()
            .unwrap()
            .query_row(
                "SELECT text FROM helper_replies WHERE reply_for=?1",
                [&key2],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_text2, full_reply);

        // Case 3: Safety invariant — an existing antigravity_dispatches row with a mismatched
        // prompt_hash must NOT be bypassed by matching_helper_launch_task.
        let conv3 = "00000000-0000-0000-0000-000000000003";
        let (launch3, key3) = db
            .start_launch(
                "core",
                "review-59-t6tz",
                "Different task",
                None,
                r#"{"harness":"Antigravity CLI"}"#,
                "",
            )
            .unwrap()
            .unwrap();
        let terminal3 =
            serde_json::from_value(json!({"address":"t6z7","state":"live","created_ms":3})).unwrap();
        db.finish(launch3, history::State::Sent, None, Some(&terminal3)).unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model,is_review)
                 VALUES (?1,?2,'review-59','hard','swarmhub-antigravity','gemini-4-neon-high',1)",
                params![launch3, parent_key],
            )
            .unwrap();
        record_launch_dispatch(&db, &key3, launch3, "Completely different prompt");
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO antigravity_sessions(launch,conversation) VALUES (?1,?2)",
                params![launch3, conv3],
            )
            .unwrap();
        let ts3 = fresh_ts();
        let compact3 = write_helper_transcript(conv3, &ts3, true);
        poll_transcript(db.file(), &key3, conv3, &compact3, &mut seen, |_| {}).unwrap();
        let count3: i64 = db
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM helper_replies WHERE reply_for=?1",
                [&key3],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count3, 0, "mismatched prompt_hash must never be bypassed");

        // Case 4: Safety invariant — an antigravity_dispatches row with after_step >= 0
        // (even with matching prompt_hash) must prevent step-0 fallback matching.
        let conv4 = "00000000-0000-0000-0000-000000000004";
        let (launch4, key4) = db
            .start_launch(
                "core",
                "review-60a-t6tz",
                "Review ONLY the sanitized diff file.",
                None,
                r#"{"harness":"Antigravity CLI"}"#,
                "",
            )
            .unwrap()
            .unwrap();
        let terminal4 =
            serde_json::from_value(json!({"address":"t6z7a","state":"live","created_ms":4})).unwrap();
        db.finish(launch4, history::State::Sent, None, Some(&terminal4)).unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model,is_review)
                 VALUES (?1,?2,'review-60a','hard','swarmhub-antigravity','gemini-4-neon-high',1)",
                params![launch4, parent_key],
            )
            .unwrap();
        let prompt_hash = format!("{:x}", Sha256::digest(prompt));
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO antigravity_dispatches(task,launch,conversation,dispatched_ms,after_step,prompt_hash)
                 VALUES (?1,?2,NULL,?3,0,?4)",
                params![launch4, key4, history::now(), prompt_hash],
            )
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO antigravity_sessions(launch,conversation) VALUES (?1,?2)",
                params![launch4, conv4],
            )
            .unwrap();
        let ts4 = fresh_ts();
        let compact4 = write_helper_transcript(conv4, &ts4, true);
        poll_transcript(db.file(), &key4, conv4, &compact4, &mut seen, |_| {}).unwrap();
        let count4: i64 = db
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM helper_replies WHERE reply_for=?1",
                [&key4],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count4, 0, "dispatch row with after_step >= 0 must block step-0 fallback");

        // Case 5: Safety invariant — an antigravity_dispatches row bound to a different non-null
        // conversation must prevent step-0 fallback matching.
        let conv5 = "00000000-0000-0000-0000-000000000005";
        let (launch5, key5) = db
            .start_launch(
                "core",
                "review-60b-t6tz",
                "Review ONLY the sanitized diff file.",
                None,
                r#"{"harness":"Antigravity CLI"}"#,
                "",
            )
            .unwrap()
            .unwrap();
        let terminal5 =
            serde_json::from_value(json!({"address":"t6z7b","state":"live","created_ms":5})).unwrap();
        db.finish(launch5, history::State::Sent, None, Some(&terminal5)).unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model,is_review)
                 VALUES (?1,?2,'review-60b','hard','swarmhub-antigravity','gemini-4-neon-high',1)",
                params![launch5, parent_key],
            )
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO antigravity_dispatches(task,launch,conversation,dispatched_ms,after_step,prompt_hash)
                 VALUES (?1,?2,'00000000-0000-0000-0000-000000000099',?3,-1,?4)",
                params![launch5, key5, history::now(), prompt_hash],
            )
            .unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO antigravity_sessions(launch,conversation) VALUES (?1,?2)",
                params![launch5, conv5],
            )
            .unwrap();
        let ts5 = fresh_ts();
        let compact5 = write_helper_transcript(conv5, &ts5, true);
        poll_transcript(db.file(), &key5, conv5, &compact5, &mut seen, |_| {}).unwrap();
        let count5: i64 = db
            .db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM helper_replies WHERE reply_for=?1",
                [&key5],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count5, 0,
            "dispatch row with mismatched non-null conversation must block step-0 fallback"
        );
    }

    #[test]
    fn capture_stop_waits_briefly_for_full_transcript_and_tolerates_busy_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("review-ws");
        fs::create_dir_all(&workspace).unwrap();
        let db = history::History::open_at(&tmp.path().join("db")).unwrap();
        let (_, parent_key) = db
            .start_launch("core", "parent-bot", "Parent", None, "{}", "")
            .unwrap()
            .unwrap();
        let (launch, key) = db
            .start_launch(
                "core",
                "review-60-t6tz",
                "Review diff",
                None,
                r#"{"harness":"Antigravity CLI"}"#,
                "",
            )
            .unwrap()
            .unwrap();
        let terminal =
            serde_json::from_value(json!({"address":"t6z8","state":"live","created_ms":1})).unwrap();
        db.finish(launch, history::State::Sent, None, Some(&terminal)).unwrap();
        db.db()
            .unwrap()
            .execute(
                "INSERT INTO helpers (launch,parent_key,name,difficulty,template,model,is_review)
                 VALUES (?1,?2,'review-60','hard','swarmhub-antigravity','gemini-4-neon-high',1)",
                params![launch, parent_key],
            )
            .unwrap();

        let dir = tmp
            .path()
            .join(".gemini/antigravity-cli/brain")
            .join(CONVERSATION)
            .join(LOGS);
        fs::create_dir_all(&dir).unwrap();
        let compact = dir.join("transcript.jsonl");
        let full = dir.join("transcript_full.jsonl");
        let ts = chrono::DateTime::from_timestamp_millis(history::now())
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let step0 = json!({
            "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
            "status": "DONE", "created_at": ts, "content": "Review diff"
        });
        let step8_compact = json!({
            "step_index": 8, "source": "MODEL", "type": "PLANNER_RESPONSE",
            "status": "DONE", "created_at": ts, "content": "CONCERNS clipped...",
            "truncated_fields": ["content"]
        });
        let step8_full = json!({
            "step_index": 8, "source": "MODEL", "type": "PLANNER_RESPONSE",
            "status": "DONE", "created_at": ts, "content": "CONCERNS full complete verdict"
        });
        fs::write(&compact, format!("{step0}\n{step8_compact}\n")).unwrap();

        let full_writer = {
            let full = full.clone();
            let full_body = format!("{step0}\n{step8_full}\n");
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(120));
                fs::write(full, full_body).unwrap();
            })
        };

        let db_path = db.file().to_path_buf();
        let (tx_locked, rx_locked) = std::sync::mpsc::channel();
        let locker = std::thread::spawn(move || {
            let mut conn = history::connection(&db_path).unwrap();
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            tx_locked.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(250));
            tx.commit().unwrap();
        });
        rx_locked.recv().unwrap();

        let payload = json!({
            "conversationId": CONVERSATION,
            "transcriptPath": &compact,
            "workspacePaths": [&workspace],
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        })
        .to_string();
        capture_stop(db.file(), &key, &workspace, tmp.path(), &payload).unwrap();
        full_writer.join().unwrap();
        locker.join().unwrap();

        let saved: String = db
            .db()
            .unwrap()
            .query_row(
                "SELECT text FROM helper_replies WHERE reply_for=?1",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved, "CONCERNS full complete verdict");
    }

    #[test]
    fn record_launch_dispatch_retries_under_busy_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let db = history::History::open_at(&tmp.path().join("db")).unwrap();
        let (launch, key) = db
            .start_launch(
                "core",
                "review-busy-t6tz",
                "Review diff",
                None,
                r#"{"harness":"Antigravity CLI"}"#,
                "",
            )
            .unwrap()
            .unwrap();
        let db_path = db.file().to_path_buf();
        let (tx_locked, rx_locked) = std::sync::mpsc::channel();
        let locker = std::thread::spawn(move || {
            let mut conn = history::connection(&db_path).unwrap();
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            tx_locked.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            tx.commit().unwrap();
        });
        rx_locked.recv().unwrap();

        record_launch_dispatch(&db, &key, launch, "Cold launch prompt");
        locker.join().unwrap();

        let (after_step, prompt_hash): (i64, String) = db
            .db()
            .unwrap()
            .query_row(
                "SELECT after_step, prompt_hash FROM antigravity_dispatches WHERE task=?1 AND launch=?2",
                params![launch, key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(after_step, -1);
        assert_eq!(prompt_hash, format!("{:x}", Sha256::digest("Cold launch prompt")));
    }

    #[test]
    fn quota_probe_saves_default_and_managed_antigravity_accounts_with_backoff() {
        let (dir, history) = crate::bots::testing::journal(&["Agent"]);
        let script = dir.path().join("fake-agy");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"status\":\"SUCCESS\",\"command\":{\"name\":\"usage\",\"data\":{\"groups\":[{\"name\":\"Gemini Models\",\"buckets\":[{\"window\":\"weekly\",\"remaining_fraction\":0.42,\"reset_time\":\"2099-01-01T00:00:00Z\"},{\"window\":\"5h\",\"remaining_fraction\":0.80,\"reset_time\":\"2099-01-01T00:00:00Z\"}]}]}}}'\n",
        ).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let default_claim = dir.path().join("default.claim");
        let managed_claim = dir.path().join("managed.claim");
        let managed_template = "swarmhub-agy-aabbcc112233";

        // Claim backoff window must stay strictly shorter than the periodic probe interval so
        // jitter across sequential account probes cannot skip every other 10-minute cycle.
        assert!(QUOTA_PROBE_CLAIM_WINDOW_MS < QUOTA_PROBE_EVERY.as_millis() as i64);

        assert!(probe_and_save_for_template(
            history.file(),
            "core-probe",
            None,
            std::process::Command::new(&script),
            &default_claim,
            10_000,
            QUOTA_PROBE_CLAIM_WINDOW_MS,
            std::time::Duration::from_secs(5),
        ));
        assert!(probe_and_save_for_template(
            history.file(),
            "core-probe",
            Some(managed_template),
            std::process::Command::new(&script),
            &managed_claim,
            10_000,
            QUOTA_PROBE_CLAIM_WINDOW_MS,
            std::time::Duration::from_secs(5),
        ));
        // Claim backoff skips repeat probe before the 9-minute claim window elapses.
        assert!(!probe_and_save_for_template(
            history.file(),
            "core-probe",
            Some(managed_template),
            std::process::Command::new(&script),
            &managed_claim,
            10_000 + QUOTA_PROBE_CLAIM_WINDOW_MS - 1,
            QUOTA_PROBE_CLAIM_WINDOW_MS,
            std::time::Duration::from_secs(5),
        ));
        // Once the 9-minute claim window has elapsed (well before the 10-minute cycle), the
        // next pass succeeds even with negative clock/runtime jitter.
        assert!(probe_and_save_for_template(
            history.file(),
            "core-probe",
            Some(managed_template),
            std::process::Command::new(&script),
            &managed_claim,
            10_000 + QUOTA_PROBE_CLAIM_WINDOW_MS,
            QUOTA_PROBE_CLAIM_WINDOW_MS,
            std::time::Duration::from_secs(5),
        ));

        let db = history.db().unwrap();
        let rows = crate::ai_quota::readings(&db, "core-probe").unwrap();
        assert_eq!(rows.len(), 2);
        let default_row = rows.iter().find(|r| r.template.is_none()).unwrap();
        let managed_row = rows.iter().find(|r| r.template.as_deref() == Some(managed_template)).unwrap();
        assert_eq!(default_row.provider, "Antigravity Gemini");
        assert_eq!(default_row.secondary.as_ref().unwrap().used_percent, 58);
        assert_eq!(managed_row.managed_account_id.as_deref(), Some("aabbcc112233"));
        assert_eq!(managed_row.secondary.as_ref().unwrap().used_percent, 58);
    }

    #[test]
    fn quota_probe_managed_usage_command_enforces_isolation_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let real_home = dir.path().join("real-home");
        let cred_dir = dir.path().join("managed-agy");
        std::fs::create_dir_all(&real_home).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(&cred_dir).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(cred_dir.join(".gemini")).unwrap();
        std::fs::write(cred_dir.join(".swarmhub-antigravity"), "").unwrap();

        let template = "swarmhub-agy-aabbcc112233";

        // Linux path: when agy_mount returns Ok(None), fail closed (return None) rather than
        // falling back to running agy against real_home with unisolated HOME.
        assert!(
            managed_usage_command_linux(template, &cred_dir, &real_home, None).is_none(),
            "Linux managed probe must fail closed when mount isolation is unavailable"
        );

        // Linux path: when bwrap mount is present, wrap `agy usage --json` with isolated env.
        let bwrap = std::process::Command::new("/usr/bin/bwrap");
        let wrapped = managed_usage_command_linux(template, &cred_dir, &real_home, Some(bwrap))
            .expect("bwrap mount should produce a managed usage command");
        assert_eq!(wrapped.get_program(), std::ffi::OsStr::new("/usr/bin/bwrap"));
        let args: Vec<&std::ffi::OsStr> = wrapped.get_args().collect();
        assert!(args.ends_with(&[std::ffi::OsStr::new("usage"), std::ffi::OsStr::new("--json")]));
        let envs: std::collections::HashMap<&std::ffi::OsStr, Option<&std::ffi::OsStr>> =
            wrapped.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("AGY_RAW")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SWARMHUB_AGY_ROOT")),
            Some(&Some(cred_dir.as_os_str()))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new(crate::TOKEN_ENV)),
            Some(&None)
        );

        // Isolated HOME path (macOS): isolates HOME to cred_dir and refuses unsafe/unprepared dirs.
        let isolated = managed_usage_command_isolated_home(template, &cred_dir, &real_home)
            .expect("prepared managed cred_dir should build an isolated command");
        let isolated_envs: std::collections::HashMap<&std::ffi::OsStr, Option<&std::ffi::OsStr>> =
            isolated.get_envs().collect();
        assert_eq!(
            isolated_envs.get(std::ffi::OsStr::new("HOME")),
            Some(&Some(cred_dir.as_os_str()))
        );
        assert_eq!(
            isolated_envs.get(std::ffi::OsStr::new("SWARMHUB_AGY_REAL_HOME")),
            Some(&Some(real_home.as_os_str()))
        );
        assert_eq!(
            isolated_envs.get(std::ffi::OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert!(
            managed_usage_command_isolated_home(template, &real_home, &real_home).is_none(),
            "must refuse to treat real_home itself as an isolated managed account"
        );
    }

    #[test]
    fn defensive_launch_seed_creates_absent_files_and_preserves_existing() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("shadow-home");
        let folder = dir.path().join("bot-workspace");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&folder).unwrap();

        seed_launch_defaults(&home, &folder).unwrap();

        let onboarding_path = home.join(".gemini/antigravity-cli/cache/onboarding.json");
        let settings_path = home.join(".gemini/antigravity-cli/settings.json");
        assert_eq!(
            fs::symlink_metadata(&onboarding_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::symlink_metadata(&settings_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let onboarding: Value =
            serde_json::from_str(&fs::read_to_string(&onboarding_path).unwrap()).unwrap();
        assert_eq!(onboarding["onboardingComplete"], json!(true));
        assert_eq!(onboarding["consumerOnboardingComplete"], json!(true));
        assert_eq!(onboarding["enterpriseOnboardingComplete"], json!(true));

        let settings: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(settings.get("useG1Credits").is_none());
        assert!(
            settings["trustedWorkspaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == folder.to_str())
        );

        let existing_onboarding = "{\"onboardingComplete\":false}\n";
        let existing_settings = "{\"trustedWorkspaces\":[\"/keep\"],\"theme\":\"dark\"}\n";
        fs::write(&onboarding_path, existing_onboarding).unwrap();
        fs::write(&settings_path, existing_settings).unwrap();

        seed_launch_defaults(&home, &folder).unwrap();

        assert_eq!(
            fs::read_to_string(&onboarding_path).unwrap(),
            existing_onboarding
        );
        assert_eq!(
            fs::read_to_string(&settings_path).unwrap(),
            existing_settings
        );
    }

    #[test]
    fn acp_accept_probe_caches_last_len_on_none_turn_input_and_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let session_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let logs_dir = home
            .join(".gemini/antigravity-cli/brain")
            .join(session_id)
            .join(LOGS);
        fs::create_dir_all(&logs_dir).unwrap();
        let transcript = logs_dir.join("transcript.jsonl");

        let mut probe = AcpAcceptProbe::begin(home.clone(), session_id, "target prompt").unwrap();
        assert_eq!(probe.last_len, 0);

        // 1. Complete newline-terminated line where turn_input returns None (non-USER_INPUT / PENDING).
        let now_ts = chrono::DateTime::from_timestamp_millis(history::now())
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let non_matching_line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "PENDING",
            "created_at": now_ts,
            "content": "<USER_REQUEST>\ntarget prompt\n</USER_REQUEST>",
        });
        fs::write(&transcript, format!("{non_matching_line}\n")).unwrap();
        let len_after_pending = fs::symlink_metadata(&transcript).unwrap().len();
        assert!(!probe.observed());
        assert_eq!(
            probe.last_len, len_after_pending,
            "must cache last_len when complete newline record yields turn_input == None"
        );

        // 2. Complete newline-terminated invalid/oversized line (> START_LIMIT) where turn_input returns None.
        let oversized = format!("{{\"garbage\":\"{}\"}}\n", "x".repeat(START_LIMIT as usize + 64));
        fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(oversized.as_bytes())
            .unwrap();
        let len_after_oversized = fs::symlink_metadata(&transcript).unwrap().len();
        assert!(len_after_oversized > len_after_pending);
        assert!(!probe.observed());
        assert_eq!(
            probe.last_len, len_after_oversized,
            "must cache last_len when >START_LIMIT line yields turn_input == None"
        );

        // 3. When Transcript::read fails (e.g. unreadable file permissions), must cache last_len
        //    so unchanged length does not trigger 50x/sec synchronous re-reads.
        fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(b"{}\n")
            .unwrap();
        let len_unreadable = fs::symlink_metadata(&transcript).unwrap().len();
        assert!(len_unreadable > len_after_oversized);
        fs::set_permissions(&transcript, fs::Permissions::from_mode(0o000)).unwrap();
        let observed_unreadable = probe.observed();
        fs::set_permissions(&transcript, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!observed_unreadable);
        assert_eq!(
            probe.last_len, len_unreadable,
            "must cache last_len when Transcript::read returns Err/None"
        );

        // 4. Once the file grows with a valid matching USER_INPUT record, observed() succeeds.
        let valid_line = json!({
            "step_index": 1,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": now_ts,
            "content": "<USER_REQUEST>\ntarget prompt\n</USER_REQUEST>",
        });
        fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(format!("{valid_line}\n").as_bytes())
            .unwrap();
        assert!(probe.observed());
    }

    #[test]
    fn acp_accept_probe_retries_truncated_user_input_when_full_transcript_arrives_later() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let session_id = "cccccccc-dddd-eeee-ffff-000000000001";
        let logs_dir = home
            .join(".gemini/antigravity-cli/brain")
            .join(session_id)
            .join(LOGS);
        fs::create_dir_all(&logs_dir).unwrap();
        let transcript = logs_dir.join("transcript.jsonl");
        let full_transcript = logs_dir.join("transcript_full.jsonl");

        let prompt = format!("long warm prompt {}", "x".repeat(5000));
        let mut probe = AcpAcceptProbe::begin(home.clone(), session_id, &prompt).unwrap();

        let now_ts = chrono::DateTime::from_timestamp_millis(history::now())
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let truncated_line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": now_ts,
            "content": format!("<USER_REQUEST>\n{}...", &prompt[..200]),
            "truncated_fields": ["content"],
        });
        fs::write(&transcript, format!("{truncated_line}\n")).unwrap();
        let compact_len = fs::symlink_metadata(&transcript).unwrap().len();

        // 1. Compact transcript flushed before transcript_full.jsonl exists: must not wedge.
        assert!(!probe.observed());
        assert_eq!(probe.last_len, compact_len);
        assert!(probe.awaiting_full);
        assert_eq!(probe.last_full_len, 0);

        // 2. Partial (mid-JSON) write to transcript_full.jsonl: must return false and stay retryable.
        let full_line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": now_ts,
            "content": format!("<USER_REQUEST>\n{prompt}\n</USER_REQUEST>"),
        });
        let full_text = format!("{full_line}\n");
        let partial_split = full_text.len() / 2;
        fs::write(&full_transcript, &full_text[..partial_split]).unwrap();
        assert!(!probe.observed());
        assert!(probe.awaiting_full);

        // 3. Completing transcript_full.jsonl without changing transcript.jsonl's length must match immediately.
        fs::OpenOptions::new()
            .append(true)
            .open(&full_transcript)
            .unwrap()
            .write_all(&full_text.as_bytes()[partial_split..])
            .unwrap();
        assert_eq!(fs::symlink_metadata(&transcript).unwrap().len(), compact_len);
        assert!(probe.observed());
    }

    #[test]
    fn acp_accept_probe_does_not_cache_last_len_when_input_timestamp_is_in_future() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let session_id = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
        let logs_dir = home
            .join(".gemini/antigravity-cli/brain")
            .join(session_id)
            .join(LOGS);
        fs::create_dir_all(&logs_dir).unwrap();
        let transcript = logs_dir.join("transcript.jsonl");

        let mut probe = AcpAcceptProbe::begin(home.clone(), session_id, "clock skew prompt").unwrap();
        assert_eq!(probe.last_len, 0);

        let future_ms = history::now() + 120;
        let future_ts = chrono::DateTime::from_timestamp_millis(future_ms)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": future_ts,
            "content": "<USER_REQUEST>\nclock skew prompt\n</USER_REQUEST>",
        });
        fs::write(&transcript, format!("{line}\n")).unwrap();
        let file_len = fs::symlink_metadata(&transcript).unwrap().len();
        assert!(file_len > 0);

        // While input.at_ms > now, observed() must return false and NOT cache self.last_len.
        assert!(!probe.observed());
        assert_eq!(
            probe.last_len, 0,
            "must NOT cache last_len when input.at_ms > now"
        );

        // Wait until history::now() catches up; the exact same unchanged file must now match.
        while history::now() < future_ms {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            probe.observed(),
            "unchanged file must succeed once history::now() catches up to input.at_ms"
        );
    }

    #[test]
    fn acp_accept_probe_rejects_symlinks_in_begin_and_observed() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let session_id = "cccccccc-dddd-eeee-ffff-000000000000";
        let logs_dir = home
            .join(".gemini/antigravity-cli/brain")
            .join(session_id)
            .join(LOGS);
        fs::create_dir_all(&logs_dir).unwrap();
        let transcript = logs_dir.join("transcript.jsonl");

        let now_ts = chrono::DateTime::from_timestamp_millis(history::now())
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let make_line = |step: i64, text: &str| {
            format!(
                "{}\n",
                json!({
                    "step_index": step,
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "created_at": now_ts,
                    "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>"),
                })
            )
        };

        // 1. Valid symlink to an external transcript file -> begin() fails closed (None).
        let external = dir.path().join("external.jsonl");
        fs::write(&external, make_line(0, "symlink prompt")).unwrap();
        symlink(&external, &transcript).unwrap();
        assert!(
            AcpAcceptProbe::begin(home.clone(), session_id, "symlink prompt").is_none(),
            "begin() must reject symlinked transcript.jsonl"
        );
        fs::remove_file(&transcript).unwrap();

        // 2. Dangling symlink -> begin() fails closed (None).
        let missing_target = dir.path().join("does-not-exist.jsonl");
        symlink(&missing_target, &transcript).unwrap();
        assert!(
            AcpAcceptProbe::begin(home.clone(), session_id, "symlink prompt").is_none(),
            "begin() must reject dangling symlinked transcript.jsonl"
        );
        fs::remove_file(&transcript).unwrap();

        // 3. Regular file at begin(), then swapped to a valid symlink -> observed() fails closed.
        fs::write(&transcript, make_line(0, "prior prompt")).unwrap();
        let initial_len = fs::symlink_metadata(&transcript).unwrap().len();
        let mut probe = AcpAcceptProbe::begin(home.clone(), session_id, "swapped prompt").unwrap();
        assert_eq!(probe.last_len, initial_len);

        fs::write(
            &external,
            format!("{}{}", make_line(0, "prior prompt"), make_line(1, "swapped prompt")),
        )
        .unwrap();
        fs::remove_file(&transcript).unwrap();
        symlink(&external, &transcript).unwrap();
        assert!(
            !probe.observed(),
            "observed() must reject transcript.jsonl replaced with a symlink"
        );
        assert_eq!(
            probe.last_len, initial_len,
            "observed() must not cache symlink target length"
        );

        // 4. Replaced with a dangling symlink -> observed() fails closed.
        fs::remove_file(&transcript).unwrap();
        symlink(&missing_target, &transcript).unwrap();
        assert!(
            !probe.observed(),
            "observed() must reject transcript.jsonl replaced with a dangling symlink"
        );
        assert_eq!(probe.last_len, initial_len);
    }

    #[test]
    fn parse_agy_login_email_extracts_signed_in_email_safely() {
        assert_eq!(
            parse_agy_login_email("Signed in as studio@example.com (Google OAuth).\n").as_deref(),
            Some("studio@example.com")
        );
        assert_eq!(
            parse_agy_login_email("Signed in as <user@example.com>.").as_deref(),
            Some("user@example.com")
        );
        assert_eq!(parse_agy_login_email("Not signed in."), None);
        assert_eq!(parse_agy_login_email("Signed in as invalid-not-an-email"), None);
    }
}
